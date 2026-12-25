//! What the CFG cleanup merges, folds and keeps.

use super::*;
use crate::mir::parse_func;
use common::DebugLoc;

fn simplified(text: &str) -> (MirFunc, usize) {
    let mut f = parse_func(text).expect(text);
    f.verify().unwrap();
    let hits = cfg_simplify(&mut f);
    f.verify().unwrap();
    f.verify_dominance().unwrap();
    (f, hits)
}

fn jumps(f: &MirFunc) -> usize {
    f.blocks.iter().filter(|b| matches!(b.term, Some(Terminator::Jump { .. }))).count()
}

#[test]
fn a_chain_of_single_entry_jumps_is_one_block() {
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 1
    jump bb1
bb1:
    v2 = phi.i64 [bb0: v1]
    v3 = iadd v0, v2
    jump bb2
bb2:
    v4 = iadd v3, v3
    return v4
}";
    let (f, hits) = simplified(text);
    assert_eq!(f.blocks.len(), 1, "{f}");
    assert_eq!(hits, 2);
    // The φ is gone and its use reads the constant.
    assert!(!f.blocks[0].insts.iter().any(MirInst::is_phi), "{f}");
    assert!(f.blocks[0].insts.iter().any(|i| matches!(i, MirInst::Bin { lhs, rhs, .. } if *lhs == ValueId(0) && *rhs == ValueId(1))), "{f}");
}

#[test]
fn the_merged_terminator_keeps_its_location() {
    let text = "func @f(v0: i64) -> i64 {
bb0:
    jump bb1
bb1:
    v1 = iadd v0, v0
    return v1
}";
    let mut f = parse_func(text).expect(text);
    let at = DebugLoc::span(0, 10, 20);
    f.term_locs.insert(BlockId(0), DebugLoc::span(0, 1, 2));
    f.term_locs.insert(BlockId(1), at);
    assert_eq!(cfg_simplify(&mut f), 1);
    f.verify().unwrap();
    assert_eq!(f.blocks.len(), 1);
    assert_eq!(f.term_loc(BlockId(0)), at);
}

#[test]
fn a_branch_with_one_target_jumps() {
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    brif v0, bb1, bb1
bb1:
    v2 = phi.i64 [bb0: v1, bb0: v1]
    v3 = iadd v2, v2
    return v3
}";
    let (f, hits) = simplified(text);
    assert!(hits >= 1);
    assert_eq!(f.blocks.len(), 1, "{f}");
}

#[test]
fn a_branch_with_one_target_and_two_values_stays() {
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    v4 = iconst.i64 2
    brif v0, bb1, bb1
bb1:
    v2 = phi.i64 [bb0: v1, bb0: v4]
    v3 = iadd v2, v2
    return v3
}";
    let (f, hits) = simplified(text);
    assert_eq!(hits, 0);
    assert!(matches!(f.blocks[0].term, Some(Terminator::Br { .. })), "{f}");
}

#[test]
fn a_block_entered_twice_stays() {
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    brif v0, bb1, bb2
bb1:
    v2 = iadd v1, v1
    jump bb3
bb2:
    v3 = imul v1, v1
    jump bb3
bb3:
    v4 = phi.i64 [bb1: v2, bb2: v3]
    return v4
}";
    let (f, hits) = simplified(text);
    assert_eq!(hits, 0);
    assert_eq!(f.blocks.len(), 4, "{f}");
}

#[test]
fn a_loop_keeps_its_header_and_latch() {
    // bb1 heads the loop; bb2 (its body) has one way in but jumps back.
    let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 0
    jump bb1
bb1:
    v2 = phi.i64 [bb0: v1, bb2: v4]
    v3 = icmp.slt v2, v0
    brif v3, bb2, bb3
bb2:
    v5 = iconst.i64 1
    v4 = iadd v2, v5
    jump bb1
bb3:
    return v2
}";
    let (f, hits) = simplified(text);
    assert_eq!(hits, 0);
    assert_eq!(f.blocks.len(), 4, "{f}");
}

#[test]
fn a_merge_that_would_turn_a_back_edge_forward_is_skipped() {
    // bb0 jumps to bb2, whose branch goes back to bb1 (between them in
    // block order): from bb0 that edge would point forward.
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    jump bb2
bb1:
    v2 = iadd v1, v1
    return v2
bb2:
    brif v0, bb1, bb3
bb3:
    return v1
}";
    let (f, _) = simplified(text);
    assert!(matches!(f.blocks[f.entry.index()].term, Some(Terminator::Jump { .. })), "{f}");
}

#[test]
fn an_empty_split_into_a_phi_block_stays() {
    // bb2 splits bb0's branch edge into bb3's φ: `tidy` keeps it.
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    brif v0, bb1, bb2
bb1:
    v2 = iadd v1, v1
    jump bb3
bb2:
    jump bb3
bb3:
    v4 = phi.i64 [bb1: v2, bb2: v1]
    return v4
}";
    let (f, _) = simplified(text);
    assert_eq!(f.blocks.len(), 4, "{f}");
    assert_eq!(jumps(&f), 2);
}

#[test]
fn an_empty_forwarder_goes() {
    // bb3 only forwards bb1's and bb2's way on to bb5.
    let text = "func @f(v0: bool, v1: i64) -> i64 {
bb0:
    brif v0, bb1, bb2
bb1:
    v2 = iadd v1, v1
    jump bb3
bb2:
    v3 = imul v1, v1
    jump bb3
bb3:
    jump bb4
bb4:
    jump bb5
bb5:
    return v1
}";
    let (f, hits) = simplified(text);
    assert!(hits > 0);
    let forwarders = f.blocks.iter().filter(|b| b.insts.is_empty() && matches!(b.term, Some(Terminator::Jump { .. }))).count();
    assert_eq!(forwarders, 0, "{f}");
    assert_eq!(f.blocks.len(), 4, "{f}");
}

#[test]
fn a_debugger_body_keeps_its_blocks() {
    let text = "func @f(v0: i64) -> i64 {
bb0:
    jump bb1
bb1:
    v1 = iadd v0, v0
    return v1
}";
    let mut f = parse_func(text).expect(text);
    f.debug_keep = true;
    assert_eq!(cfg_simplify(&mut f), 0);
    assert_eq!(f.blocks.len(), 2);
}
