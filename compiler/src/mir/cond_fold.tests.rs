//! Which compares and branches a dominating branch decides.

use super::*;
use crate::mir::parse_func;

/// Fold `text`: the count, and whether a block still returns `v9` (the arm
/// each test puts behind the check that should fold). The result must still
/// verify, dominance included.
fn folded(text: &str) -> (usize, bool) {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    let n = cond_fold(&mut f);
    f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
    f.verify_dominance().unwrap_or_else(|e| panic!("{e}\n{f}"));
    let returns_v9 = f.blocks.iter().any(|b| matches!(b.term, Some(Terminator::Return { lo: Some(ValueId(9)), .. })));
    (n, returns_v9)
}

/// `if <first> { if <second> { return v9 } return v0 } return v1`: `v0`
/// the parameter `x`, `v1` and `v2` the constants `k1` and `k2`.
fn nested(first: &str, k1: i64, second: &str, k2: i64) -> String {
    format!(
        "func @f(v0: i64) -> i64 {{
bb0:
    v1 = iconst.i64 {k1}
    v2 = iconst.i64 {k2}
    v9 = iconst.i64 99
    v3 = {first}
    brif v3, bb1, bb3
bb1:
    v4 = {second}
    brif v4, bb4, bb2
bb2:
    return v0
bb3:
    return v1
bb4:
    return v9
}}"
    )
}

#[test]
fn a_checked_requires_decides_the_body_check() {
    // `requires x >= 1` then `if x < 1 { … }`: the arm goes.
    assert_eq!(folded(&nested("icmp.sge v0, v1", 1, "icmp.slt v0, v1", 1)), (2, false));
    // `x > 0` decides `x == 0` and `x <= 0` the same way.
    assert!(!folded(&nested("icmp.sgt v0, v1", 0, "icmp.eq v0, v2", 0)).1);
    assert!(!folded(&nested("icmp.sgt v0, v1", 0, "icmp.sle v0, v2", 0)).1);
    // The other constant: `x >= 5` decides `x < 3`.
    assert!(!folded(&nested("icmp.sge v0, v1", 5, "icmp.slt v0, v2", 3)).1);
    // Constant on the left: `x >= 5` decides `3 > x`.
    assert!(!folded(&nested("icmp.sge v0, v1", 5, "icmp.sgt v2, v0", 3)).1);
}

#[test]
fn an_implied_check_folds_to_the_taken_arm() {
    // `x >= 5` makes `x > 3` true: the `return v0` arm goes, `v9` stays.
    let mut f = parse_func(&nested("icmp.sge v0, v1", 5, "icmp.sgt v0, v2", 3)).unwrap();
    assert!(cond_fold(&mut f) > 0);
    f.verify().unwrap();
    assert!(!f.blocks.iter().any(|b| matches!(b.term, Some(Terminator::Return { lo: Some(ValueId(0)), .. }))), "{f}");
}

#[test]
fn a_check_the_facts_do_not_decide_stays() {
    // `x >= 1` says nothing about `x < 5`.
    assert_eq!(folded(&nested("icmp.sge v0, v1", 1, "icmp.slt v0, v2", 5)), (0, true));
    // `x != 1` says nothing about `x < 1`.
    assert_eq!(folded(&nested("icmp.ne v0, v1", 1, "icmp.slt v0, v2", 1)), (0, true));
    // Unsigned compares are `range_fold`'s.
    assert_eq!(folded(&nested("icmp.sge v0, v1", 1, "icmp.ult v0, v2", 1)), (0, true));
}

#[test]
fn facts_on_one_value_meet() {
    // `x >= 0`, then `x < 10`, then `x > 20`: never.
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 0
    v2 = iconst.i64 10
    v5 = iconst.i64 20
    v9 = iconst.i64 99
    v3 = icmp.sge v0, v1
    brif v3, bb1, bb5
bb1:
    v4 = icmp.slt v0, v2
    brif v4, bb2, bb5
bb2:
    v6 = icmp.sgt v0, v5
    brif v6, bb4, bb3
bb3:
    return v0
bb4:
    return v9
bb5:
    return v1
}";
    assert!(!folded(text).1);
}

#[test]
fn two_values_decide_their_own_compares() {
    // `a < b`, then `b <= a` (the same test turned round): never.
    let text = "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v9 = iconst.i64 99
    v2 = icmp.slt v0, v1
    brif v2, bb1, bb3
bb1:
    v3 = icmp.sle v1, v0
    brif v3, bb4, bb2
bb2:
    return v0
bb3:
    return v1
bb4:
    return v9
}";
    assert!(!folded(text).1);
}

#[test]
fn a_second_branch_on_the_same_condition_folds() {
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    v9 = iconst.i64 99
    brif v0, bb1, bb3
bb1:
    brif v0, bb2, bb4
bb2:
    return v1
bb3:
    return v1
bb4:
    return v9
}";
    assert_eq!(folded(text), (1, false));
}

#[test]
fn an_edge_into_a_join_proves_nothing() {
    // `bb2` is reached from both arms of `x >= 1`: `x < 1` there stays.
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 1
    v9 = iconst.i64 99
    v2 = icmp.sge v0, v1
    brif v2, bb2, bb1
bb1:
    jump bb2
bb2:
    v3 = icmp.slt v0, v1
    brif v3, bb4, bb3
bb3:
    return v0
bb4:
    return v9
}";
    assert_eq!(folded(text), (0, true));
}
