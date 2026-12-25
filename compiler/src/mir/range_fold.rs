//! Unsigned range checks a dominating signed compare already decides.
//!
//! `x <u n` holds when `0 <= x` and `x < n` (signed), so in a block a
//! branch edge `x < n` dominates, with `x` known non-negative, a range
//! check `x >=u n` is `false` and `x <u n` is `true`; `x <= n` decides
//! `x >u n` / `x <=u n` the same way. The counted loop
//! `for i in 0..b.len() { b.get(i) }` is the common case: the loop test
//! `i < len` dominates `get`'s check `i >=u size` once CSE has made the
//! two reads of the readonly field one value. A branch on a folded check
//! becomes a jump, and the blocks only it reached (the panic) go: a block
//! nothing branches to would be a root of its own, and its edge into the
//! loop would leave the loop header undominated by the entry.
//!
//! `x` is non-negative when it is a constant `>= 0`, an array length, the
//! sum of two non-negative values (an `int` add traps on overflow, so its
//! result is the true sum), a φ all of whose inputs are such values or
//! the φ itself plus a positive constant (a counter stepping up from a
//! non-negative start), or a value a dominating edge bounds below
//! (`x >= 0`, as the check of an inlined `ensures result >= 0` leaves).
//! A bound on `x + k` (`k >= 0`) bounds `x`: `j + 2 < len` decides the
//! checks of both `j` and `j + 2`.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::licm::Dominators;
use super::{BlockId, MirBinOp, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, Terminator, ValueId};

/// Fold the unsigned compares of `f` a dominating edge decides; the count.
pub fn range_fold(f: &mut MirFunc) -> usize {
    let mut defs: HashMap<ValueId, (BlockId, MirInst)> = HashMap::default();
    let mut checks: Vec<(BlockId, ValueId, MirCmpOp, ValueId, ValueId)> = Vec::new();
    for b in &f.blocks {
        for inst in &b.insts {
            if let MirInst::Cmp { dest, op, ty: MirTy::I64, lhs, rhs } = inst
                && op.is_unsigned()
            {
                checks.push((b.id, *dest, *op, *lhs, *rhs));
            }
            defs.insert(inst.dest(), (b.id, inst.clone()));
        }
    }
    if checks.is_empty() {
        return 0;
    }
    let preds = f.preds();
    // `a < b` (strict) or `a <= b` holds in the blocks `from` dominates.
    let mut facts: Vec<(BlockId, ValueId, ValueId, bool)> = Vec::new();
    for b in &f.blocks {
        let Some(Terminator::Br { cond, taken, not_taken }) = &b.term else { continue };
        let Some((_, MirInst::Cmp { op, ty: MirTy::I64, lhs, rhs, .. })) = defs.get(cond) else { continue };
        if taken == not_taken {
            continue;
        }
        for (to, holds) in [(*taken, true), (*not_taken, false)] {
            if to == f.entry || preds.get(to.index()).map(Vec::as_slice) != Some(&[b.id]) {
                continue;
            }
            let op = if holds { *op } else { op.negate() };
            let fact = match op {
                MirCmpOp::Lt => (*lhs, *rhs, true),
                MirCmpOp::Le => (*lhs, *rhs, false),
                MirCmpOp::Gt => (*rhs, *lhs, true),
                MirCmpOp::Ge => (*rhs, *lhs, false),
                _ => continue,
            };
            facts.push((to, fact.0, fact.1, fact.2));
        }
    }
    if facts.is_empty() {
        return 0;
    }
    let dom = Dominators::new(f, &preds);
    let mut nonneg = NonNeg { defs: &defs, facts: &facts, dom: &dom, memo: HashMap::default() };
    let mut folded: HashMap<ValueId, bool> = HashMap::default();
    for (at, dest, op, x, n) in checks {
        // `x <u n` when `x < n`; `x <=u n` when `x <= n`. A bound on
        // `x + k` (`k >= 0`) bounds `x` too: an `int` add is exact.
        let below = |strict_needed: bool| {
            facts.iter().any(|&(from, a, b, strict)| {
                b == n && (strict || !strict_needed) && (a == x || plus_const(&defs, a) == Some(x)) && dom.dominates(from, at)
            })
        };
        let value = match op {
            MirCmpOp::ULt if below(true) => true,
            MirCmpOp::UGe if below(true) => false,
            MirCmpOp::ULe if below(false) => true,
            MirCmpOp::UGt if below(false) => false,
            _ => continue,
        };
        if nonneg.of(x, at) {
            folded.insert(dest, value);
        }
    }
    for b in &mut f.blocks {
        for inst in &mut b.insts {
            if let MirInst::Cmp { dest, .. } = inst
                && let Some(&c) = folded.get(dest)
            {
                *inst = MirInst::Const { dest: *dest, c: MirConst::Bool(c) };
            }
        }
    }
    if !folded.is_empty() {
        fold_branches(f, &folded);
    }
    folded.len()
}

/// Make each branch on a value of `folded` a jump; drop the blocks that
/// no longer run and the φ inputs from them.
fn fold_branches(f: &mut MirFunc, folded: &HashMap<ValueId, bool>) {
    let mut changed = false;
    for b in &mut f.blocks {
        if let Some(Terminator::Br { cond, taken, not_taken }) = b.term
            && let Some(&c) = folded.get(&cond)
        {
            b.term = Some(Terminator::Jump { dest: if c { taken } else { not_taken } });
            changed = true;
        }
    }
    if changed {
        prune_unreachable(f);
    }
}

/// Drop the blocks no path from the entry reaches any more (a branch made
/// a jump left them behind) and the φ inputs from them.
pub(super) fn prune_unreachable(f: &mut MirFunc) {
    let mut reach = vec![false; f.blocks.len()];
    let mut stack = vec![f.entry];
    while let Some(b) = stack.pop() {
        if std::mem::replace(&mut reach[b.index()], true) {
            continue;
        }
        if let Some(t) = &f.block(b).term {
            stack.extend(t.succs());
        }
    }
    let succs: Vec<Vec<BlockId>> = f.blocks.iter().map(|b| b.term.as_ref().map_or(Vec::new(), Terminator::succs)).collect();
    for b in &mut f.blocks {
        if !reach[b.id.index()] {
            b.insts.clear();
            b.term = Some(Terminator::Unreachable);
            continue;
        }
        let id = b.id;
        for inst in &mut b.insts {
            if let MirInst::Phi { args, .. } = inst {
                args.retain(|(from, _)| reach[from.index()] && succs[from.index()].contains(&id));
            }
        }
    }
    let order: Vec<BlockId> = f.blocks.iter().map(|b| b.id).filter(|b| reach[b.index()]).collect();
    super::from_hir::tidy(f, &order);
    super::cse::dce(f);
}

/// The constant `v` is, if any.
fn const_of(defs: &HashMap<ValueId, (BlockId, MirInst)>, v: ValueId) -> Option<i64> {
    match defs.get(&v) {
        Some((_, MirInst::Const { c: MirConst::I64(k), .. })) => Some(*k),
        _ => None,
    }
}

/// `x` when `a` is `x + k` with a constant `k >= 0`.
fn plus_const(defs: &HashMap<ValueId, (BlockId, MirInst)>, a: ValueId) -> Option<ValueId> {
    let Some((_, MirInst::Bin { op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs, .. })) = defs.get(&a) else { return None };
    match (const_of(defs, *lhs), const_of(defs, *rhs)) {
        (_, Some(k)) if k >= 0 => Some(*lhs),
        (Some(k), _) if k >= 0 => Some(*rhs),
        _ => None,
    }
}

/// Which values are known `>= 0` where they are used.
struct NonNeg<'a> {
    defs: &'a HashMap<ValueId, (BlockId, MirInst)>,
    /// The edge facts `a < b` / `a <= b` ([`range_fold`]): with a constant
    /// `a`, a lower bound on `b` in the blocks the edge dominates.
    facts: &'a [(BlockId, ValueId, ValueId, bool)],
    dom: &'a Dominators,
    memo: HashMap<(ValueId, BlockId), bool>,
}

impl NonNeg<'_> {
    /// `v >= 0` wherever block `at` uses it.
    fn of(&mut self, v: ValueId, at: BlockId) -> bool {
        let mut seen = HashSet::default();
        self.walk(v, at, &mut seen)
    }

    /// `seen`: the φs being proved; a φ reached again through its own
    /// step is assumed non-negative (the induction hypothesis). A φ input is
    /// used at the end of its predecessor, an add's operand at the add.
    fn walk(&mut self, v: ValueId, at: BlockId, seen: &mut HashSet<ValueId>) -> bool {
        if let Some(&known) = self.memo.get(&(v, at)) {
            return known;
        }
        // A dominating edge `k < v` (`k >= -1`) or `k <= v` (`k >= 0`):
        // the check a checked `ensures result >= 0` leaves behind, say.
        let bounded = self.facts.iter().any(|&(from, a, b, strict)| {
            b == v
                && const_of(self.defs, a).is_some_and(|k| if strict { k >= -1 } else { k >= 0 })
                && self.dom.dominates(from, at)
        });
        if bounded {
            return true;
        }
        // A parameter: only an edge bounds it.
        let Some((def_at, inst)) = self.defs.get(&v) else { return false };
        let def_at = *def_at;
        let out = match inst {
            MirInst::Const { c: MirConst::I64(k), .. } => *k >= 0,
            MirInst::ArrayLen { .. } => true,
            MirInst::Bin { op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs, .. } => {
                let (lhs, rhs) = (*lhs, *rhs);
                self.walk(lhs, def_at, seen) && self.walk(rhs, def_at, seen)
            }
            MirInst::Phi { args, .. } => {
                if !seen.insert(v) {
                    return true;
                }
                let args: Vec<(BlockId, ValueId)> = args.clone();
                let ok = args.into_iter().all(|(pred, a)| self.walk(a, pred, seen));
                seen.remove(&v);
                ok
            }
            _ => false,
        };
        // A φ's answer under an assumption is only final at its root.
        if seen.is_empty() {
            self.memo.insert((v, at), out);
        }
        out
    }
}

#[cfg(test)]
#[path = "range_fold.tests.rs"]
mod tests;
