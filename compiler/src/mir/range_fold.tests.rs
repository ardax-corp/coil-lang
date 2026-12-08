//! Which unsigned range checks a dominating signed compare decides.

use super::*;
use crate::mir::parse_func;

/// Fold the checks in `text`: the count, and whether the arm a folded
/// check never takes (`return v0`, its only use of `v0` as a value) went.
/// The result must still verify, dominance included: the arm's block,
/// left with no branch into it, would otherwise be a root of its own.
fn folded(text: &str) -> (usize, bool) {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    let n = range_fold(&mut f);
    f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
    f.verify_dominance().unwrap_or_else(|e| panic!("{e}\n{f}"));
    let unsigned = f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::Cmp { op, .. } if op.is_unsigned()));
    assert_eq!(unsigned, n == 0, "{f}");
    let returns_v0 = f.blocks.iter().any(|b| matches!(b.term, Some(Terminator::Return { lo: Some(ValueId(0)), .. })));
    (n, !returns_v0)
}

/// `while i < n { if <check> { … } i = i + step }`, `i` from `start`.
fn counted(test: &str, check: &str, start: &str, step: &str) -> String {
    format!(
        "func @f(v0: i64) -> i64 {{
bb0:
    v1 = iconst.i64 {start}
    v2 = iconst.i64 {step}
    jump bb1
bb1:
    v3 = phi.i64 [bb0: v1, bb3: v4]
    v5 = {test}
    brif v5, bb2, bb4
bb2:
    v6 = {check}
    brif v6, bb5, bb3
bb3:
    v4 = iadd v3, v2
    jump bb1
bb4:
    return v3
bb5:
    return v0
}}"
    )
}

#[test]
fn a_check_inside_a_counted_loop_folds() {
    // The panic arm (`bb5`) goes.
    assert_eq!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "0", "1")), (1, true));
    assert_eq!(folded(&counted("icmp.sle v3, v0", "icmp.ugt v3, v0", "3", "1")), (1, true));
    // Always taken: the loop's latch goes instead, and `bb5` stays.
    assert_eq!(folded(&counted("icmp.sgt v0, v3", "icmp.ult v3, v0", "0", "2")), (1, false));
}

#[test]
fn a_check_the_loop_test_does_not_decide_stays() {
    // `i <= n` does not put `i` below `n`.
    assert_eq!(folded(&counted("icmp.sle v3, v0", "icmp.uge v3, v0", "0", "1")), (0, false));
    // A counter that may go negative.
    assert_eq!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "-1", "1")), (0, false));
    assert_eq!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "5", "-1")), (0, false));
    // Another bound.
    assert_eq!(folded(&counted("icmp.slt v3, v2", "icmp.uge v3, v0", "0", "1")), (0, false));
}

/// `if i >= 0 { if i + 2 < n { check i; check i + 2 } }`, the first test
/// `lower` (or none).
fn guarded(lower: &str) -> String {
    format!(
        "func @g(v0: i64, v1: i64) -> i64 {{
bb0:
    v2 = iconst.i64 0
    v3 = iconst.i64 2
    v4 = {lower}
    brif v4, bb1, bb4
bb1:
    v5 = iadd v1, v3
    v6 = icmp.slt v5, v0
    brif v6, bb2, bb5
bb2:
    v7 = icmp.uge v1, v0
    brif v7, bb6, bb3
bb3:
    v8 = icmp.uge v5, v0
    brif v8, bb6, bb7
bb4:
    return v2
bb5:
    return v3
bb6:
    return v0
bb7:
    return v1
}}"
    )
}

#[test]
fn a_bound_on_i_plus_k_and_a_lower_bound_decide_both_checks() {
    assert_eq!(folded(&guarded("icmp.sge v1, v2")), (2, true));
    assert_eq!(folded(&guarded("icmp.sgt v1, v2")), (2, true));
    // `i > -2` lets `i` be -1.
    let minus_two = guarded("icmp.sgt v1, v9").replace("v3 = iconst.i64 2\n", "v3 = iconst.i64 2\n    v9 = iconst.i64 -2\n");
    assert_eq!(folded(&minus_two), (0, false));
    // No lower bound.
    assert_eq!(folded(&guarded("icmp.slt v1, v0")), (0, false));
}
