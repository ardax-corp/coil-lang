//! Loop exits a back edge already decides.
//!
//! A loop whose test reads a flag that a branch of the body sets
//!
//! ```text
//! while f < n && !ended {
//!     if done { ended = true; } else { ...; f += 1; }
//! }
//! ```
//!
//! goes round once more after `ended = true` only to fail the test. The
//! header's test is pure, and on that back edge the flag is a constant, so
//! the test's outcome is known there: the edge leaves the loop at once, as
//! a `break` would. With every edge that set it gone, the flag is `false`
//! on every way into the header, and SCCP folds its φ and its part of the
//! test away: the flag is no longer carried round the loop.
//!
//! A back edge is threaded when it is a `jump` to the header, or to a
//! latch that holds only φs and jumps to the header, and the header's test
//! comes out constant on it and sends it out of the loop. The header holds
//! only φs, constants, compares of numbers and `bool` logic, none of which
//! traps or has an effect, so skipping it changes nothing. The exit takes
//! a φ for each header value read after the loop, with the value the next
//! trip's header would have had (its own φs get that value too); every such
//! read must be in a block the exit dominates, every way into the exit must
//! be from the loop, and no other header value may be read after the loop.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::func::MirFunc;
use super::inst::{BlockId, MirBinOp, MirConst, MirInst, MirUnaryOp, Terminator, ValueId};
use super::licm::{LoopAnalysis, loop_analysis};
use super::ty::MirTy;

/// Thread every back edge whose exit is known. Returns how many it moved.
pub fn thread_loop_exits(func: &mut MirFunc) -> usize {
    if func.debug_keep {
        return 0;
    }
    let mut moved = 0;
    // One loop at a time: threading changes the loops and their φs.
    loop {
        let n = thread_one(func);
        if n == 0 {
            break;
        }
        moved += n;
    }
    moved
}

/// A back edge to move: `from` jumps out to the exit instead, leaving
/// `via` (the header, or a φ-only latch) one way in fewer.
struct Edge {
    from: BlockId,
    via: BlockId,
}

fn thread_one(func: &mut MirFunc) -> usize {
    let Some(LoopAnalysis { loops, preds, dom }) = loop_analysis(func) else { return 0 };
    for l in loops {
        let h = l.header;
        if !func.block(h).insts.iter().all(|i| skippable(func, i)) {
            continue;
        }
        let header_phis: HashMap<ValueId, &Vec<(BlockId, ValueId)>> = func
            .block(h)
            .insts
            .iter()
            .filter_map(|i| match i {
                MirInst::Phi { dest, args, .. } => Some((*dest, args)),
                _ => None,
            })
            .collect();
        // What each header φ would be on a way in: `(pred of h, from)`,
        // `from` a pred of a φ-only latch or the latch itself.
        let phi_on = |phi_args: &Vec<(BlockId, ValueId)>, e: &Edge| -> Option<ValueId> {
            if e.via == h {
                return phi_args.iter().find(|(p, _)| *p == e.from).map(|(_, v)| *v);
            }
            let v = phi_args.iter().find(|(p, _)| *p == e.via).map(|(_, v)| *v)?;
            match func.block(e.via).insts.iter().find(|i| i.dest() == v) {
                Some(MirInst::Phi { args, .. }) => args.iter().find(|(p, _)| *p == e.from).map(|(_, v)| *v),
                _ => Some(v),
            }
        };
        // Each back edge that the test sends out of the loop: where it
        // leaves (the exit, and the test block it leaves from), and the
        // test blocks it runs through.
        let mut edges: Vec<Edge> = Vec::new();
        let mut leave: Option<(BlockId, BlockId)> = None;
        let mut region: HashSet<BlockId> = HashSet::from_iter([h]);
        for &x in &preds[h.index()] {
            if !l.blocks.contains(&x) || func.block(x).term != Some(Terminator::Jump { dest: h }) {
                continue;
            }
            let mut candidates = vec![Edge { from: x, via: h }];
            if func.block(x).insts.iter().all(MirInst::is_phi) {
                candidates.pop();
                for &p in &preds[x.index()] {
                    if l.blocks.contains(&p) && func.block(p).term == Some(Terminator::Jump { dest: x }) {
                        candidates.push(Edge { from: p, via: x });
                    }
                }
            }
            for e in candidates {
                let Some((to, last, seen)) = run_test(func, &l.blocks, h, &|v| header_phis.get(&v).and_then(|args| phi_on(args, &e))) else {
                    continue;
                };
                if leave.is_some_and(|w| w != (to, last)) {
                    continue;
                }
                leave = Some((to, last));
                region.extend(seen);
                edges.push(e);
            }
        }
        let Some((exit, last)) = leave else {
            continue;
        };
        // Every way into the exit is from the loop, so the header's values
        // reach it on each (`!done && i < n` exits from two blocks).
        if !preds[exit.index()].iter().all(|p| l.blocks.contains(p)) {
            continue;
        }
        // Values of the test blocks other than the header's φs: not read
        // after the loop, where a threaded edge would bring no value for them.
        let region_defs: HashSet<ValueId> = region.iter().flat_map(|&b| func.block(b).insts.iter().map(|i| i.dest())).collect();
        // Header values read after the loop: only φs, and only where the
        // exit dominates.
        let mut read_after: Vec<ValueId> = Vec::new();
        let mut ok = true;
        for b in &func.blocks {
            if l.blocks.contains(&b.id) {
                continue;
            }
            let mut note = |v: ValueId, at: BlockId| {
                if region_defs.contains(&v) {
                    if !header_phis.contains_key(&v) || !dom.dominates(exit, at) {
                        ok = false;
                    } else if !read_after.contains(&v) {
                        read_after.push(v);
                    }
                }
            };
            for i in &b.insts {
                match i {
                    // The exit's own φs get the threaded edges' values below.
                    MirInst::Phi { .. } if b.id == exit => {}
                    MirInst::Phi { args, .. } => args.iter().for_each(|&(p, v)| note(v, p)),
                    _ => i.operands().into_iter().for_each(|v| note(v, b.id)),
                }
            }
            if let Some(t) = &b.term {
                t.uses().for_each(|v| note(v, b.id));
            }
        }
        if !ok {
            continue;
        }
        // What a threaded edge brings in place of the header's `v`.
        let along = |v: ValueId, e: &Edge| -> Option<ValueId> {
            if let Some(args) = header_phis.get(&v) {
                phi_on(args, e)
            } else if region_defs.contains(&v) {
                None
            } else {
                Some(v)
            }
        };
        // The exit's φs: each threaded edge brings what the header's way in
        // would have.
        let mut exit_args: Vec<Vec<(BlockId, ValueId)>> = Vec::new();
        for i in &func.block(exit).insts {
            let MirInst::Phi { args, .. } = i else { break };
            let Some(&(_, x)) = args.iter().find(|(p, _)| *p == last) else {
                ok = false;
                break;
            };
            let mut more = Vec::new();
            for e in &edges {
                match along(x, e) {
                    Some(y) => more.push((e.from, y)),
                    None => ok = false,
                }
            }
            exit_args.push(more);
        }
        if !ok {
            continue;
        }
        let mut incoming: Vec<(ValueId, Vec<(BlockId, ValueId)>)> = Vec::new();
        for &v in &read_after {
            let mut args: Vec<(BlockId, ValueId)> = preds[exit.index()].iter().map(|&q| (q, v)).collect();
            for e in &edges {
                let Some(x) = phi_on(header_phis[&v], e) else {
                    ok = false;
                    break;
                };
                args.push((e.from, x));
            }
            incoming.push((v, args));
        }
        if !ok {
            continue;
        }
        // Move the edges.
        for e in &edges {
            func.block_mut(e.from).term = Some(Terminator::Jump { dest: exit });
            for inst in &mut func.block_mut(e.via).insts {
                if let MirInst::Phi { args, .. } = inst {
                    args.retain(|(p, _)| *p != e.from);
                }
            }
        }
        // The exit's φs, and the reads after the loop renamed to them.
        let mut subst = HashMap::default();
        let mut phis = Vec::new();
        for (v, mut args) in incoming {
            let ty = func.ty(v);
            let dest = ValueId(func.types.len() as u32);
            func.types.push(ty);
            args.sort_by_key(|(p, _)| *p);
            phis.push(MirInst::Phi { dest, ty, args });
            subst.insert(v, dest);
        }
        let below: HashSet<BlockId> = func.blocks.iter().map(|b| b.id).filter(|&b| !l.blocks.contains(&b) && dom.dominates(exit, b)).collect();
        for b in &mut func.blocks {
            let inside = below.contains(&b.id);
            for i in &mut b.insts {
                match i {
                    MirInst::Phi { args, .. } => {
                        for (p, v) in args.iter_mut() {
                            if below.contains(p)
                                && let Some(&w) = subst.get(v)
                            {
                                *v = w;
                            }
                        }
                    }
                    _ if inside => i.rewrite_values(&|v| subst.get(&v).copied().unwrap_or(v)),
                    _ => {}
                }
            }
            if inside && let Some(t) = &mut b.term {
                t.rewrite_values(&|v| subst.get(&v).copied().unwrap_or(v));
            }
        }
        for slot in func.debug_slots.values_mut() {
            if let Some(&w) = subst.get(slot) {
                *slot = w;
            }
        }
        let insts = &mut func.block_mut(exit).insts;
        for (i, more) in insts.iter_mut().zip(exit_args) {
            if let MirInst::Phi { args, .. } = i {
                args.extend(more);
                args.sort_by_key(|(p, _)| *p);
            }
        }
        let at = insts.iter().take_while(|i| i.is_phi()).count();
        insts.splice(at..at, phis);
        return edges.len();
    }
    0
}

/// An op the header may hold for a skipped trip: no trap, no effect.
fn skippable(func: &MirFunc, inst: &MirInst) -> bool {
    match inst {
        MirInst::Phi { .. } | MirInst::Const { .. } | MirInst::Select { .. } => true,
        MirInst::Cmp { ty, .. } => matches!(ty, MirTy::I64 | MirTy::F64 | MirTy::Bool),
        MirInst::Unary { op: MirUnaryOp::Not, src, .. } => func.ty(*src) == MirTy::Bool,
        MirInst::Bin { op: MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor, ty: MirTy::Bool, .. } => true,
        _ => false,
    }
}

/// Runs a loop's test from its header with the header's φs as a back edge
/// brings them (`phi`): every block on the way holds only ops
/// [`skippable`] allows and branches on a `bool` known there. Returns the
/// block outside the loop it reaches, the test block it leaves from and
/// the test blocks it ran through.
fn run_test(func: &MirFunc, body: &HashSet<BlockId>, h: BlockId, phi: &dyn Fn(ValueId) -> Option<ValueId>) -> Option<(BlockId, BlockId, Vec<BlockId>)> {
    let consts: HashMap<ValueId, bool> = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MirInst::Const { dest, c: MirConst::Bool(k) } => Some((*dest, *k)),
            _ => None,
        })
        .collect();
    let mut known: HashMap<ValueId, bool> = HashMap::default();
    let get = |known: &HashMap<ValueId, bool>, v: ValueId| known.get(&v).or_else(|| consts.get(&v)).copied();
    let (mut at, mut from) = (h, None);
    let mut seen = Vec::new();
    for _ in 0..8 {
        if !body.contains(&at) {
            return Some((at, from?, seen));
        }
        let b = func.block(at);
        if !b.insts.iter().all(|i| skippable(func, i)) {
            return None;
        }
        seen.push(at);
        for i in &b.insts {
            let k = match i {
                MirInst::Phi { dest, args, .. } => match from {
                    None => phi(*dest).and_then(|x| get(&known, x)),
                    Some(p) => args.iter().find(|(q, _)| *q == p).and_then(|&(_, x)| get(&known, x)),
                },
                MirInst::Unary { op: MirUnaryOp::Not, src, .. } => get(&known, *src).map(|k| !k),
                MirInst::Bin { op, lhs, rhs, ty: MirTy::Bool, .. } => {
                    let (a, b) = (get(&known, *lhs), get(&known, *rhs));
                    match op {
                        MirBinOp::BitAnd => match (a, b) {
                            (Some(false), _) | (_, Some(false)) => Some(false),
                            (Some(true), Some(true)) => Some(true),
                            _ => None,
                        },
                        MirBinOp::BitOr => match (a, b) {
                            (Some(true), _) | (_, Some(true)) => Some(true),
                            (Some(false), Some(false)) => Some(false),
                            _ => None,
                        },
                        MirBinOp::Xor => a.zip(b).map(|(a, b)| a != b),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(k) = k {
                known.insert(i.dest(), k);
            }
        }
        let next = match b.term {
            Some(Terminator::Jump { dest }) => dest,
            Some(Terminator::Br { cond, taken, not_taken }) => {
                if get(&known, cond)? {
                    taken
                } else {
                    not_taken
                }
            }
            _ => return None,
        };
        // Round the loop again: the test does not decide the edge.
        if next == h {
            return None;
        }
        (from, at) = (Some(at), next);
    }
    None
}

#[cfg(test)]
#[path = "exit_thread.tests.rs"]
mod tests;
