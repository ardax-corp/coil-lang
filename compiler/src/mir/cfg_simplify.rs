//! CFG cleanup at the end of the MIR passes.
//!
//! The passes leave shapes that cost a jump each: a block whose one way
//! out is a `jump` to a block nothing else enters (an arm SCCP folded, a
//! preheader a loop rewrite left), a `brif` whose two edges go to one
//! block, and empty blocks that only forward. This pass
//!
//! - merges `B` into `A` when `A` ends `jump B` and `A` is `B`'s only
//!   predecessor: `B`'s φs (one incoming each) become their value, its
//!   code and terminator (and the terminator's source location) move to
//!   the end of `A`;
//! - turns `brif c, X, X` into `jump X` when each φ of `X` takes one value
//!   from both edges;
//! - threads jumps through empty blocks as [`super::from_hir::tidy`] does,
//!   which keeps an empty block that splits a branch's edge into a φ block.
//!
//! Native code finds loops by edges back in block order
//! (`coil-native`'s `back_edges`): a merge keeps `A` where it is, takes
//! only a forward `jump`, and is skipped when one of `B`'s edges would
//! turn from forward to back (or back to forward) by leaving from `A`.
//! The blocks left keep their order.

use rustc_hash::FxHashMap as HashMap;

use super::func::{MirFunc, resolve};
use super::inst::{BlockId, MirInst, Terminator, ValueId};

/// Simplify `func`'s CFG. Returns how many merges, folds and dropped
/// blocks it made.
pub fn cfg_simplify(func: &mut MirFunc) -> usize {
    // A debugger steps through the source's own blocks; a coverage build
    // keeps each line's code where it was.
    if func.debug_keep || func.keep_lines || func.blocks.len() < 2 {
        return 0;
    }
    let folded = fold_same_arms(func);
    if folded > 0 {
        super::cse::dce(func);
    }
    let mut hits = folded;
    // A dead block's edge into a block hides that block's one live
    // predecessor until `tidy` drops it: a second round merges those.
    for _ in 0..2 {
        let merged = merge_jumps(func);
        if merged == 0 && !threadable(func) {
            break;
        }
        let before = func.blocks.len();
        let order: Vec<BlockId> = func.blocks.iter().map(|b| b.id).collect();
        super::from_hir::tidy(func, &order);
        let dropped = before - func.blocks.len();
        // The merged blocks are among the dropped ones.
        let round = merged.max(dropped);
        hits += round;
        if round == 0 {
            break;
        }
    }
    hits
}

/// `brif c, X, X` → `jump X`, where each φ of `X` takes one value from
/// both edges (its duplicate incoming goes).
fn fold_same_arms(func: &mut MirFunc) -> usize {
    let mut folded = 0;
    for i in 0..func.blocks.len() {
        let a = func.blocks[i].id;
        let Some(Terminator::Br { taken, not_taken, .. }) = func.blocks[i].term else {
            continue;
        };
        if taken != not_taken {
            continue;
        }
        let agree = func.block(taken).insts.iter().all(|inst| match inst {
            MirInst::Phi { args, .. } => {
                let mut from = args.iter().filter(|(f, _)| *f == a).map(|&(_, v)| v);
                let first = from.next();
                from.all(|v| Some(v) == first)
            }
            _ => true,
        });
        if !agree {
            continue;
        }
        for inst in &mut func.block_mut(taken).insts {
            if let MirInst::Phi { args, .. } = inst
                && let Some(second) = args.iter().enumerate().filter(|(_, (f, _))| *f == a).nth(1).map(|(k, _)| k)
            {
                args.remove(second);
            }
        }
        func.blocks[i].term = Some(Terminator::Jump { dest: taken });
        folded += 1;
    }
    folded
}

/// Whether [`super::from_hir::tidy`] may thread something: an empty block
/// (not the entry) that jumps on, or a `brif` whose arms are both empty.
fn threadable(func: &MirFunc) -> bool {
    let empty = |b: BlockId| b != func.entry && func.block(b).insts.is_empty();
    func.blocks.iter().any(|b| match b.term {
        Some(Terminator::Jump { dest }) => dest != b.id && empty(b.id),
        Some(Terminator::Br { taken, not_taken, .. }) => taken != not_taken && empty(taken) && empty(not_taken),
        _ => false,
    })
}

/// Merge each `jump B` into its block `A` where `A` is `B`'s only
/// predecessor (see the module docs). `B` is left empty and unreachable
/// for `tidy` to drop. Returns how many blocks merged.
fn merge_jumps(func: &mut MirFunc) -> usize {
    let mut preds = func.preds();
    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    let mut merged = 0;
    for i in 0..func.blocks.len() {
        let a = func.blocks[i].id;
        if a != func.entry && preds[i].is_empty() {
            continue;
        }
        while let Some(Terminator::Jump { dest: b }) = func.blocks[i].term {
            let bi = b.index();
            // A forward jump only: `B` then heads no loop (its one way in
            // comes from ahead of it), and `A` keeps its place.
            if bi <= i || b == func.entry || preds[bi].as_slice() != [a] {
                break;
            }
            let succs: Vec<BlockId> = func.block(b).term.as_ref().map_or(Vec::new(), |t| t.succs());
            // An edge from `B` to a block between `A` and `B` is back from
            // `B` and forward from `A`.
            if succs.iter().any(|s| s.index() > i && s.index() < bi) {
                break;
            }
            let mut phis = Vec::new();
            let mut ok = true;
            for inst in &func.block(b).insts {
                let MirInst::Phi { dest, ty, args } = inst else { break };
                match args.as_slice() {
                    [(from, v)] if *from == a && func.ty(resolve(&subst, *v)) == *ty => phis.push((*dest, *v)),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
            subst.extend(phis);
            let block = func.block_mut(b);
            let insts = std::mem::take(&mut block.insts);
            let term = block.term.replace(Terminator::Unreachable);
            let into = &mut func.blocks[i];
            into.insts.extend(insts.into_iter().filter(|inst| !inst.is_phi()));
            into.term = term;
            match func.term_locs.remove(&b) {
                Some(loc) => func.term_locs.insert(a, loc),
                None => func.term_locs.remove(&a),
            };
            preds[bi].clear();
            for s in succs {
                for p in &mut preds[s.index()] {
                    if *p == b {
                        *p = a;
                    }
                }
                for inst in &mut func.block_mut(s).insts {
                    if let MirInst::Phi { args, .. } = inst {
                        for (from, _) in args.iter_mut() {
                            if *from == b {
                                *from = a;
                            }
                        }
                        args.sort_by_key(|(from, _)| *from);
                    }
                }
            }
            merged += 1;
        }
    }
    func.replace_uses(&subst);
    merged
}

#[cfg(test)]
#[path = "cfg_simplify.tests.rs"]
mod tests;
