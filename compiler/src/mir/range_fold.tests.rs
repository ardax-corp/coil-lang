//! Which unsigned range checks a dominating signed compare decides.

use super::*;
use crate::mir::parse_func;

/// The constants the checks in `text` fold to, by dest.
fn folded(text: &str) -> Vec<(u32, bool)> {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    range_fold(&mut f);
    let mut out: Vec<(u32, bool)> = f
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MirInst::Const { dest, c: MirConst::Bool(c) } => Some((dest.0, *c)),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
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
    assert_eq!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "0", "1")), vec![(6, false)]);
    assert_eq!(folded(&counted("icmp.sgt v0, v3", "icmp.ult v3, v0", "0", "2")), vec![(6, true)]);
    assert_eq!(folded(&counted("icmp.sle v3, v0", "icmp.ugt v3, v0", "3", "1")), vec![(6, false)]);
}

#[test]
fn a_check_the_loop_test_does_not_decide_stays() {
    // `i <= n` does not put `i` below `n`.
    assert!(folded(&counted("icmp.sle v3, v0", "icmp.uge v3, v0", "0", "1")).is_empty());
    // A counter that may go negative.
    assert!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "-1", "1")).is_empty());
    assert!(folded(&counted("icmp.slt v3, v0", "icmp.uge v3, v0", "5", "-1")).is_empty());
    // Another bound.
    assert!(folded(&counted("icmp.slt v3, v2", "icmp.uge v3, v0", "0", "1")).is_empty());
}
