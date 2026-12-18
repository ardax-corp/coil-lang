//! Byte-offset `string` natives (`byte_at`, `slice_bytes`, `find_from`,
//! `rfind`, `match_at`).
//!
//! They read the string in place. `text::*` helpers used to go through
//! `to_bytes`, which copies every byte into an 8-byte `Value` on each call.
//! Offsets are byte offsets, as in `bytes::*`; `s.len()` is the byte length.

use common::Value;

use crate::memory::{EnumPayload, Heap};

/// Tag indices for [`StringError`](common::BUILTIN_STRING_ERROR_ENUM).
#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StringErrorTag {
    /// `from_bytes` on bytes that are not UTF-8.
    InvalidUtf8 = 0,
    /// `slice_bytes` with an offset inside a character.
    NotCharBoundary = 1,
}

/// Allocate a `StringError` variant.
pub fn alloc_string_error(heap: &mut Heap, tag: StringErrorTag) -> Value {
    let _ = common::BUILTIN_STRING_ERROR_VARIANTS;
    heap.alloc_enum_value(tag as u32, EnumPayload::empty())
}

/// `Result<T, StringError>` encoding of a host result.
pub fn as_string_result_value(heap: &mut Heap, r: Result<Value, StringErrorTag>) -> Value {
    let mapped = r.map_err(|tag| alloc_string_error(heap, tag));
    crate::host_enum::pack_result_or_panic(heap, mapped)
}

/// Run `f` on the UTF-8 content of string `v`; non-strings read as `""`
/// (the typechecker rejects them).
fn with_str<R>(heap: &Heap, v: Value, f: impl FnOnce(&str) -> R) -> R {
    match heap.str_at(v.bits()) {
        Some(gc) => f(gc.as_ref().data.as_str()),
        None => f(""),
    }
}

fn find_from(hay: &[u8], needle: &[u8], start: i64) -> i64 {
    let start = start.clamp(0, hay.len() as i64) as usize;
    if needle.is_empty() {
        return start as i64;
    }
    memchr::memmem::find(&hay[start..], needle).map_or(-1, |i| (start + i) as i64)
}

fn rfind(hay: &[u8], needle: &[u8]) -> i64 {
    if needle.is_empty() {
        return hay.len() as i64;
    }
    memchr::memmem::rfind(hay, needle).map_or(-1, |i| i as i64)
}

fn match_at(hay: &[u8], needle: &[u8], at: i64) -> bool {
    usize::try_from(at)
        .ok()
        .and_then(|at| hay.get(at..at.checked_add(needle.len())?))
        .is_some_and(|w| w == needle)
}

/// The byte at offset `i` of `s`, or `-1` out of range.
#[inline]
pub(crate) fn byte_at(s: &[u8], i: i64) -> i64 {
    usize::try_from(i)
        .ok()
        .and_then(|i| s.get(i))
        .map_or(-1, |&b| b as i64)
}

/// [`string_byte_at`] on a string word.
pub(crate) fn byte_at_value(heap: &Heap, s: Value, i: i64) -> i64 {
    with_str(heap, s, |s| byte_at(s.as_bytes(), i))
}

/// `byte_at(s, i) -> int`: the byte at offset `i`, or `-1` out of range.
pub fn string_byte_at(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(byte_at_value(heap, args[0], args[1].as_int()))
}

/// `slice_bytes(s, start, end) -> Result<string, IoError>`. Offsets clamp to
/// `[0, s.len()]` (and `end` to at least `start`); `Err(InvalidInput)` when an
/// offset falls inside a UTF-8 sequence.
pub fn string_slice_bytes(heap: &mut Heap, args: &[Value]) -> Value {
    let (start, end) = (args[1].as_int(), args[2].as_int());
    let part = match heap.str_at(args[0].bits()) {
        Some(gc) => {
            let n = gc.as_ref().data.len() as i64;
            let start = start.clamp(0, n) as usize;
            let end = end.clamp(start as i64, n) as usize;
            heap.alloc_slice(gc, start, end)
        }
        None => Some(heap.alloc_string(String::new())),
    };
    let r = match part {
        Some(gc) => Ok(Value::from(gc.as_ptr() as *mut u8 as u64)),
        None => Err(StringErrorTag::NotCharBoundary),
    };
    as_string_result_value(heap, r)
}

/// `string_keep(s) -> string`: `s` as a place that keeps it past its body
/// stores it. A view that pins a buffer much larger than itself
/// ([`crate::memory::StrData::pins`]) is compacted, so it does not keep a
/// file read alive; anything else is `s` itself. It takes the caller's
/// owner of `s` and returns one of its result (the compiler counts it so).
/// A view the caller owns alone is compacted in place: no other word names
/// the object, and its bytes stay the same. A shared one is copied: the
/// copy is made with that owner, and `s` loses the one it gave.
pub fn string_keep(heap: &mut Heap, args: &[Value]) -> Value {
    use crate::memory::{ObjString, Object, StrData};
    let v = args[0];
    let Some(gc) = heap.str_at(v.bits()) else {
        return v;
    };
    use crate::memory::Retention;
    let obj = Object::String(gc);
    let exclusive = heap.rc_counting() && !obj.is_xheap() && obj.rc_count() == 1;
    let action = gc.as_ref().data.retention(exclusive);
    if action == Retention::Keep {
        return v;
    }
    let s = gc.as_ref().data.as_str();
    let data = StrData::shared_copy(s).expect("a shared view has a u32 length");
    if action == Retention::Replace {
        let (old, new) = (gc.as_ref().data.accounted_bytes(), data.accounted_bytes());
        gc.payload_mut().data = data;
        heap.account_resize(old, new);
        return v;
    }
    let (copy, _) = heap.alloc(ObjString::from_data(data), Object::String);
    if heap.rc_counting() {
        heap.rc_inc_obj(copy);
        heap.rc_drop(v);
    }
    Value::from(copy.addr())
}

/// `string_concat(a, b) -> string`: `a + b`, `string`'s `Add`
/// ([`crate::memory::StrData::concat`]). `b` goes in place after `a` when
/// `a` ends at its shared buffer's tail, so building a string with
/// `s = s + x` is linear; otherwise both are copied into a new buffer with
/// room to grow. Both arguments are borrowed; the result is a new string.
pub fn string_concat(heap: &mut Heap, args: &[Value]) -> Value {
    use crate::memory::{ObjString, Object};
    // A string word may name a literal or another heap's string, which
    // `Heap::str_at` does not find: read the object's own header.
    let string = |v: Value| match v.bits() {
        0 => None,
        // SAFETY: both arguments are `string` words, live for this call.
        addr => match unsafe { Object::from_header(addr) } {
            Some(Object::String(g)) => Some(g),
            _ => None,
        },
    };
    // SAFETY: a live string argument outlives this call.
    let tail = string(args[1]).map_or("", |t| unsafe {
        &*std::ptr::from_ref(t.as_ref().data.as_str())
    });
    let joined = match string(args[0]) {
        Some(head) => head.as_ref().concat(tail),
        None => ObjString::new(tail.to_owned()),
    };
    Value::from(heap.alloc(joined, Object::String).0.addr())
}

/// [`string_concat`], wired after `io::wait_fd` / `io::wait_handle` (archive 8.60).
pub const STRING_CONCAT_WIRING: &[(&str, usize, crate::HostValueFn)] =
    &[(common::STRING_CONCAT_NATIVE, 2, string_concat)];

/// [`string_keep`], wired after the thread buffers (archive 8.36).
pub const STRING_KEEP_WIRING: &[(&str, usize, crate::HostValueFn)] =
    &[(common::STRING_KEEP_NATIVE, 1, string_keep)];

/// `find_from(hay, needle, start) -> int`: first offset `>= start` of
/// `needle`, or `-1`. An empty needle matches at the clamped `start`.
pub fn string_find_from(heap: &mut Heap, args: &[Value]) -> Value {
    let start = args[2].as_int();
    let at = with_str(heap, args[0], |hay| {
        with_str(heap, args[1], |needle| {
            find_from(hay.as_bytes(), needle.as_bytes(), start)
        })
    });
    Value::from(at)
}

/// `rfind(hay, needle) -> int`: last offset of `needle`, or `-1`. An empty
/// needle matches at `hay.len()`.
pub fn string_rfind(heap: &mut Heap, args: &[Value]) -> Value {
    let at = with_str(heap, args[0], |hay| {
        with_str(heap, args[1], |needle| {
            rfind(hay.as_bytes(), needle.as_bytes())
        })
    });
    Value::from(at)
}

/// `match_at(s, needle, at) -> bool`: `needle` occurs at byte offset `at`.
pub fn string_match_at(heap: &mut Heap, args: &[Value]) -> Value {
    let at = args[2].as_int();
    let hit = with_str(heap, args[0], |s| {
        with_str(heap, args[1], |needle| {
            match_at(s.as_bytes(), needle.as_bytes(), at)
        })
    });
    Value::from(hit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Object;

    #[test]
    fn find_from_matches_bytes_find_from() {
        assert_eq!(find_from(b"a,b,c", b",", 0), 1);
        assert_eq!(find_from(b"a,b,c", b",", 2), 3);
        assert_eq!(find_from(b"a,b,c", b",", 4), -1);
        assert_eq!(find_from(b"abc", b"", 9), 3);
        assert_eq!(find_from(b"abc", b"", -4), 0);
        assert_eq!(find_from(b"ab", b"abc", 0), -1);
    }

    #[test]
    fn rfind_and_match_at() {
        assert_eq!(rfind(b"a,b,c", b","), 3);
        assert_eq!(rfind(b"abc", b""), 3);
        assert_eq!(rfind(b"abc", b"x"), -1);
        assert!(match_at(b"hello", b"he", 0));
        assert!(match_at(b"hello", b"lo", 3));
        assert!(!match_at(b"hello", b"lo", 4));
        assert!(!match_at(b"hello", b"he", -1));
        assert!(match_at(b"hello", b"", 5));
        assert!(!match_at(b"hello", b"", 6));
    }

    fn str_val(heap: &mut Heap, s: &str) -> Value {
        let gc = heap.alloc_string(s.to_string());
        Value::from(gc.as_ptr() as *mut u8 as u64)
    }

    fn ok_str(heap: &Heap, r: Value) -> Value {
        match heap.find_object_by_addr(r.bits()) {
            Some(Object::Enum(gc)) => {
                assert_eq!(gc.as_ref().tag, 0, "expected Ok");
                gc.as_ref().payload[0]
            }
            _ => panic!("expected Result"),
        }
    }

    #[test]
    fn keep_compacts_a_view_that_pins_a_larger_buffer() {
        let mut heap = Heap::default();
        let text: String = (0..10_000)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        let data = crate::memory::StrData::sliceable(text.clone());
        let (src, _) = heap.alloc(crate::memory::ObjString::from_data(data), Object::String);
        let src = Value::from(src.addr());
        let small = string_slice_bytes(
            &mut heap,
            &[src, Value::from(100_i64), Value::from(140_i64)],
        );
        let small = ok_str(&heap, small);
        let big = string_slice_bytes(
            &mut heap,
            &[src, Value::from(0_i64), Value::from(5_000_i64)],
        );
        let big = ok_str(&heap, big);
        let pins = |heap: &Heap, v: Value| {
            heap.str_at(v.bits())
                .expect("a string")
                .as_ref()
                .data
                .pins()
        };
        assert!(pins(&heap, small), "a 40-byte view of 10000 bytes pins");
        assert!(!pins(&heap, big), "a view of half the buffer does not");

        let read = |heap: &Heap, v: Value| {
            heap.str_at(v.bits())
                .expect("a string")
                .as_ref()
                .data
                .as_str()
                .to_string()
        };
        let kept = string_keep(&mut heap, &[small]);
        if heap.rc_counting() {
            assert_eq!(
                kept.bits(),
                small.bits(),
                "a view the caller owns alone is compacted in place"
            );
        }
        assert!(!pins(&heap, kept));
        assert_eq!(read(&heap, kept), &text[100..140]);

        // A view with another owner is copied.
        let other = string_slice_bytes(
            &mut heap,
            &[src, Value::from(200_i64), Value::from(240_i64)],
        );
        let other = ok_str(&heap, other);
        heap.rc_inc_obj(Object::String(heap.str_at(other.bits()).expect("a string")));
        let copy = string_keep(&mut heap, &[other]);
        assert_ne!(copy.bits(), other.bits(), "a shared pinning view is copied");
        assert!(!pins(&heap, copy) && pins(&heap, other));
        assert_eq!(read(&heap, copy), &text[200..240]);
        assert_eq!(
            string_keep(&mut heap, &[big]).bits(),
            big.bits(),
            "a large view is kept as is"
        );
        assert_eq!(
            string_keep(&mut heap, &[src]).bits(),
            src.bits(),
            "the buffer's owner is kept as is"
        );
    }

    #[test]
    fn byte_at_and_slice_bytes() {
        let mut heap = Heap::default();
        let s = str_val(&mut heap, "hé!");
        let at = |heap: &mut Heap, i: i64| string_byte_at(heap, &[s, Value::from(i)]).as_int();
        assert_eq!(at(&mut heap, 0), b'h' as i64);
        assert_eq!(at(&mut heap, 3), b'!' as i64);
        assert_eq!(at(&mut heap, 4), -1);
        assert_eq!(at(&mut heap, -1), -1);

        let ok = string_slice_bytes(&mut heap, &[s, Value::from(1_i64), Value::from(3_i64)]);
        let mid = string_slice_bytes(&mut heap, &[s, Value::from(2_i64), Value::from(4_i64)]);
        let clamp = string_slice_bytes(&mut heap, &[s, Value::from(-5_i64), Value::from(99_i64)]);
        let tag = |heap: &Heap, v: Value| match heap.find_object_by_addr(v.bits()) {
            Some(Object::Enum(gc)) => gc.as_ref().tag,
            _ => panic!("expected Result"),
        };
        assert_eq!(tag(&heap, ok), 0);
        assert_eq!(tag(&heap, mid), 1, "offset 2 is inside `é`");
        assert_eq!(tag(&heap, clamp), 0);
    }
}
