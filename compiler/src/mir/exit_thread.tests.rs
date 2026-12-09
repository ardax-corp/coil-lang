//! Which back edges leave their loop at once.

use super::*;
use crate::mir::parse_func;

fn threaded(text: &str) -> (usize, MirFunc) {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    let n = thread_loop_exits(&mut f);
    f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
    f.verify_dominance().unwrap_or_else(|e| panic!("{e}\n{f}"));
    (n, f)
}

/// `while i < n && !ended { if i >= k { ended = true } else { s += i; i += 1 } }; return s`,
/// as lowered: the flag set on one way into the φ-only latch.
const FLAG: &str = "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v2 = iconst.i64 0
    v3 = bconst false
    v4 = bconst true
    v5 = iconst.i64 1
    jump bb1
bb1:
    v6 = phi.i64 [bb0: v2, bb5: v20]
    v7 = phi.bool [bb0: v3, bb5: v21]
    v8 = phi.i64 [bb0: v2, bb5: v22]
    v9 = icmp.slt v6, v0
    v10 = bnot v7
    v11 = iand v9, v10
    brif v11, bb2, bb6
bb2:
    v12 = icmp.sge v6, v1
    brif v12, bb3, bb4
bb3:
    jump bb5
bb4:
    v13 = iadd v8, v6
    v14 = iadd v6, v5
    jump bb5
bb5:
    v20 = phi.i64 [bb3: v6, bb4: v14]
    v21 = phi.bool [bb3: v4, bb4: v7]
    v22 = phi.i64 [bb3: v8, bb4: v13]
    jump bb1
bb6:
    return v8
}";

#[test]
fn setting_the_flag_leaves_the_loop() {
    let (n, f) = threaded(FLAG);
    assert_eq!(n, 1, "{f}");
    assert_eq!(f.block(BlockId(3)).term, Some(Terminator::Jump { dest: BlockId(6) }), "{f}");
    // The latch forgets that way in: the flag is now `false` round the loop.
    let MirInst::Phi { args, .. } = &f.block(BlockId(5)).insts[1] else { panic!("{f}") };
    assert_eq!(args.len(), 1, "{f}");
    // The return reads a φ of the header's sum and the one bb3 carries.
    let Some(Terminator::Return { .. }) = &f.block(BlockId(6)).term else { panic!("{f}") };
    assert!(matches!(&f.block(BlockId(6)).insts[..], [MirInst::Phi { args, .. }] if args.len() == 2), "{f}");
}

#[test]
fn a_flag_the_test_does_not_decide_stays() {
    // `ended || i < n`: `ended` true keeps the loop going.
    let text = FLAG.replace("v10 = bnot v7\n    v11 = iand v9, v10", "v10 = bnot v7\n    v11 = ior v9, v7");
    let (n, f) = threaded(&text);
    assert_eq!(n, 0, "{f}");
}

#[test]
fn a_header_that_can_trap_stays() {
    // An add can overflow: skipping the trip would skip its panic.
    let text = FLAG.replace("v9 = icmp.slt v6, v0", "v30 = iadd v6, v5\n    v9 = icmp.slt v30, v0");
    let (n, f) = threaded(&text);
    assert_eq!(n, 0, "{f}");
}

#[test]
fn a_header_value_read_after_the_loop_that_is_not_a_phi_stays() {
    let text = FLAG.replace("    return v8", "    v31 = iadd v8, v8\n    v32 = bnot v11\n    return v31");
    let (n, f) = threaded(&text);
    assert_eq!(n, 0, "{f}");
}

/// `while !done && i < n { if a[i] == x { last = i; done = true } else { i += 1 } }`:
/// the test is two blocks, both exits into one block.
const TWO_EXITS: &str = "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v2 = iconst.i64 0
    v3 = iconst.i64 -1
    v4 = bconst false
    v19 = bconst true
    v21 = iconst.i64 1
    jump bb1
bb1:
    v5 = phi.bool [bb0: v4, bb6: v41]
    v29 = phi.i64 [bb0: v2, bb6: v43]
    v39 = phi.i64 [bb0: v3, bb6: v46]
    v6 = bnot v5
    brif v6, bb2, bb7
bb2:
    v11 = icmp.slt v29, v0
    brif v11, bb3, bb7
bb3:
    v17 = icmp.eq v29, v1
    brif v17, bb4, bb5
bb4:
    jump bb6
bb5:
    v22 = iadd v29, v21
    jump bb6
bb6:
    v41 = phi.bool [bb4: v19, bb5: v5]
    v43 = phi.i64 [bb4: v29, bb5: v22]
    v46 = phi.i64 [bb4: v29, bb5: v39]
    jump bb1
bb7:
    v50 = phi.bool [bb1: v5, bb2: v5]
    v24 = iconst.i64 100
    v25 = imul v39, v24
    v27 = iadd v25, v29
    return v27
}";

#[test]
fn an_exit_the_test_reaches_from_two_blocks_takes_the_edge_too() {
    let (n, f) = threaded(TWO_EXITS);
    assert_eq!(n, 1, "{f}");
    assert_eq!(f.block(BlockId(4)).term, Some(Terminator::Jump { dest: BlockId(7) }), "{f}");
    // The exit's own φ takes the flag as the next trip would see it.
    let MirInst::Phi { args, .. } = &f.block(BlockId(7)).insts[0] else { panic!("{f}") };
    assert!(args.contains(&(BlockId(4), ValueId(19))), "{f}");
}

/// The same loop as first lowered: `!done && i < n` joins on a `bool` φ.
const JOIN: &str = "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v2 = iconst.i64 0
    v3 = iconst.i64 -1
    v4 = bconst false
    jump bb1
bb1:
    v5 = phi.bool [bb0: v4, bb7: v41]
    v29 = phi.i64 [bb0: v2, bb7: v43]
    v39 = phi.i64 [bb0: v3, bb7: v46]
    v6 = bnot v5
    v7 = bconst false
    brif v6, bb2, bb3
bb2:
    v11 = icmp.slt v29, v0
    jump bb3
bb3:
    v12 = phi.bool [bb1: v7, bb2: v11]
    brif v12, bb4, bb8
bb4:
    v17 = icmp.eq v29, v1
    brif v17, bb5, bb6
bb5:
    v19 = bconst true
    jump bb7
bb6:
    v21 = iconst.i64 1
    v22 = iadd v29, v21
    jump bb7
bb7:
    v41 = phi.bool [bb5: v19, bb6: v5]
    v43 = phi.i64 [bb5: v29, bb6: v22]
    v46 = phi.i64 [bb5: v29, bb6: v39]
    jump bb1
bb8:
    v24 = iconst.i64 100
    v25 = imul v39, v24
    v27 = iadd v25, v29
    return v27
}";

#[test]
fn a_test_split_over_a_bool_join_is_run_through() {
    let (n, f) = threaded(JOIN);
    assert_eq!(n, 1, "{f}");
    assert_eq!(f.block(BlockId(5)).term, Some(Terminator::Jump { dest: BlockId(8) }), "{f}");
}

#[test]
fn a_test_value_read_after_the_loop_stays() {
    let text = JOIN.replace("    return v27", "    v28 = bnot v12\n    return v27");
    let (n, f) = threaded(&text);
    assert_eq!(n, 0, "{f}");
}
