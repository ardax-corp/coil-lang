//! String storage with amortized in-place append.
//!
//! `a + b` on immutable strings normally copies `a` every time, so building a
//! string with `s = s + x` in a loop is quadratic. A [`StrData::Shared`] string
//! is a prefix `[0, len)` of a [`SharedBuf`] with spare capacity. Concat checks
//! whether `a` ends exactly where the buffer's claimed bytes end; if so it
//! claims the next `b.len()` bytes with a CAS, copies only `b` there, and the
//! result shares the buffer with a longer `len`. Otherwise (someone already
//! appended past `a`, or the buffer is full) it copies `a + b` into a fresh
//! buffer with doubled capacity.
//!
//! A slice (`slice_bytes`) of a `Shared` string longer than [`INLINE_MAX`]
//! is a view `[start, start + len)` into the same buffer instead of a copy,
//! so `rest = slice(rest, i, rest.len())` loops are linear and a line or a
//! field of a file read is not copied. A large decoded string
//! ([`StrData::sliceable`], `from_bytes` of a file) is `Shared` for that
//! reason. A view pins its whole buffer for as long as it lives.
//!
//! Soundness: bytes below `used` are never written again, and every string
//! that shares a buffer has `start + len <= used`, so a reader's `&str` never
//! overlaps a region another thread may be writing. The CAS makes a claimed region
//! exclusive to one appender, which matters for steal-epoch workers that
//! share the heap.

mod policy;
use policy::{storage, Source, Storage};
pub(crate) use policy::Retention;

use super::ByteAllocator;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering, fence};
use std::{fmt, mem, ptr, slice, str};

/// Longest string stored in the object itself ([`StrData::Inline`]): the
/// rest of the 32 bytes after the tag and the length.
pub const INLINE_MAX: usize = 30;

/// Capacity used for test fixtures.
#[cfg(test)]
const MIN_SHARED_CAP: usize = 32;

/// A decoded string at least this long is [`StrData::Shared`], so its slices
/// are views ([`StrData::sliceable`]); a shorter one is an exact `String`,
/// whose slices are copies.
pub const SLICEABLE_MIN: usize = policy::SLICEABLE;
pub(crate) const INLINE_LIMIT: usize = policy::INLINE;

unsafe extern "C" {
    /// `string_join` in `string_storage.coil`: the byte work of string `+`.
    fn coil_bootstrap_rc_string_join(ctx: *const u64, op: u64, request: u64) -> u64;
}

const JOIN_CLAIM: u64 = 0;
const JOIN_FILL: u64 = 1;

// The byte copy `mem::raw::copy` reaches where the backend does not inline
// it (the interpreted bootstrap on wasm32).
unsafe extern "C" fn join_copy(op: u64, to: u64, from: u64, n: u64) -> u64 {
    assert_eq!(op, u64::from(common::MEM_COPY_ID), "string join service");
    // SAFETY: the planner copies only ranges its caller handed it.
    unsafe { ptr::copy(from as *const u8, to as *mut u8, n as usize) };
    0
}

/// The services word block `string_join` reads as its context.
fn join_services() -> [u64; 2] {
    [join_copy as *const () as u64, 0]
}

/// Copy `first` then `second` to `to` in Coil (`string_join`'s fill).
///
/// # Safety
/// `to` is writable for both lengths and overlaps neither part.
unsafe fn fill(to: *mut u8, first: &[u8], second: &[u8]) {
    let request = [
        to as u64,
        first.as_ptr() as u64,
        first.len() as u64,
        second.as_ptr() as u64,
        second.len() as u64,
    ];
    // SAFETY: the caller's contract; the planner only copies.
    let done = unsafe { coil_bootstrap_rc_string_join(join_services().as_ptr(), JOIN_FILL, request.as_ptr() as u64) };
    debug_assert_eq!(done, 1, "string fill");
}

#[repr(C)]
struct Header {
    refs: AtomicUsize,
    /// Bytes claimed so far; `[0, used)` is immutable.
    used: AtomicUsize,
    cap: usize,
}

/// Reference-counted byte buffer that only grows at its tail.
pub struct SharedBuf(NonNull<Header>);

// SAFETY: the claimed prefix is immutable, tail writes go to regions claimed
// exclusively through `used`, and the refcount is atomic.
unsafe impl Send for SharedBuf {}
unsafe impl Sync for SharedBuf {}

impl SharedBuf {
    // Keep the existing inline header and byte offsets for compiled views.
    // Even a byte vector is aligned for the allocator's owner word.
    const HEADER: usize = mem::size_of::<Header>();

    /// New buffer holding `parts` back to back, with room for `cap` bytes.
    fn with_parts(cap: usize, parts: &[&[u8]]) -> Self {
        const { assert!(mem::align_of::<Header>() <= super::rawbuf::PREFIX) };
        let size = cap.checked_add(Self::HEADER).expect("string buffer size");
        let mut bytes = super::rawbuf::with_capacity::<u8>(size);
        bytes.resize(Self::HEADER, 0);
        match parts {
            [first, second] => {
                let n = first.len() + second.len();
                assert!(n <= size - Self::HEADER, "string backing capacity");
                // SAFETY: room for both parts was reserved above, and
                // `fill` writes exactly `n` bytes past the header.
                unsafe {
                    fill(bytes.as_mut_ptr().add(Self::HEADER), first, second);
                    bytes.set_len(Self::HEADER + n);
                }
            }
            _ => {
                for part in parts {
                    assert!(part.len() <= size - bytes.len(), "string backing capacity");
                    super::rawbuf::extend_copy(&mut bytes, part);
                }
            }
        }
        // Freeze the vector. Only a successful tail claim may write into
        // spare capacity now. Store the actual capacity for reconstruction.
        let (ptr, len, capacity, _) = bytes.into_raw_parts_with_alloc();
        let hdr = NonNull::new(ptr).expect("nonempty string header").cast::<Header>();
        #[cfg(feature = "string-audit")]
        // SAFETY: the header allocation is live and word-aligned.
        unsafe { super::rawbuf::audit_string(ptr, "shared") };
        // SAFETY: exclusively owned, aligned storage reserved above. The
        // immutable text starts after the header, outside this write.
        unsafe {
            hdr.as_ptr().write(Header {
                refs: AtomicUsize::new(1),
                used: AtomicUsize::new(len - Self::HEADER),
                cap: capacity - Self::HEADER,
            });
        }
        Self(hdr)
    }

    fn header(&self) -> &Header {
        // SAFETY: the header lives as long as any `SharedBuf` handle.
        unsafe { self.0.as_ref() }
    }

    fn bytes_ptr(&self) -> *mut u8 {
        // SAFETY: the byte area starts right after the header.
        unsafe { self.0.as_ptr().cast::<u8>().add(mem::size_of::<Header>()) }
    }

    /// Claim `[at, at + n)` if `at` is exactly where the claimed bytes end
    /// and the buffer has room, then copy `bytes` there.
    fn try_append_at(&self, at: usize, bytes: &[u8]) -> bool {
        // The Coil planner checks the room, claims `[at, at + n)` with a CAS
        // on `used` and copies `bytes` there (`string_join` in
        // `string_storage.coil`). `bytes` cannot alias the claimed region:
        // it was claimed before, or lies outside the buffer.
        let request = [self.0.as_ptr() as u64, at as u64, bytes.as_ptr() as u64, bytes.len() as u64];
        // SAFETY: the header and its byte area are live for this handle,
        // and `bytes` is readable for its length.
        unsafe { coil_bootstrap_rc_string_join(join_services().as_ptr(), JOIN_CLAIM, request.as_ptr() as u64) == 1 }
    }
}

impl Clone for SharedBuf {
    fn clone(&self) -> Self {
        self.header().refs.fetch_add(1, Ordering::Relaxed);
        Self(self.0)
    }
}

impl Drop for SharedBuf {
    fn drop(&mut self) {
        if self.header().refs.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        fence(Ordering::Acquire);
        let cap = self.header().cap;
        #[cfg(feature = "string-audit")]
        // SAFETY: this last handle still owns the word-aligned header.
        unsafe { super::rawbuf::audit_string(self.0.as_ptr().cast(), "release") };
        // SAFETY: the last handle owns the original byte vector's pointer
        // and exact capacity. Neither header nor payload needs element drops.
        unsafe {
            drop(super::RawBuf::<u8>::from_raw_parts_in(
                self.0.as_ptr().cast(), 0, Self::HEADER + cap, ByteAllocator,
            ));
        }
    }
}

/// UTF-8 bytes held in the same three words as other strategy buffers.
/// Only valid strings construct one and readers get an immutable view.
#[repr(transparent)]
pub struct OwnedText(super::RawBuf<u8>);

impl OwnedText {
    fn wrap(bytes: super::RawBuf<u8>) -> Self {
        #[cfg(feature = "string-audit")]
        if bytes.capacity() != 0 {
            // SAFETY: the live byte allocation has alignment one.
            unsafe { super::rawbuf::audit_string(bytes.as_ptr(), "owned") };
        }
        Self(bytes)
    }
}

impl From<&str> for OwnedText {
    fn from(s: &str) -> Self {
        let mut bytes = super::rawbuf::with_capacity(s.len());
        super::rawbuf::extend_copy(&mut bytes, s.as_bytes());
        Self::wrap(bytes)
    }
}

impl From<String> for OwnedText {
    fn from(s: String) -> Self {
        Self::wrap(super::rawbuf::from_vec(s.into_bytes()))
    }
}

impl Deref for OwnedText {
    type Target = str;

    fn deref(&self) -> &str {
        // SAFETY: constructed from a string, never mutated.
        unsafe { str::from_utf8_unchecked(&self.0) }
    }
}

/// UTF-8 content of an `ObjString`. 32 bytes: a string of up to
/// [`INLINE_MAX`] bytes lives inline, without an allocation of its own.
#[repr(u8)]
pub enum StrData {
    /// Up to [`INLINE_MAX`] bytes, `bytes[..len]`. The bytes past `len`
    /// are zero: native code compares two inline strings as four words
    /// (`str_eq` in `coil-native`).
    Inline { len: u8, bytes: [u8; INLINE_MAX] },
    /// Exact-size string longer than [`INLINE_MAX`] (literals, `format`,
    /// decoded bytes).
    Owned(OwnedText),
    /// `[start, start + len)` of a growable buffer (concat results and
    /// slices of them). `accounted` is the part of the buffer this string is
    /// charged for in heap accounting.
    ///
    /// `len` and `accounted` are 32-bit so the variant fits beside the tag;
    /// a longer result is [`Self::Owned`] instead.
    Shared {
        buf: SharedBuf,
        start: usize,
        len: u32,
        accounted: u32,
    },
}

const _: () = assert!(mem::size_of::<StrData>() == 32);

impl StrData {
    /// A copy of `s`: inline when it fits, else an exact-size strategy buffer.
    #[inline]
    pub fn copy_of(s: &str) -> Self {
        Self::from_text(s, Source::Copy, || s.into())
    }

    #[inline]
    fn from_text(s: &str, source: Source, owned: impl FnOnce() -> OwnedText) -> Self {
        match storage(s.len(), source) {
            Storage::Inline => Self::inline(s),
            Storage::Owned => Self::Owned(owned()),
            Storage::Share => Self::shared_copy(s).expect("checked shared length"),
            _ => unreachable!("invalid text action"),
        }
    }

    #[inline]
    fn inline(s: &str) -> Self {
        let mut bytes = [0u8; INLINE_MAX];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        Self::Inline { len: s.len() as u8, bytes }
    }

    /// A shared view, or `None` when `len` or `accounted` needs more than
    /// 32 bits.
    fn shared(buf: SharedBuf, start: usize, len: usize, accounted: usize) -> Option<Self> {
        Some(Self::Shared {
            buf,
            start,
            len: u32::try_from(len).ok()?,
            accounted: u32::try_from(accounted).ok()?,
        })
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, bytes } => {
                // SAFETY: built from a `&str` of exactly `len` bytes.
                unsafe { str::from_utf8_unchecked(bytes.get_unchecked(..usize::from(*len))) }
            }
            Self::Owned(s) => s,
            Self::Shared { buf, start, len, .. } => {
                // SAFETY: `[start, start + len)` was written before this
                // string existed, is never written again, and is valid UTF-8
                // (built from `&str` parts, cut on char boundaries).
                unsafe {
                    str::from_utf8_unchecked(slice::from_raw_parts(
                        buf.bytes_ptr().add(*start),
                        *len as usize,
                    ))
                }
            }
        }
    }

    /// Bytes charged to this string by heap accounting.
    #[inline]
    pub fn accounted_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Owned(s) => s.len(),
            Self::Shared { accounted, .. } => *accounted as usize,
        }
    }

    /// `self + tail`, appending in place when `self` ends at its buffer's
    /// tail, otherwise copying both into a new buffer with spare capacity.
    /// A result of up to [`INLINE_MAX`] bytes is inline.
    pub fn concat(&self, tail: &str) -> Self {
        let head = self.as_str();
        let total = head.len() + tail.len();
        // Specialize the two constant columns so a successful tail claim
        // needs neither a second tag read nor the decode threshold.
        let plan = if let Self::Shared { buf, start, len, .. } = self {
            let action = storage(total, Source::SharedJoin);
            if action == Storage::Claim {
                let claimed = buf.try_append_at(start + *len as usize, tail.as_bytes());
                #[cfg(feature = "string-audit")]
                eprintln!("str-policy claim {claimed}");
                if claimed {
                    return Self::Shared {
                        buf: buf.clone(), start: *start, len: total as u32, accounted: tail.len() as u32,
                    };
                }
                // A lost race or insufficient space is a new decision, not a
                // host growth path. No tail bytes have been written.
                storage(total, Source::Join)
            } else {
                action
            }
        } else {
            storage(total, Source::Join)
        };
        match plan {
            Storage::Inline => {
                let mut bytes = [0u8; INLINE_MAX];
                // SAFETY: `total <= INLINE_MAX` bytes fit the array.
                unsafe { fill(bytes.as_mut_ptr(), head.as_bytes(), tail.as_bytes()) };
                Self::Inline { len: total as u8, bytes }
            }
            Storage::Grow(cap) => {
                let buf = SharedBuf::with_parts(cap, &[head.as_bytes(), tail.as_bytes()]);
                Self::shared(buf, 0, total, cap).expect("checked growth charge")
            }
            Storage::Owned => {
                let mut bytes = super::rawbuf::with_capacity::<u8>(total);
                // SAFETY: `total` bytes were reserved and `fill` writes them all.
                unsafe {
                    fill(bytes.as_mut_ptr(), head.as_bytes(), tail.as_bytes());
                    bytes.set_len(total);
                }
                Self::Owned(OwnedText::wrap(bytes))
            }
            _ => unreachable!("invalid join action"),
        }
    }

    /// Reuse a packed byte array without changing allocators. Return
    /// ownership intact to the caller if UTF-8 validation fails.
    pub(crate) fn take_utf8(bytes: super::RawBuf<u8>) -> Result<Self, super::RawBuf<u8>> {
        let Ok(text) = str::from_utf8(&bytes) else { return Err(bytes) };
        Ok(match storage(text.len(), Source::Decode) {
            Storage::Inline => Self::inline(text),
            Storage::Share => Self::shared_copy(text).expect("checked shared length"),
            Storage::Owned => Self::Owned(OwnedText::wrap(bytes)),
            _ => unreachable!("invalid decode action"),
        })
    }

    pub(crate) fn decode(s: &str) -> Self {
        Self::from_text(s, Source::Decode, || s.into())
    }

    /// `s` decoded from a buffer: inline when it fits, a shared buffer when
    /// it is at least [`SLICEABLE_MIN`] bytes (so slices of it are views, at
    /// the cost of copying `s` once), else `Owned`.
    pub fn sliceable(s: String) -> Self {
        Self::from_string(s, Source::Decode)
    }

    fn from_string(s: String, source: Source) -> Self {
        match storage(s.len(), source) {
            Storage::Inline => Self::inline(&s),
            Storage::Share => Self::shared_copy(&s).expect("checked shared length"),
            Storage::Owned => Self::Owned(s.into()),
            _ => unreachable!("invalid string action"),
        }
    }

    /// `s` copied into an exact-size shared buffer, or `None` when its
    /// length needs more than 32 bits.
    pub fn shared_copy(s: &str) -> Option<Self> {
        u32::try_from(s.len()).ok()?;
        let buf = SharedBuf::with_parts(s.len(), &[s.as_bytes()]);
        Self::shared(buf, 0, s.len(), s.len())
    }

    /// Only uncharged views are candidates, as in native STRING_KEEP.
    pub(crate) fn retention(&self, exclusive: bool) -> Retention {
        match self {
            Self::Shared { buf, len, accounted: 0, .. } => policy::retain(*len, buf.header().cap, exclusive),
            _ => Retention::Keep,
        }
    }

    pub fn pins(&self) -> bool {
        self.retention(false) != Retention::Keep
    }

    /// Bytes `[from, to)`, or `None` when an offset is out of range or not on
    /// a char boundary. Up to [`INLINE_MAX`] bytes are an inline copy; a
    /// longer slice of a `Shared` string is a view into the same buffer
    /// (charged nothing: the buffer is charged to the strings that grew it);
    /// a longer slice of anything else is copied into an exact-size shared
    /// buffer, so slices of it are views in turn.
    pub fn slice(&self, from: usize, to: usize) -> Option<Self> {
        let part = self.as_str().get(from..to)?;
        let source = if matches!(self, Self::Shared { .. }) { Source::SharedSlice } else { Source::Slice };
        Some(match storage(part.len(), source) {
            Storage::Inline => Self::inline(part),
            Storage::View => {
                let Self::Shared { buf, start, .. } = self else { unreachable!() };
                Self::shared(buf.clone(), start + from, part.len(), 0).expect("slice of a shared string")
            }
            Storage::Share => Self::shared_copy(part).expect("checked shared length"),
            Storage::Owned => Self::Owned(part.into()),
            _ => unreachable!("invalid slice action"),
        })
    }
}

impl Deref for StrData {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for StrData {
    fn from(s: String) -> Self {
        Self::from_string(s, Source::Copy)
    }
}

impl From<&str> for StrData {
    fn from(s: &str) -> Self {
        Self::copy_of(s)
    }
}

impl PartialEq for StrData {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<&str> for StrData {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for StrData {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl fmt::Display for StrData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for StrData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Where a [`StrData::Shared`] keeps what native code's inline string free
/// reads (`super::StringFree`): byte offsets in the `StrData` of its
/// discriminant byte's value, its buffer pointer and its `accounted`
/// count, and of the reference count in the buffer's header.
pub(crate) struct SharedLayout {
    pub tag: u8,
    pub buf_at: usize,
    pub accounted_at: usize,
    start_at: usize,
    len_at: usize,
    pub refs_at: usize,
}

/// Measure the actual variant with an empty, stack-resident header.
/// The probe only borrows fields. No handle escapes or enters the normal
/// drop path, which requires a ByteAllocator prefix.
pub(crate) fn shared_layout() -> SharedLayout {
    let mut header = Header { refs: AtomicUsize::new(1), used: AtomicUsize::new(0), cap: 0 };
    let probe = mem::ManuallyDrop::new(StrData::Shared {
        buf: SharedBuf(NonNull::from(&mut header)),
        start: 0,
        len: 0,
        accounted: 0,
    });
    let data: &StrData = &probe;
    let base = ptr::from_ref(data) as usize;
    // SAFETY: `StrData` is `repr(u8)`: the discriminant is its first byte.
    let tag = unsafe { *ptr::from_ref(data).cast::<u8>() };
    let StrData::Shared { buf, start, len, accounted } = data else { unreachable!("a shared string") };
    SharedLayout {
        tag,
        buf_at: ptr::from_ref(&buf.0) as usize - base,
        start_at: ptr::from_ref(start) as usize - base,
        len_at: ptr::from_ref(len) as usize - base,
        accounted_at: ptr::from_ref(accounted) as usize - base,
        refs_at: mem::offset_of!(Header, refs),
    }
}

/// Where native code reads a string's bytes in place (`string_slots`,
/// [`super::StringSlots`]): byte offsets in the `StrData` of its
/// discriminant byte and each variant's pointer and length.
pub(crate) struct ViewLayout {
    pub inline_tag: u8,
    pub inline_len_at: usize,
    pub inline_bytes_at: usize,
    pub owned_tag: u8,
    pub owned_ptr_at: usize,
    pub owned_len_at: usize,
    pub shared_tag: u8,
    pub shared_buf_at: usize,
    pub shared_start_at: usize,
    /// A `u32`.
    pub shared_len_at: usize,
    /// From a buffer's header to its first byte.
    pub shared_bytes_at: usize,
}

/// Measure each variant without constructing backing storage. The caller
/// supplies the checked pointer, length and capacity offsets of RawBuf<u8>.
pub(crate) fn view_layout([pointer, length, _]: [u32; 3]) -> ViewLayout {
    // SAFETY: `StrData` is `repr(u8)`: the discriminant is its first byte.
    let tag_of = |d: &StrData| unsafe { *ptr::from_ref(d).cast::<u8>() };
    let at = |d: &StrData, field: *const u8| field as usize - ptr::from_ref(d) as usize;
    let inline = StrData::from("ab");
    let StrData::Inline { len, bytes } = &inline else { unreachable!("a short string is inline") };
    let (inline_len_at, inline_bytes_at) = (at(&inline, ptr::from_ref(len)), at(&inline, bytes.as_ptr()));
    let owned = StrData::Owned(OwnedText(super::RawBuf::new_in(ByteAllocator)));
    let StrData::Owned(s) = &owned else { unreachable!("an owned string") };
    let string_at = at(&owned, ptr::from_ref(&s.0).cast());
    let shared = shared_layout();
    ViewLayout {
        inline_tag: tag_of(&inline),
        inline_len_at,
        inline_bytes_at,
        owned_tag: tag_of(&owned),
        owned_ptr_at: string_at + pointer as usize,
        owned_len_at: string_at + length as usize,
        shared_tag: shared.tag,
        shared_buf_at: shared.buf_at,
        shared_start_at: shared.start_at,
        shared_len_at: shared.len_at,
        shared_bytes_at: mem::size_of::<Header>(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_layout_matches_live_shared_view() {
        let slots = crate::native::string_slots();
        let free = crate::native::string_free();
        let text = shared(&"ab".repeat(64));
        let slice = text.slice(3, 90).unwrap();
        let StrData::Shared { buf, start, len, accounted } = &slice else { panic!("expected shared view") };
        let offset = |ptr: *const u8| slots.data_tag_at + (ptr as usize - ptr::from_ref(&slice) as usize) as u32;
        assert_eq!(slots.shared_tag, free.shared_tag);
        assert_eq!(slots.shared_buf_at, offset(ptr::from_ref(&buf.0).cast()));
        assert_eq!(slots.shared_buf_at, free.buf_at);
        assert_eq!(slots.shared_start_at, offset(ptr::from_ref(start).cast()));
        assert_eq!(slots.shared_len_at, offset(ptr::from_ref(len).cast()));
        assert_eq!(free.accounted_at, offset(ptr::from_ref(accounted).cast()));
        assert_eq!(slots.shared_bytes_at as usize, buf.bytes_ptr() as usize - buf.0.as_ptr() as usize);
        assert_eq!(slice.as_str(), &text.as_str()[3..90]);
    }

    /// A shared string with spare room, as a long concat makes.
    fn shared(s: &str) -> StrData {
        let cap = (s.len() * 2).max(MIN_SHARED_CAP);
        StrData::shared(SharedBuf::with_parts(cap, &[s.as_bytes()]), 0, s.len(), cap).unwrap()
    }

    /// 31 bytes: one past what fits inline.
    const L: &str = "0123456789012345678901234567890";

    /// Short strings need no allocation of their own (word_freq: 2M words
    /// of a few bytes each).
    #[test]
    fn short_strings_are_inline() {
        assert_eq!(mem::size_of::<StrData>(), 32);
        for s in ["", "w4711", &L[..INLINE_MAX]] {
            let d = StrData::from(s);
            assert!(matches!(d, StrData::Inline { .. }), "{s:?} is inline");
            assert_eq!(d.as_str(), s);
            assert_eq!(d.accounted_bytes(), 0);
            assert!(matches!(StrData::from(s.to_owned()), StrData::Inline { .. }));
        }
        assert!(matches!(StrData::from(L), StrData::Owned(_)), "31 bytes is not");
        let ab = StrData::from("ab").concat("cd");
        assert!(matches!(ab, StrData::Inline { .. }));
        assert_eq!(ab.as_str(), "abcd");
        let long = StrData::from("ab").concat(L);
        assert!(matches!(long, StrData::Shared { .. }));
        assert_eq!(long.as_str(), format!("ab{L}"));
        // A short piece of a long string is an inline copy.
        let piece = long.slice(2, 7).unwrap();
        assert!(matches!(piece, StrData::Inline { .. }));
        assert_eq!(piece.as_str(), "01234");
        let wide = StrData::from("é".repeat(15));
        assert!(matches!(wide, StrData::Inline { .. }));
        assert_eq!(wide.slice(2, 6).unwrap().as_str(), "éé");
    }

    /// Native code compares inline strings as whole words, so every way
    /// to make one leaves the bytes past its length zero.
    #[test]
    fn inline_bytes_past_the_length_are_zero() {
        let long = StrData::from("ab").concat(L);
        let made = [
            StrData::from("w4711"),
            StrData::from("w4711".to_owned()),
            StrData::from("ab").concat("cd"),
            StrData::from(L).slice(3, 9).unwrap(),
            long.slice(2, 7).unwrap(),
            StrData::from(&L[..INLINE_MAX]).slice(0, 4).unwrap(),
        ];
        for d in &made {
            let StrData::Inline { len, bytes } = d else { panic!("{d:?} is inline") };
            assert!(bytes[usize::from(*len)..].iter().all(|&b| b == 0), "{d:?}");
        }
    }

    #[test]
    fn concat_appends_in_place_at_the_tail() {
        let a = shared(L);
        let b = a.concat("cd");
        let (StrData::Shared { buf: ba, .. }, StrData::Shared { buf: bb, .. }) = (&a, &b) else {
            panic!("expected shared");
        };
        assert_eq!(ba.0, bb.0, "second concat reuses the buffer");
        assert_eq!(a.as_str(), L);
        assert_eq!(b.as_str(), format!("{L}cd"));
    }

    #[test]
    fn concat_off_the_tail_copies() {
        let a = shared(L);
        let b = a.concat("cd");
        // `a` no longer ends at the tail: appending to it must not clobber `b`.
        let c = a.concat("XY");
        assert_eq!(b.as_str(), format!("{L}cd"));
        assert_eq!(c.as_str(), format!("{L}XY"));
        let (StrData::Shared { buf: ba, .. }, StrData::Shared { buf: bc, .. }) = (&a, &c) else {
            panic!("expected shared");
        };
        assert_ne!(ba.0, bc.0);
    }

    #[test]
    fn concat_grows_past_capacity() {
        let mut s = shared("");
        let mut expect = String::new();
        for i in 0..2000 {
            let part = format!("{i},");
            s = s.concat(&part);
            expect.push_str(&part);
        }
        assert_eq!(s.as_str(), expect);
    }

    #[test]
    fn self_concat_reads_before_it_writes() {
        let a = shared(L);
        let b = a.concat(a.as_str());
        assert_eq!(b.as_str(), format!("{L}{L}"));
    }

    #[test]
    fn concurrent_appends_to_one_tail_stay_disjoint() {
        let base = shared(&format!("{L}:"));
        let results: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|t| {
                    let base = &base;
                    scope.spawn(move || base.concat(&format!("{t}")).as_str().to_owned())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (t, r) in results.iter().enumerate() {
            assert_eq!(r, &format!("{L}:{t}"));
        }
        assert_eq!(base.as_str(), format!("{L}:"));
    }

    fn buf_of(s: &StrData) -> *mut Header {
        match s {
            StrData::Shared { buf, .. } => buf.0.as_ptr(),
            _ => panic!("expected shared"),
        }
    }

    #[test]
    fn long_slice_of_shared_is_a_view() {
        let text = "x".repeat(100) + &"y".repeat(100);
        let a = shared(&text);
        let b = a.slice(50, 200).unwrap();
        assert_eq!(buf_of(&a), buf_of(&b), "slice shares the buffer");
        assert_eq!(b.as_str(), &text[50..200]);
        assert_eq!(b.accounted_bytes(), 0);
        // A view of a view stays in the same buffer at the right offset.
        let c = b.slice(40, 130).unwrap();
        assert_eq!(buf_of(&a), buf_of(&c));
        assert_eq!(c.as_str(), &text[90..180]);
    }

    #[test]
    fn short_slices_copy_longer_ones_are_views() {
        let a = shared(&"z".repeat(1000));
        assert!(matches!(a.slice(0, 10).unwrap(), StrData::Inline { .. }));
        // One past inline, and a small part of a large buffer: still views
        // (a kept one is compacted where it is stored, not here).
        for (from, to) in [(0, INLINE_MAX + 1), (0, 40), (0, 100)] {
            let b = a.slice(from, to).unwrap();
            assert_eq!(buf_of(&a), buf_of(&b), "{from}..{to} is a view");
            assert_eq!(b.as_str(), &"z".repeat(to - from));
        }
        // A long slice of an owned string copies into a shared buffer, so
        // slicing it again is a view.
        let o = StrData::Owned("w".repeat(300).into());
        let p = o.slice(10, 300).unwrap();
        let q = p.slice(10, 200).unwrap();
        assert_eq!(buf_of(&p), buf_of(&q));
        assert_eq!(q.as_str(), &"w".repeat(190));
    }

    #[test]
    fn owned_decode_transfers_the_vector_only_after_validation() {
        let mut bytes = super::super::rawbuf::with_capacity(137);
        bytes.extend_from_slice(L.as_bytes());
        bytes.push(0xff);
        let original = bytes.as_ptr();
        let mut bytes = StrData::take_utf8(bytes).expect_err("invalid UTF-8");
        assert_eq!(bytes.as_ptr(), original);
        assert_eq!(bytes.pop(), Some(0xff));
        assert_eq!(bytes.capacity(), 137);
        let text = StrData::take_utf8(bytes).expect("valid UTF-8");
        assert_eq!(text.as_str().as_ptr(), original);
        assert_eq!(text.as_str(), L);
    }

    #[test]
    fn long_decoded_strings_are_sliceable() {
        let short = StrData::sliceable("v".repeat(SLICEABLE_MIN - 1));
        assert!(matches!(short, StrData::Owned(_)));
        let long = StrData::sliceable("v".repeat(SLICEABLE_MIN));
        assert!(matches!(long, StrData::Shared { .. }));
        assert_eq!(long.accounted_bytes(), SLICEABLE_MIN);
        let line = long.slice(100, 190).unwrap();
        assert_eq!(buf_of(&long), buf_of(&line));
        drop(long);
        assert_eq!(line.as_str(), "v".repeat(90));
        assert_eq!(line.accounted_bytes(), 0);
    }

    #[test]
    fn slice_rejects_bad_offsets() {
        let a = shared(&"é".repeat(100));
        assert!(a.slice(1, 50).is_none(), "inside a UTF-8 sequence");
        assert!(a.slice(0, 201).is_none(), "past the end");
        assert_eq!(a.slice(2, 200).unwrap().as_str(), &"é".repeat(99));
    }

    #[test]
    fn concat_onto_a_view_keeps_other_strings_intact() {
        let a = shared(&"a".repeat(100));
        // Suffix view ends at the buffer's tail: append in place.
        let tail = a.slice(10, 100).unwrap();
        let grown = tail.concat("!");
        assert_eq!(buf_of(&a), buf_of(&grown));
        assert_eq!(grown.as_str(), "a".repeat(90) + "!");
        // Prefix view does not end at the tail: copy, leave `a` alone.
        let head = a.slice(0, 90).unwrap();
        let other = head.concat("?");
        assert_ne!(buf_of(&a), buf_of(&other));
        assert_eq!(other.as_str(), "a".repeat(90) + "?");
        assert_eq!(a.as_str(), "a".repeat(100));
        assert_eq!(head.as_str(), "a".repeat(90));
    }
}
