//! Typed views of the private Coil vector descriptor. Only the heap adapter
//! converts between allocator-owned buffers and a descriptor. T is a physical
//! slot (u8, f32 or Value), never a Rust owner of a managed object.
use super::{ByteAllocator, RawBuf};
use allocator_api2::alloc::Allocator;
use std::alloc::Layout;
use std::ops::{Deref, DerefMut, Range};
use std::ptr::NonNull;

#[repr(C)]
pub struct Vector<T: Copy> {
    ptr: NonNull<T>,
    len: usize,
    cap: usize,
}

// Like a boxed slice, the descriptor uniquely owns the allocation. Its prefix
// keeps the allocating pool live across thread handoffs.
unsafe impl<T: Copy + Send> Send for Vector<T> {}
unsafe impl<T: Copy + Sync> Sync for Vector<T> {}

#[repr(u64)]
enum Edit {
    Reserve,
    Exact,
    Splice,
    Fill,
    WordPush,
    Rotate,
    // `vector.coil`'s V_RELEASE. `Drop` frees directly; the variant keeps
    // the numbering of the ones after it.
    #[allow(dead_code)]
    Release,
    Retain,
    Read,
    Remove,
    Pop,
    Clear,
    Store,
}

unsafe extern "C" {
    fn coil_bootstrap_vector_convert(ctx: *const u64, spans: u64, count: u64) -> u64;
    fn coil_bootstrap_vector_edge(ctx: *const u64, shape: u64, first: u64) -> u64;
    fn coil_bootstrap_vector_run(ctx: *const u64, words: u64, len: u64) -> u64;
    fn coil_bootstrap_vector_edit(ctx: *const u64, header: u64, request: u64) -> u64;
}

pub(super) fn next_edge(words: &[common::Value], stride: usize, mask: u64, first: usize) -> usize {
    let shape = [
        words.as_ptr() as u64,
        words.len() as u64,
        stride as u64,
        mask,
        (first % stride) as u64,
    ];
    // SAFETY: the planner only reads the slice and its shape.
    unsafe {
        coil_bootstrap_vector_edge(std::ptr::null(), shape.as_ptr() as u64, first as u64) as usize
    }
}

pub(super) fn edges(
    words: &[common::Value],
    stride: usize,
    mask: u64,
    mut first: usize,
) -> impl Iterator<Item = usize> + '_ {
    std::iter::from_fn(move || {
        if first >= words.len() {
            return None;
        }
        let i = next_edge(words, stride, mask, first);
        first = i + 1;
        (i < words.len()).then_some(i)
    })
}

pub(super) fn owner_run(words: &[common::Value]) -> usize {
    // SAFETY: the planner reads only this initialized prefix.
    unsafe {
        coil_bootstrap_vector_run(std::ptr::null(), words.as_ptr() as u64, words.len() as u64)
            as usize
    }
}

// Byte operations only. The linked Coil code supplies checked byte lengths,
// the original allocation size and the initialized ranges to move.
unsafe extern "C" fn bytes<T>(op: u64, a: u64, b: u64, c: u64) -> u64 {
    let layout = |n| Layout::from_size_align(n as usize, align_of::<T>()).unwrap();
    unsafe {
        let block = match op as u16 {
            common::MEM_HOST_ALLOC_ID => ByteAllocator.allocate(layout(a)),
            common::MEM_HOST_RESIZE_ID => {
                ByteAllocator.grow(NonNull::new_unchecked(a as *mut u8), layout(b), layout(c))
            }
            common::MEM_HOST_FREE_ID => {
                ByteAllocator.deallocate(NonNull::new_unchecked(a as *mut u8), layout(b));
                return 0;
            }
            common::MEM_COPY_ID => {
                std::ptr::copy(b as *const u8, a as *mut u8, c as usize);
                return 0;
            }
            _ => unreachable!(),
        };
        block.map_or(0, |p| p.cast::<u8>().as_ptr() as u64)
    }
}

// Every bit pattern is a valid physical slot of these three types.
mod physical {
    pub trait Slot: Copy {}
    impl Slot for u8 {}
    impl Slot for u64 {}
    impl Slot for f32 {}
    impl Slot for common::Value {}
}

impl<T: physical::Slot> Vector<T> {
    pub(crate) fn convert<U: physical::Slot>(&mut self, src: &[U]) -> bool {
        self.reserve(src.len());
        let spans = [
            self.ptr.as_ptr().wrapping_add(self.len) as u64,
            src.as_ptr() as u64,
            size_of::<U>().trailing_zeros() as u64,
            size_of::<T>().trailing_zeros() as u64,
        ];
        // SAFETY: the initialized input and reserved suffix are disjoint.
        // Partial writes from an inexact conversion remain outside the prefix.
        if unsafe {
            coil_bootstrap_vector_convert(std::ptr::null(), spans.as_ptr() as u64, src.len() as u64)
        } == 0
        {
            return false;
        }
        self.len += src.len();
        true
    }
}

impl<T: Copy> Vector<T> {
    pub(super) const OFFSETS: [u32; 3] = [
        std::mem::offset_of!(Self, ptr) as u32,
        std::mem::offset_of!(Self, len) as u32,
        std::mem::offset_of!(Self, cap) as u32,
    ];

    pub(crate) fn with_capacity(cap: usize) -> Self {
        const {
            assert!(matches!(size_of::<T>(), 1 | 4 | 8));
        }
        let mut v = Self {
            ptr: NonNull::dangling(),
            len: 0,
            cap: 0,
        };
        if cap != 0 {
            assert!(
                v.edit(Edit::Exact, 0, 0, cap, 0),
                "vector allocation failed"
            );
        }
        v
    }

    pub(crate) fn from_slice(src: &[T], cap: usize) -> Self {
        let mut v = Self::with_capacity(cap);
        v.extend_from_slice(src);
        v
    }

    fn edit(&mut self, op: Edit, at: usize, remove: usize, add: usize, source: u64) -> bool {
        if self.edit_in_place(&op, at, remove, add, source) {
            return true;
        }
        let Some(header) = self.invoke(op, at, remove, add, source) else {
            return false;
        };
        self.ptr = NonNull::new(header[0] as *mut T).unwrap_or_else(NonNull::dangling);
        self.len = header[1] as usize;
        self.cap = header[2] as usize;
        true
    }

    /// The edits that neither allocate nor move a suffix: an append that
    /// fits the capacity, a pop and a clear. They do what `vector_edit`
    /// does for them without the call (#3599); anything else, including
    /// every argument it would refuse, goes to the planner.
    #[inline(always)]
    fn edit_in_place(&mut self, op: &Edit, at: usize, remove: usize, add: usize, source: u64) -> bool {
        match op {
            Edit::Splice | Edit::WordPush
                if at == self.len && remove == 0 && add != 0 && source != 0 && add <= self.cap - self.len =>
            {
                // SAFETY: the caller's source holds `add` initialized
                // slots outside this buffer, and the spare capacity
                // past `len` has room for them.
                unsafe {
                    std::ptr::copy_nonoverlapping(source as *const T, self.ptr.as_ptr().add(self.len), add);
                }
                self.len += add;
                true
            }
            Edit::Pop if remove != 0 && add == 0 && source != 0 && remove <= self.len => {
                self.len -= remove;
                // SAFETY: the caller's output has room for `remove` slots,
                // and those past the new length are initialized.
                unsafe {
                    std::ptr::copy_nonoverlapping(self.ptr.as_ptr().add(self.len), source as *mut T, remove);
                }
                true
            }
            Edit::Clear => {
                self.len = 0;
                true
            }
            _ => false,
        }
    }

    fn invoke(
        &self,
        op: Edit,
        at: usize,
        remove: usize,
        add: usize,
        source: u64,
    ) -> Option<[u64; 3]> {
        let services = [bytes::<T> as *const () as u64, 0];
        let mut header = [self.ptr.as_ptr() as u64, self.len as u64, self.cap as u64];
        let request = [
            size_of::<T>().trailing_zeros() as u64,
            op as u64,
            at as u64,
            remove as u64,
            add as u64,
            source,
            (isize::MAX as usize / size_of::<T>()) as u64,
        ];
        // SAFETY: the two arrays and any source/scratch are live through this
        // synchronous call. The Coil function checks bounds before mutation.
        let ok = unsafe {
            coil_bootstrap_vector_edit(
                services.as_ptr(),
                header.as_mut_ptr() as u64,
                request.as_ptr() as u64,
            )
        };
        (ok != 0).then_some(header)
    }

    pub(super) fn read_slot(&self, index: usize) -> Option<T> {
        if index < self.len {
            // SAFETY: slots below `len` are initialized.
            return Some(unsafe { self.ptr.as_ptr().add(index).read() });
        }
        let mut out = std::mem::MaybeUninit::uninit();
        self.invoke(Edit::Read, index, 1, 0, out.as_mut_ptr() as u64)?;
        // SAFETY: a successful read wrote exactly one initialized slot.
        Some(unsafe { out.assume_init() })
    }

    pub(super) fn store(&mut self, index: usize, src: &[T]) -> bool {
        self.edit(
            Edit::Store,
            index,
            src.len(),
            src.len(),
            src.as_ptr() as u64,
        )
    }

    pub(super) fn take(&mut self, index: Option<usize>, out: &mut [T]) -> bool {
        let op = if index.is_some() {
            Edit::Remove
        } else {
            Edit::Pop
        };
        self.edit(
            op,
            index.unwrap_or(0),
            out.len(),
            0,
            out.as_mut_ptr() as u64,
        )
    }

    fn take_one(&mut self, op: Edit, index: usize) -> Option<T> {
        let mut out = std::mem::MaybeUninit::uninit();
        if !self.edit(op, index, 1, 0, out.as_mut_ptr() as u64) {
            return None;
        }
        // SAFETY: the element was copied before the suffix moved.
        Some(unsafe { out.assume_init() })
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn reserve(&mut self, extra: usize) {
        assert!(self.try_reserve(extra), "vector capacity overflow");
    }

    pub(super) fn try_reserve(&mut self, extra: usize) -> bool {
        extra <= self.cap - self.len || self.edit(Edit::Reserve, self.len, 0, extra, 0)
    }

    pub(super) fn push_slot(&mut self, value: T, word: bool) {
        let op = if word { Edit::WordPush } else { Edit::Splice };
        assert!(
            self.edit(op, self.len, 0, 1, &value as *const T as u64),
            "vector push failed"
        );
    }

    pub fn push(&mut self, value: T) {
        self.push_slot(value, false);
    }

    pub fn pop(&mut self) -> Option<T> {
        self.take_one(Edit::Pop, 0)
    }

    pub fn insert(&mut self, i: usize, value: T) {
        self.insert_slice(i, &[value]);
    }

    pub(super) fn insert_slice(&mut self, i: usize, src: &[T]) {
        assert!(
            self.edit(Edit::Splice, i, 0, src.len(), src.as_ptr() as u64),
            "vector insert failed"
        );
    }

    pub fn extend_from_slice(&mut self, src: &[T]) {
        self.insert_slice(self.len, src);
    }

    pub fn remove(&mut self, i: usize) -> T {
        self.take_one(Edit::Remove, i)
            .expect("invalid vector index")
    }

    pub(super) fn erase(&mut self, r: Range<usize>) {
        assert!(self.edit(
            Edit::Splice,
            r.start,
            r.end.checked_sub(r.start).unwrap(),
            0,
            0
        ));
    }

    pub(super) fn rotate_last(&mut self, i: usize, width: usize) {
        let mut tmp = [std::mem::MaybeUninit::<T>::uninit(); 255];
        assert!(width <= tmp.len());
        assert!(self.edit(Edit::Rotate, i, width, width, tmp.as_mut_ptr() as u64));
    }

    pub(crate) fn retain_live(&mut self, live: &[common::Value]) {
        assert_eq!(self.len, live.len());
        assert!(self.edit(Edit::Retain, 0, 0, 0, live.as_ptr() as u64));
    }

    pub fn truncate(&mut self, n: usize) {
        if n < self.len {
            self.erase(n..self.len);
        }
    }

    pub fn clear(&mut self) {
        assert!(self.edit(Edit::Clear, 0, 0, 0, 0));
    }

    pub fn resize(&mut self, n: usize, value: T) {
        if n > self.len {
            assert!(self.edit(
                Edit::Fill,
                self.len,
                0,
                n - self.len,
                &value as *const T as u64
            ));
        } else {
            self.truncate(n);
        }
    }

    pub(crate) fn into_raw(self) -> RawBuf<T> {
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: transfers the only owner, preserving layout and allocator.
        unsafe { RawBuf::from_raw_parts_in(v.ptr.as_ptr(), v.len, v.cap, ByteAllocator) }
    }
}

impl<T: Copy> From<RawBuf<T>> for Vector<T> {
    fn from(v: RawBuf<T>) -> Self {
        const {
            assert!(matches!(size_of::<T>(), 1 | 4 | 8));
        }
        let (ptr, len, cap, _) = v.into_raw_parts_with_alloc();
        Self {
            ptr: NonNull::new(ptr).unwrap(),
            len,
            cap,
        }
    }
}

impl<T: Copy> Drop for Vector<T> {
    fn drop(&mut self) {
        if self.cap != 0 {
            // What `vector_edit`'s release does, without the call (#3599):
            // the whole capacity goes back through the same byte service.
            // SAFETY: the descriptor owns `cap` slots from this allocator.
            unsafe {
                bytes::<T>(
                    u64::from(common::MEM_HOST_FREE_ID),
                    self.ptr.as_ptr() as u64,
                    (self.cap * size_of::<T>()) as u64,
                    0,
                );
            }
        }
    }
}

impl<T: Copy> Deref for Vector<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: the initialized prefix belongs to this descriptor.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}
impl<T: Copy> DerefMut for Vector<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: the exclusive borrow covers the initialized prefix.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}
impl<T: Copy> Clone for Vector<T> {
    fn clone(&self) -> Self {
        let mut v = Self::with_capacity(self.len);
        v.extend_from_slice(self);
        v
    }
}
impl<'a, T: Copy> IntoIterator for &'a Vector<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::Value;

    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
    #[test]
    fn vector_core_links_without_machine() {
        let status = std::process::Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../scripts/check_vector_bootstrap.sh"
            ))
            .arg(concat!(env!("OUT_DIR"), "/libcoil_bootstrap.a"))
            .status()
            .expect("run standalone vector probe");
        assert!(status.success());
    }

    #[test]
    fn in_place_edits_match_the_planner_across_growth() {
        let mut v = Vector::<u8>::with_capacity(0);
        let mut want = Vec::new();
        for i in 0..100u8 {
            v.push(i);
            want.push(i);
            if i % 7 == 0 {
                v.extend_from_slice(&[i, i]);
                want.extend_from_slice(&[i, i]);
            }
            if i % 11 == 0 {
                assert_eq!(v.pop(), want.pop());
            }
            assert_eq!(&v[..], &want[..]);
            assert_eq!(v.read_slot(v.len() - 1), want.last().copied());
            assert_eq!(v.read_slot(v.len()), None);
        }
        let mut out = [0u8; 3];
        assert!(v.take(None, &mut out));
        assert_eq!(out[..], want[want.len() - 3..]);
        want.truncate(want.len() - 3);
        assert_eq!(&v[..], &want[..]);
        assert!(!v.take(None, &mut [0u8; 1000]), "a pop past the length is refused");
        v.clear();
        assert!(v.is_empty() && v.capacity() >= want.len());
        v.push(9);
        assert_eq!(&v[..], &[9]);
        assert_eq!(Vector::<Value>::with_capacity(0).pop(), None);
    }

    #[test]
    fn extend_copy_appends_the_whole_slice() {
        let mut b = crate::memory::rawbuf::with_capacity::<u8>(2);
        crate::memory::rawbuf::extend_copy(&mut b, b"ab");
        crate::memory::rawbuf::extend_copy(&mut b, &[b'c'; 300]);
        assert_eq!(b.len(), 302);
        assert_eq!(&b[..3], b"abc");
        assert!(b[2..].iter().all(|&c| c == b'c'));
    }

    #[test]
    fn vector_conversion_preserves_float32_boundaries() {
        let mut singles = Vec::new();
        for sign in [0, 1 << 31] {
            for exponent in 0..=255 {
                for fraction in [0, 1, 2, 0x3fffff, 0x400000, 0x7fffff] {
                    singles.push(f32::from_bits(sign | (exponent << 23) | fraction));
                }
            }
            for i in 0..23 {
                singles.push(f32::from_bits(sign | (1 << i)));
            }
        }
        let mut words = Vector::<Value>::with_capacity(0);
        assert!(words.convert(&singles));
        for (&word, &single) in words.iter().zip(&singles) {
            assert_eq!(word.bits(), f64::from(single).to_bits());
        }
        let mut roundtrip = Vector::<f32>::with_capacity(0);
        assert!(roundtrip.convert(&words));
        for (&a, &b) in singles.iter().zip(roundtrip.iter()) {
            assert_eq!(f64::from(a).to_bits(), f64::from(b).to_bits());
        }
        for f in [f64::MAX, f64::MIN_POSITIVE, 0.1, f64::from_bits(1)] {
            assert!(!roundtrip.convert(&[Value::from(1.0), Value::from(f)]));
            assert_eq!(roundtrip.len(), singles.len());
        }
    }

    #[test]
    fn vector_conversion_publishes_only_complete_byte_ranges() {
        let mut packed = Vector::<u8>::with_capacity(1);
        assert!(packed.convert(&[Value::from(255i64)]));
        assert!(!packed.convert(&[Value::from(42i64), Value::from(256i64)]));
        assert_eq!(&*packed, &[255]);
        let mut words = Vector::<Value>::with_capacity(0);
        assert!(words.convert(&packed));
        assert_eq!(words[0].as_int(), 255);
    }
}
