//! Unsigned range checks a dominating signed compare already decides.
//!
//! `x <u n` holds when `0 <= x` and `x < n` (signed), so in a block a
//! branch edge `x < n` dominates, with `x` known non-negative, a range
//! check `x >=u n` is `false` and `x <u n` is `true`; `x <= n` decides
//! `x >u n` / `x <=u n` the same way. The counted loop
//! `for i in 0..b.len() { b.get(i) }` is the common case: the loop test
//! `i < len` dominates `get`'s check `i >=u size` once CSE has made the
//! two reads of the readonly field one value. InstCombine then folds the
//! branch on the constant.
//!
//! `x` is non-negative when it is a constant `>= 0`, an array length, the
//! sum of two non-negative values (an `int` add traps on overflow, so its
//! result is the true sum), or a φ all of whose inputs are such values or
//! the φ itself plus a positive constant (a counter stepping up from a
//! non-negative start).

use std::collections::{HashMap, HashSet};

use super::licm::Dominators;
use super::{BlockId, MirBinOp, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, Terminator, ValueId};

/// Fold the unsigned compares of `f` a dominating edge decides; the count.
pub fn range_fold(f: &mut MirFunc) -> usize {
    let mut defs: HashMap<ValueId, (BlockId, MirInst)> = HashMap::new();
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
    let mut nonneg = NonNeg { defs: &defs, memo: HashMap::new() };
    let mut folded: HashMap<ValueId, bool> = HashMap::new();
    for (at, dest, op, x, n) in checks {
        // `x <u n` when `x < n`; `x <=u n` when `x <= n`.
        let below = |strict_needed: bool| {
            facts.iter().any(|&(from, a, b, strict)| a == x && b == n && (strict || !strict_needed) && dom.dominates(from, at))
        };
        let value = match op {
            MirCmpOp::ULt if below(true) => true,
            MirCmpOp::UGe if below(true) => false,
            MirCmpOp::ULe if below(false) => true,
            MirCmpOp::UGt if below(false) => false,
            _ => continue,
        };
        if nonneg.of(x) {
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
    folded.len()
}

/// Which values are known `>= 0`.
struct NonNeg<'a> {
    defs: &'a HashMap<ValueId, (BlockId, MirInst)>,
    memo: HashMap<ValueId, bool>,
}

impl NonNeg<'_> {
    fn of(&mut self, v: ValueId) -> bool {
        let mut seen = HashSet::new();
        self.walk(v, &mut seen)
    }

    /// `seen`: the φs being proved; a φ reached again through its own
    /// step is assumed non-negative (the induction hypothesis).
    fn walk(&mut self, v: ValueId, seen: &mut HashSet<ValueId>) -> bool {
        if let Some(&known) = self.memo.get(&v) {
            return known;
        }
        let Some((_, inst)) = self.defs.get(&v) else { return false };
        let out = match inst {
            MirInst::Const { c: MirConst::I64(k), .. } => *k >= 0,
            MirInst::ArrayLen { .. } => true,
            MirInst::Bin { op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs, .. } => {
                let (lhs, rhs) = (*lhs, *rhs);
                self.walk(lhs, seen) && self.walk(rhs, seen)
            }
            MirInst::Phi { args, .. } => {
                if !seen.insert(v) {
                    return true;
                }
                let args: Vec<ValueId> = args.iter().map(|(_, a)| *a).collect();
                let ok = args.into_iter().all(|a| self.walk(a, seen));
                seen.remove(&v);
                ok
            }
            _ => false,
        };
        // A φ's answer under an assumption is only final at its root.
        if seen.is_empty() {
            self.memo.insert(v, out);
        }
        out
    }
}

#[cfg(test)]
#[path = "range_fold.tests.rs"]
mod tests;
