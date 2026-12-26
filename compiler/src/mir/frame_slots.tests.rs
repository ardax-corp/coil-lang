//! Which allocations go in their frame, and which parameters a body only
//! borrows.

use super::*;
use crate::mir::parse_func;

/// Label 7 borrows its parameter 0; nothing else borrows.
fn borrows(t: Label, i: usize) -> bool {
    t.0 == 7 && i == 0
}

fn frame(text: &str) -> HashSet<ValueId> {
    let f = parse_func(text).expect(text);
    frame_allocs(&f, &borrows, &|_| false)
}

/// `Some(n)` of a number, read by a callee that borrows it.
const BORROWED: &str = "func @f(v0: i64) -> i64 {
bb0:
    v1 = alloc.enum[1] 1, v0
    v2 = call.i64 7 v1
    v3 = rc.dec v1
    return v2
}";

#[test]
fn an_object_a_callee_borrows_goes_in_the_frame() {
    assert_eq!(frame(BORROWED), HashSet::from_iter([ValueId(1)]));
}

#[test]
fn an_object_a_callee_may_keep_stays_in_the_heap() {
    assert!(frame(&BORROWED.replace("call.i64 7", "call.i64 8")).is_empty());
}

#[test]
fn a_returned_object_stays_in_the_heap() {
    let text = "func @f(v0: i64) -> heapref {
bb0:
    v1 = alloc.enum[1] 1, v0
    v2 = call.i64 7 v1
    return v1
}";
    assert!(frame(text).is_empty());
}

#[test]
fn an_object_stored_in_another_stays_in_the_heap() {
    let text = "func @f(v0: i64, v4: heapref) -> i64 {
bb0:
    v1 = alloc.enum[1] 1, v0
    v2 = call.i64 7 v1
    v3 = heapsetfield.slot v4, v1, 0
    return v2
}";
    assert!(frame(text).is_empty());
}

#[test]
fn an_object_that_holds_an_object_stays_in_the_heap() {
    let text = "func @f(v0: heapref) -> i64 {
bb0:
    v1 = alloc.enum 1, v0
    v2 = call.i64 7 v1
    return v2
}";
    assert!(frame(text).is_empty());
}

#[test]
fn a_field_store_of_an_object_keeps_it_in_the_heap() {
    let text = "func @f(v0: i64, v4: heapref) -> i64 {
bb0:
    v1 = alloc.enum[1] 1, v0
    v3 = heapsetfield.slot v1, v4, 0
    v2 = call.i64 7 v1
    return v2
}";
    assert!(frame(text).is_empty());
}

#[test]
fn an_object_read_across_its_next_allocation_stays_in_the_heap() {
    // `v4` (the last pass's object) is read after the slot is made again.
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = alloc.enum[1] 1, v0
    jump bb1
bb1:
    v4 = phi.heapref [bb0: v1, bb1: v2]
    v2 = alloc.enum[1] 1, v0
    v3 = call.i64 7 v4
    v5 = call.i64 7 v2
    brif v6, bb1, bb2
bb2:
    return v3
}"
    .replace("    brif v6", "    v6 = bconst false\n    brif v6");
    let set = frame(&text);
    assert!(!set.contains(&ValueId(2)), "{set:?}");
}

#[test]
fn an_object_dead_before_its_next_allocation_goes_in_the_frame() {
    let text = "func @f(v0: i64) -> i64 {
bb0:
    jump bb1
bb1:
    v2 = alloc.enum[1] 1, v0
    v5 = call.i64 7 v2
    v7 = rc.dec v2
    v6 = bconst false
    brif v6, bb1, bb2
bb2:
    return v5
}";
    assert_eq!(frame(text), HashSet::from_iter([ValueId(2)]));
}

#[test]
fn a_tail_call_takes_the_frame() {
    let f = parse_func(BORROWED).unwrap();
    assert!(frame_allocs(&f, &borrows, &|b| b == f.entry).is_empty());
}

fn borrowed_of(texts: &[&str]) -> Vec<u64> {
    let fs: Vec<MirFunc> = texts.iter().map(|t| parse_func(t).expect(t)).collect();
    let refs: Vec<Option<&MirFunc>> = fs.iter().map(Some).collect();
    // Body `k` is label `k`.
    borrowed_params(&refs, &|t| Some(t.0 as usize).filter(|&k| k < fs.len()))
}

#[test]
fn a_body_that_reads_its_parameter_borrows_it() {
    let reads = "func @g(v0: heapref) -> i64 {
bb0:
    v1 = productload v0, 0
    return v1
}";
    let returns = "func @h(v0: heapref) -> heapref {
bb0:
    return v0
}";
    // Passes it on to `h`, which hands it back.
    let passes = "func @k(v0: heapref) -> i64 {
bb0:
    v1 = call.heapref 1 v0
    v2 = iconst.i64 0
    return v2
}";
    // Calls itself with it.
    let recurses = "func @r(v0: heapref, v1: i64) -> i64 {
bb0:
    v2 = productload v0, 0
    v3 = call.i64 3 v0, v2
    return v3
}";
    assert_eq!(borrowed_of(&[reads, returns, passes, recurses]), vec![1, 0, 0, 3]);
}

#[test]
fn a_store_the_runtime_makes_keeps_it_in_the_heap() {
    // An `int` word stored in a field not known to hold numbers: native
    // code hands that store to the runtime. (A jump ends the allocation's
    // line: the parser would read the next line's value as its word.)
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = alloc.object[1] 1, 1
    jump bb1
bb1:
    v3 = heapsetfield.slot v1, v0, 0
    v2 = call.i64 7 v1
    return v2
}";
    assert!(frame(text).is_empty());
    // A `float` word is a number whatever the field.
    assert_eq!(frame(&text.replace("v0: i64", "v0: f64")), HashSet::from_iter([ValueId(1)]));
}
