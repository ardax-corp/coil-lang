//! Which joins become selects.

use super::*;
use crate::mir::parse_func;

fn formed(text: &str) -> (usize, MirFunc) {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    let n = form_selects(&mut f);
    f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
    f.verify_dominance().unwrap_or_else(|e| panic!("{e}\n{f}"));
    (n, f)
}

fn count(f: &MirFunc, pred: impl Fn(&MirInst) -> bool) -> usize {
    f.blocks.iter().flat_map(|b| &b.insts).filter(|i| pred(i)).count()
}

fn branches(f: &MirFunc) -> usize {
    f.blocks.iter().filter(|b| matches!(b.term, Some(Terminator::Br { .. }))).count()
}

/// `if x > n { x = n }; x`: the clamp's triangle.
const CLAMP: &str = "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v2 = icmp.sgt v0, v1
    brif v2, bb1, bb2
bb1:
    jump bb2
bb2:
    v3 = phi.i64 [bb0: v0, bb1: v1]
    return v3
}";

#[test]
fn a_clamp_picks_with_a_select() {
    let (n, f) = formed(CLAMP);
    assert_eq!(n, 1, "{f}");
    assert_eq!(branches(&f), 0, "{f}");
    assert_eq!(count(&f, MirInst::is_phi), 0, "{f}");
    // Taken (`x > n`) brings `n`.
    let sel = f.blocks.iter().flat_map(|b| &b.insts).find(|i| matches!(i, MirInst::Select { .. }));
    assert!(matches!(sel, Some(MirInst::Select { cond: ValueId(2), then: ValueId(1), els: ValueId(0), .. })), "{f}");
}

/// `if c { x & 15 } else { x ^ 7 }`: a diamond whose arms compute with
/// ops that cannot trap; they move ahead of the pick.
#[test]
fn a_diamond_of_cheap_arms_hoists_them() {
    let text = "func @f(v0: i64, v1: bool) -> i64 {
bb0:
    brif v1, bb1, bb2
bb1:
    v2 = iconst.i64 15
    v3 = iand v0, v2
    jump bb3
bb2:
    v4 = iconst.i64 7
    v5 = ixor v0, v4
    jump bb3
bb3:
    v6 = phi.i64 [bb1: v3, bb2: v5]
    return v6
}";
    let (n, f) = formed(text);
    assert_eq!(n, 1, "{f}");
    assert_eq!(branches(&f), 0, "{f}");
    assert_eq!(count(&f, |i| matches!(i, MirInst::Select { ty: MirTy::I64, then: ValueId(3), els: ValueId(5), .. })), 1, "{f}");
}

/// `if a > b { a } else { b }` on floats is a max: a select. A float
/// pick of other words keeps its branch, which a predictor may run ahead
/// of the test.
#[test]
fn a_float_pick_is_a_select_only_as_a_min_or_max() {
    let max = "func @f(v0: f64, v1: f64) -> f64 {
bb0:
    v2 = fcmp.ogt v0, v1
    brif v2, bb1, bb2
bb1:
    jump bb3
bb2:
    jump bb3
bb3:
    v3 = phi.f64 [bb1: v0, bb2: v1]
    return v3
}";
    let (n, f) = formed(max);
    assert_eq!(n, 1, "{f}");
    let other = max.replace("bb2:\n    jump bb3", "bb2:\n    v4 = fmul v1, v1\n    jump bb3").replace("bb2: v1]", "bb2: v4]");
    let (n, f) = formed(&other);
    assert_eq!(n, 0, "{f}");
    assert_eq!(branches(&f), 1, "{f}");
}

/// An arm that may trap (an `int` add that may overflow) runs only when
/// asked: the branch stays.
#[test]
fn an_arm_that_may_trap_stays_a_branch() {
    let text = CLAMP.replace("bb1:\n    jump bb2", "bb1:\n    v4 = iadd v1, v0\n    jump bb2").replace("bb1: v1]", "bb1: v4]");
    let (n, f) = formed(&text);
    assert_eq!(n, 0, "{f}");
    assert_eq!(branches(&f), 1, "{f}");
}

/// An arm with an effect (output) stays a branch.
#[test]
fn an_arm_with_an_effect_stays_a_branch() {
    let text = CLAMP.replace("bb1:\n    jump bb2", "bb1:\n    v4 = print v1\n    jump bb2");
    let (n, f) = formed(&text);
    assert_eq!(n, 0, "{f}");
    assert_eq!(branches(&f), 1, "{f}");
}

/// A join entered from a third block keeps its φ.
#[test]
fn a_join_with_another_way_in_stays() {
    let text = "func @f(v0: i64, v1: i64, v2: bool) -> i64 {
bb0:
    brif v2, bb1, bb2
bb1:
    jump bb4
bb2:
    v3 = icmp.sgt v0, v1
    brif v3, bb3, bb4
bb3:
    jump bb4
bb4:
    v4 = phi.i64 [bb1: v1, bb2: v0, bb3: v1]
    return v4
}";
    let (n, f) = formed(text);
    assert_eq!(n, 0, "{f}");
}

/// An `i64` word read from memory may hold an object a type does not
/// say: no select carries one.
#[test]
fn a_loaded_int_word_stays_a_phi() {
    let text = "func @f(v0: heapref, v1: i64) -> i64 {
bb0:
    v2 = productload v0, 0
    v3 = icmp.sgt v2, v1
    brif v3, bb1, bb2
bb1:
    jump bb2
bb2:
    v4 = phi.i64 [bb0: v2, bb1: v1]
    return v4
}";
    let mut f = parse_func(text).expect(text);
    f.types[2] = MirTy::I64;
    assert_eq!(form_selects(&mut f), 0, "{f}");
    // As a word of a ground number type, it is a number.
    f.scalar_words.insert(ValueId(2));
    assert_eq!(form_selects(&mut f), 1, "{f}");
    f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
}

/// The select's text form prints and parses back.
#[test]
fn a_select_round_trips_through_text() {
    let (_, f) = formed(CLAMP);
    let again = parse_func(&f.to_string()).expect("parse");
    assert_eq!(again.to_string(), f.to_string());
}
