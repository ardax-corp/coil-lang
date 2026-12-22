//! Archive ABI adapters for the linked Coil vector implementation.
//! The adapters keep heap handles rooted and marshal Option results and
//! diagnostics. The method contract and storage edits live in memory/vector.coil.

use common::Value;

use crate::host_enum::pack_option_edge;
use crate::memory::{Heap, ObjArray, Object};

// Host IDs are frozen in common/src/host.rs. Keep the arguments signed
// until the method has validated them, including on wasm32.
fn method(id: u16, len: usize, a: i64, b: i64) -> (i64, i64) {
    unsafe extern "C" {
        fn coil_bootstrap_vector_method(ctx: *const u64, id: u64, args: u64) -> i64;
    }
    let mut args = [len as i64, a, b];
    // SAFETY: the bootstrap function reads these three words and can
    // normalize the start of a drain in the second word. It never allocates.
    let result = unsafe { coil_bootstrap_vector_method(std::ptr::null(), id.into(), args.as_mut_ptr() as u64) };
    (result, args[1])
}

fn pack_vec_option(heap: &mut Heap, value: Option<Value>) -> Value {
    pack_option_edge(heap, value).unwrap_or_else(|e| {
        panic!("{e}");
    })
}

/// [`pack_vec_option`] of an element taken out of an array whose element
/// kind is `kind`: a boxed `Some` takes that kind for its payload (a byte
/// element comes out a number). The builtin `Vec` thunks serve every `T`,
/// so the call's own layout bits carry no payload kind.
fn pack_vec_element(heap: &mut Heap, value: Option<Value>, kind: u8) -> Value {
    let kind = match kind {
        common::WORD_BYTE | common::WORD_F32 => common::WORD_SCALAR,
        k @ (common::WORD_SCALAR | common::WORD_POINTER) => k,
        _ => return pack_vec_option(heap, value),
    };
    let bits = crate::host_enum::current_host_enum_bits();
    if common::host_layout_base(bits) != common::HOST_ENUM_LAYOUT_BOXED || value.is_none() {
        return pack_vec_option(heap, value);
    }
    let bits = common::host_layout_base(bits) | u32::from(common::host_layout_with_kinds(kind, common::WORD_UNKNOWN));
    crate::host_enum::with_host_enum_bits(bits, || pack_vec_option(heap, value))
}

/// `Vec::with_capacity(n) -> Vec<T>` — empty growable array with reserved capacity.
pub fn host_vec_with_capacity(heap: &mut Heap, args: &[Value]) -> Value {
    let n = method(111, 0, args.first().map_or(0, |v| v.as_int()), 0).0 as usize;
    let (obj, _) = heap.alloc(ObjArray::with_capacity(n), Object::Array);
    Value::from(obj.addr())
}

/// `v.capacity() -> int`
pub fn host_vec_capacity(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let cap = match heap.array_at(handle.bits()) {
        Some(gc) => gc.as_ref().capacity(),
        _ => 0,
    };
    Value::from(cap as i64)
}

/// `v.reserve(additional) -> ()` — ensure capacity for `len + additional`.
pub fn host_vec_reserve(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let extra = method(113, 0, args.get(1).map_or(0, |v| v.as_int()), 0).0 as usize;
    if let Some(mut gc) = heap.array_at(handle.bits()) {
        gc.as_mut().reserve(extra);
        heap.account_array(gc.as_mut());
    }
    Value::from(0i64)
}

/// `v.clear() -> ()`
pub fn host_vec_clear(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    if let Some(mut gc) = heap.array_at(handle.bits()) {
        let removed = heap.rc_removed(gc.as_ref(), 0, gc.as_ref().len());
        gc.as_mut().clear();
        heap.rc_release_removed(removed);
    }
    Value::from(0i64)
}

/// `v.pop() -> Option<T>`
pub fn host_vec_pop(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    match heap.array_at(handle.bits()) {
        Some(mut gc) => {
            let kind = gc.as_ref().elem_kind();
            let len = gc.as_ref().len();
            let removed = heap.rc_removed(gc.as_ref(), len.saturating_sub(1), len);
            let v = gc.as_mut().pop();
            let out = pack_vec_element(heap, v, kind);
            heap.rc_release_removed(removed);
            out
        }
        _ => pack_vec_option(heap, None),
    }
}

/// `v.insert(i, x) -> ()` — panics when `i` is out of range (not clamped).
pub fn host_vec_insert(heap: &mut Heap, args: &[Value]) -> Result<Value, String> {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let index = args.get(1).map(|v| v.as_int()).unwrap_or(0);
    let value = args.get(2).copied().unwrap_or(Value::from(0i64));
    let Some(mut gc) = heap.array_at(handle.bits()) else {
        return Err("Vec::insert on non-array".to_string());
    };
    let len = gc.as_ref().len();
    if method(116, len, index, 0).0 < 0 {
        return Err(format!("Vec::insert: index {index} out of bounds (len {len})"));
    }
    gc.as_mut().insert(index as usize, value);
    heap.account_array(gc.as_mut());
    Ok(Value::from(0i64))
}

/// `v.remove(i) -> Option<T>`
pub fn host_vec_remove(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let index = args.get(1).map(|v| v.as_int()).unwrap_or(-1);
    match heap.array_at(handle.bits()) {
        Some(mut gc) => {
            let len = gc.as_ref().len();
            if method(117, len, index, 0).0 < 0 {
                pack_vec_option(heap, None)
            } else {
                let kind = gc.as_ref().elem_kind();
                let removed = heap.rc_removed(gc.as_ref(), index as usize, index as usize + 1);
                let v = gc.as_mut().remove(index as usize);
                let out = pack_vec_element(heap, Some(v), kind);
                heap.rc_release_removed(removed);
                out
            }
        }
        _ => pack_vec_option(heap, None),
    }
}

/// `vec_drain(v, from, to) -> ()`: drop elements `from..to`, in any array
/// form (a lane array's whole elements). Lane code's `pop` and `remove`
/// take the element out with it; a range past the end is cut to it.
pub fn host_vec_drain(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    if let Some(mut gc) = heap.array_at(handle.bits()) {
        let (n, start) = method(common::VEC_DRAIN_ID, gc.as_ref().len(),
            args.get(1).map_or(0, |v| v.as_int()), args.get(2).map_or(0, |v| v.as_int()));
        if n > 0 {
            let removed = heap.rc_removed(gc.as_ref(), start as usize, (start + n) as usize);
            gc.as_mut().drain_range(start as usize, (start + n) as usize);
            heap.rc_release_removed(removed);
        }
    }
    Value::from(0i64)
}

/// `vec_rotate_in(v, i) -> ()`: move the last element to `i`, the
/// elements from `i` up one, in any array form. Lane code's `insert`
/// pushes the element and then rotates it in; `i` past the end moves
/// nothing.
pub fn host_vec_rotate_in(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    if let Some(mut gc) = heap.array_at(handle.bits()) {
        let (at, _) = method(common::VEC_ROTATE_IN_ID, gc.as_ref().len(), args.get(1).map_or(0, |v| v.as_int()), 0);
        if at >= 0 { gc.as_mut().rotate_last_to(at as usize); }
    }
    Value::from(0i64)
}

/// `vec_drain` / `vec_rotate_in` (major 7 minor 3), after the lock primitives.
pub const VEC_MOVE_WIRING: &[(&str, usize, crate::HostValueFn)] =
    &[(common::VEC_DRAIN_NATIVE, 3, host_vec_drain), (common::VEC_ROTATE_IN_NATIVE, 2, host_vec_rotate_in)];

/// `vec_stamp(v, kinds) -> ()`: stamp the word kinds of an object a shared
/// generic body made of a type parameter's words. An array's element kind
/// (`WORD_SCALAR` or `WORD_POINTER`, [`ObjArray::set_elem_kind`]); a tuple's or
/// enum's payload kinds, packed (`common::pack_word_kinds`), added to those
/// its construction recorded (by its tag with [`common::VEC_STAMP_BY_TAG`]); an instance's own kinds of its generic slots
/// ([`crate::memory::ObjInstance::own_kinds`]), the same way.
pub fn host_vec_stamp(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let kinds = args.get(1).map_or(0, |v| v.as_int());
    stamp(heap, handle, kinds);
    Value::from(0i64)
}

fn stamp(heap: &mut Heap, handle: Value, kinds: i64) {
    match heap.find_object_by_addr(handle.bits()) {
        Some(Object::Array(mut gc)) => {
            let current = gc.as_ref().elem_kind();
            let (stamp, _) = method(common::VEC_STAMP_ID, 0, kinds, current.into());
            if let Ok(kind) = u8::try_from(stamp) {
                gc.as_mut().set_elem_kind(kind);
            }
        }
        Some(Object::Enum(mut gc)) => {
            let tag = gc.as_ref().tag;
            let k = if kinds & common::VEC_STAMP_BY_TAG != 0 {
                // Only a variant with words: a unit one is immortal.
                (tag < 4 && !gc.as_ref().payload.is_empty()).then(|| ((kinds >> (8 * tag)) & 0xff) as common::PackedKinds)
            } else {
                common::PackedKinds::try_from(kinds).ok()
            };
            if let Some(k) = k.filter(|&k| k != 0) {
                gc.as_mut().payload.add_kinds(k);
            }
        }
        Some(Object::Fn(mut gc)) => {
            if let Ok(k) = common::PackedKinds::try_from(kinds) {
                gc.as_mut().word_kinds |= k;
            }
        }
        Some(Object::Instance(mut gc)) => {
            // Counts follow the new kinds ([`Heap::rc_add_instance_kinds`]);
            // an array's walk reads a scalar kind as unknown and an enum's or
            // closure's words are counted as made, so those need none.
            if let Ok(k) = common::PackedKinds::try_from(kinds) {
                heap.rc_add_instance_kinds(&mut gc, k);
            }
        }
        _ => {}
    }
}

/// `vec_stamp` (MIR section format 19), after `startup_restore`.
pub const VEC_STAMP_WIRING: &[(&str, usize, crate::HostValueFn)] = &[(common::VEC_STAMP_NATIVE, 2, host_vec_stamp)];

/// Copy a fixed array into a fresh growable vec (`Vec::from`).
pub fn host_vec_from_array(heap: &mut Heap, args: &[Value]) -> Value {
    let handle = args.first().copied().unwrap_or(Value::from(0i64));
    let arr = match heap.array_at(handle.bits()) {
        Some(gc) => gc.as_ref().copy(),
        _ => ObjArray::with_capacity(0),
    };
    let (obj, _) = heap.alloc(arr, Object::Array);
    Value::from(obj.addr())
}

/// `vec_extend_range(dst, src, from, to) -> int`: append `src[from..to]`
/// to `dst` (a counted copy loop the compiler rewrote, which checked
/// `0 <= from < to <= src.len()`) and return `to`. `src` is an array or
/// a `string`, whose bytes are appended. The same array on both sides,
/// or a source this runtime does not copy, appends nothing and returns
/// `from`: the loop then runs scalar.
pub fn host_vec_extend_range(heap: &mut Heap, args: &[Value]) -> Value {
    let arg = |i: usize| args.get(i).copied().unwrap_or(Value::from(0i64));
    let (dst, src) = (arg(0).bits(), arg(1).bits());
    let (from, to) = (arg(2).as_int(), arg(3).as_int());
    if dst == src {
        return Value::from(from);
    }
    let Some(mut out) = heap.array_at(dst) else {
        return Value::from(from);
    };
    let (Ok(lo), Ok(hi)) = (usize::try_from(from), usize::try_from(to)) else {
        return Value::from(from);
    };
    let had = out.as_ref().len();
    // `src` is an array or a string: one header kind says which.
    if let Some(inp) = heap.array_at(src) {
        if method(common::VEC_EXTEND_RANGE_ID, inp.as_ref().len(), from, to).0 < 0 {
            return Value::from(from);
        }
        if heap.rc_copy_uniform_words(out, inp, lo, hi).is_some() {
            heap.account_array(out.as_mut());
            return Value::from(to);
        }
        out.as_mut().extend_from(inp.as_ref(), lo, hi);
    } else if let Some(s) = heap.str_at(src) {
        match s.as_ref().data.as_bytes().get(lo..hi) {
            Some(bytes) => out.as_mut().extend_bytes(bytes),
            None => return Value::from(from),
        }
    } else {
        return Value::from(from);
    }
    // A leaf: the copies it appended are its only new words.
    heap.rc_count_appended(out.as_ref(), had);
    heap.account_array(out.as_mut());
    Value::from(to)
}

/// `vec_fill(dst, v, n) -> int`: push `v` onto `dst` `n` times (a counted
/// fill loop the compiler rewrote).
pub fn host_vec_fill(heap: &mut Heap, args: &[Value]) -> Value {
    let arg = |i: usize| args.get(i).copied().unwrap_or(Value::from(0i64));
    let n = usize::try_from(method(common::VEC_FILL_ID, 0, arg(2).as_int(), 0).0).unwrap_or(0);
    if let Some(mut out) = heap.array_at(arg(0).bits()) {
        let value = arg(1);
        if heap.rc_fill_words(out, value, n).is_none() {
            let had = out.as_ref().len();
            out.as_mut().fill_push(value, n);
            heap.rc_count_appended(out.as_ref(), had);
        }
        heap.account_array(out.as_mut());
    }
    Value::from(0i64)
}

/// HostInvoke wiring for the bulk Vec natives (archive 6.1), after
/// `io::tty`.
pub const VEC_BULK_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::VEC_EXTEND_RANGE_NATIVE, 4, host_vec_extend_range),
    (common::VEC_FILL_NATIVE, 3, host_vec_fill),
];

/// Append-only HostInvoke wiring for Vec helpers.
pub const VEC_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    ("vec_with_capacity", 1, host_vec_with_capacity),
    ("vec_capacity", 1, host_vec_capacity),
    ("vec_reserve", 2, host_vec_reserve),
    ("vec_clear", 1, host_vec_clear),
    ("vec_pop", 1, host_vec_pop),
    ("vec_insert", 3, host_vec_insert_unused),
    ("vec_remove", 2, host_vec_remove),
    ("vec_from_array", 1, host_vec_from_array),
];

fn host_vec_insert_unused(_heap: &mut Heap, _args: &[Value]) -> Value {
    unreachable!("vec_insert is special-cased in host_natives::push_wiring")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Object;

    fn make_array(heap: &mut Heap, elems: &[i64]) -> Value {
        let elements: Vec<Value> = elems.iter().copied().map(Value::from).collect();
        let (obj, _) = heap.alloc(ObjArray::new(elements), Object::Array);
        Value::from(obj.addr())
    }

    fn array_ints(heap: &Heap, v: Value) -> Vec<i64> {
        match heap.find_object_by_addr(v.bits()) {
            Some(Object::Array(gc)) => gc.as_ref().iter().map(|e| e.as_int()).collect(),
            _ => panic!("expected array"),
        }
    }

    fn option_tag(heap: &Heap, v: Value) -> u32 {
        match heap.find_object_by_addr(v.bits()) {
            Some(Object::Enum(gc)) => gc.as_ref().tag,
            _ => panic!("expected Option enum"),
        }
    }

    fn option_some_int(heap: &Heap, v: Value) -> i64 {
        match heap.find_object_by_addr(v.bits()) {
            Some(Object::Enum(gc)) => {
                assert_eq!(gc.as_ref().tag, 1, "expected Option::Some");
                gc.as_ref().payload[0].as_int()
            }
            _ => panic!("expected Option enum"),
        }
    }

    /// `vec_extend_range` and `vec_fill` are leaves: with counts on, each
    /// copy they append gains an owner, as the snapshot diff around a call
    /// that writes words gave, and the words already there do not.
    #[test]
    fn appended_copies_count_themselves() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        let strs: Vec<Object> = (0..3).map(|i| heap.alloc(crate::memory::ObjString::from(format!("s{i}").as_str()), Object::String).0).collect();
        let words: Vec<Value> = strs.iter().map(|o| Value::from(o.addr())).collect();
        let mut src = ObjArray::new(words.clone());
        src.set_elem_kind(common::WORD_POINTER);
        let src = Value::from(heap.alloc(src, Object::Array).0.addr());
        let mut dst = ObjArray::new(vec![words[0]]);
        dst.set_elem_kind(common::WORD_POINTER);
        let dst = Value::from(heap.alloc(dst, Object::Array).0.addr());
        let counts = |strs: &[Object]| strs.iter().map(|o| o.rc_count()).collect::<Vec<_>>();
        let before = counts(&strs);
        let to = host_vec_extend_range(&mut heap, &[dst, src, Value::from(1i64), Value::from(3i64)]);
        assert_eq!(to.as_int(), 3);
        let after: Vec<u32> = counts(&strs).iter().zip(&before).map(|(a, b)| a - b).collect();
        assert_eq!(after, vec![0, 1, 1], "a word already there gains nothing");
        host_vec_fill(&mut heap, &[dst, words[2], Value::from(2i64)]);
        assert_eq!(strs[2].rc_count(), before[2] + 3);
    }

    #[test]
    fn fresh_slots_count_aliases_once_per_occurrence() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        let (item, _) = heap.alloc(crate::memory::ObjString::from("item"), Object::String);
        let word = Value::from(item.addr());
        let before = item.rc_count();
        let mut array = |words| {
            let mut a = ObjArray::new(words);
            a.set_elem_kind(common::WORD_POINTER);
            Value::from(heap.alloc(a, Object::Array).0.addr())
        };
        let src = array(vec![word, word, Value::from(0u64), word]);
        let dst = array(vec![word]);
        assert_eq!(item.rc_count(), before + 4);

        let lo = Value::from(1i64);
        let hi = Value::from(4i64);
        assert_eq!(host_vec_extend_range(&mut heap, &[dst, src, lo, hi]), hi);
        assert_eq!(item.rc_count(), before + 6);
        // The caller resumes the scalar loop on self-copy. Neither that
        // refusal nor an empty copy publishes another slot.
        assert_eq!(host_vec_extend_range(&mut heap, &[dst, dst, lo, hi]), lo);
        assert_eq!(host_vec_extend_range(&mut heap, &[dst, src, hi, hi]), hi);
        assert_eq!(item.rc_count(), before + 6);
        assert_eq!(heap.array_at(dst.bits()).unwrap().as_ref().len(), 4);
    }

    #[test]
    fn with_capacity_and_reserve_raise_capacity() {
        let mut heap = Heap::default();
        let v = host_vec_with_capacity(&mut heap, &[Value::from(8i64)]);
        assert!(host_vec_capacity(&mut heap, &[v]).as_int() >= 8);
        host_vec_reserve(&mut heap, &[v, Value::from(64i64)]);
        assert!(host_vec_capacity(&mut heap, &[v]).as_int() >= 64);
    }

    #[test]
    fn pop_heap_item_under_option_niche_does_not_box() {
        use crate::host_enum::{with_host_enum_layout, HostEnumLayout};
        let mut heap = Heap::default();
        let s = {
            let gc = heap.intern("x".to_string());
            Value::from(gc.as_ptr() as *mut u8 as u64)
        };
        let (obj, _) = heap.alloc(
            ObjArray::new(vec![s]),
            Object::Array,
        );
        let handle = Value::from(obj.addr());
        let live = heap.live_object_count();
        let some = with_host_enum_layout(HostEnumLayout::OptionNiche, || {
            host_vec_pop(&mut heap, &[handle])
        });
        assert_eq!(some.bits(), s.bits());
        assert_eq!(heap.live_object_count(), live, "niche pop must not alloc Option");
        let none = with_host_enum_layout(HostEnumLayout::OptionNiche, || {
            host_vec_pop(&mut heap, &[handle])
        });
        assert_eq!(none.as_int(), 0);
    }

    #[test]
    fn pop_empty_is_none_and_nonempty_is_some() {
        let mut heap = Heap::default();
        let v = make_array(&mut heap, &[7, 8]);
        let some = host_vec_pop(&mut heap, &[v]);
        assert_eq!(option_some_int(&heap, some), 8);
        assert_eq!(array_ints(&heap, v), vec![7]);
        let _ = host_vec_pop(&mut heap, &[v]);
        let none = host_vec_pop(&mut heap, &[v]);
        assert_eq!(option_tag(&heap, none), 0);
    }

    #[test]
    fn insert_in_range_and_rejects_oob() {
        let mut heap = Heap::default();
        let v = make_array(&mut heap, &[2, 3]);
        host_vec_insert(
            &mut heap,
            &[v, Value::from(0i64), Value::from(1i64)],
        )
        .expect("insert at 0");
        host_vec_insert(
            &mut heap,
            &[v, Value::from(3i64), Value::from(4i64)],
        )
        .expect("append at len");
        assert_eq!(array_ints(&heap, v), vec![1, 2, 3, 4]);
        assert!(
            host_vec_insert(&mut heap, &[v, Value::from(-1i64), Value::from(0i64)]).is_err()
        );
        assert!(
            host_vec_insert(&mut heap, &[v, Value::from(99i64), Value::from(0i64)]).is_err()
        );
    }

    #[test]
    fn remove_oob_and_invalid_handle_are_none() {
        let mut heap = Heap::default();
        let v = make_array(&mut heap, &[10]);
        let neg = host_vec_remove(&mut heap, &[v, Value::from(-1i64)]);
        assert_eq!(option_tag(&heap, neg), 0);
        let oob = host_vec_remove(&mut heap, &[v, Value::from(3i64)]);
        assert_eq!(option_tag(&heap, oob), 0);
        let bad = host_vec_remove(&mut heap, &[Value::from(0i64), Value::from(0i64)]);
        assert_eq!(option_tag(&heap, bad), 0);
    }

    #[test]
    fn clear_and_from_array_copy() {
        let mut heap = Heap::default();
        let src = make_array(&mut heap, &[1, 2]);
        let dst = host_vec_from_array(&mut heap, &[src]);
        host_vec_clear(&mut heap, &[dst]);
        assert_eq!(array_ints(&heap, dst), Vec::<i64>::new());
        assert_eq!(array_ints(&heap, src), vec![1, 2]);
        let empty = host_vec_from_array(&mut heap, &[Value::from(0i64)]);
        assert_eq!(array_ints(&heap, empty), Vec::<i64>::new());
    }

    #[test]
    fn wiring_names_are_stable() {
        let names: Vec<&str> = VEC_WIRING.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(
            names,
            [
                "vec_with_capacity",
                "vec_capacity",
                "vec_reserve",
                "vec_clear",
                "vec_pop",
                "vec_insert",
                "vec_remove",
                "vec_from_array",
            ]
        );
    }
}
