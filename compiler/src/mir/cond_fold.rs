//! Compares and branches a dominating branch already decides.
//!
//! Past `brif c, A, B`, `c` holds in every block `A` dominates when `A` is
//! reached only from that branch, and fails in those of `B`. When `c` is a
//! signed `int` compare, what it holds also decides other compares of the
//! same values: past `x >= 1`, `x < 1` is `false` and `x != 0` is `true`.
//! A checked `requires i >= 1` lowers to such a branch (its arm panics), so
//! the body's own `if i < 1 { … }` folds and its arm goes; so does an
//! inlined callee's test of a value its caller tested, and a second branch
//! on the same condition.
//!
//! Facts on one value against constants meet: past `x >= 0` and `x < 10`,
//! `x <= 20` is `true`. Facts on two values decide compares of the same two
//! (in either order). Unsigned compares are [`super::range_fold`]'s;
//! floats are left alone (a NaN fails every ordered compare).
//!
//! Only edges into a block with that one predecessor make facts, so a fact
//! holds on every path into the blocks it covers.

use rustc_hash::FxHashMap as HashMap;

use super::licm::Dominators;
use super::range_fold::prune_unreachable;
use crate::bodies::Label;

use super::{BlockId, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, Terminator, ValueId};

/// An `int` φ: its block and its inputs (predecessor, value).
type Phi = (BlockId, Vec<(BlockId, ValueId)>);

/// What an edge proves.
#[derive(Clone, Copy, Debug)]
enum Fact {
    /// The branch's condition has this value.
    Cond(ValueId, bool),
    /// `lhs op rhs` holds (signed `int` compare).
    Cmp(ValueId, MirCmpOp, ValueId),
}

/// Fold what dominating branches decide in `f`; the count of compares and
/// branches folded.
pub fn cond_fold(f: &mut MirFunc) -> usize {
    cond_fold_with(f, &HashMap::default())
}

/// [`cond_fold`], where a direct call to a function in `returns` gives a
/// value in its `[lo, hi]`: what every return of that callee holds
/// ([`return_range`]), such as a checked `ensures result >= 0`.
pub fn cond_fold_with(f: &mut MirFunc, returns: &HashMap<Label, (i64, i64)>) -> usize {
    let mut seeds: HashMap<ValueId, Range> = HashMap::default();
    if !returns.is_empty() {
        for b in &f.blocks {
            for inst in &b.insts {
                if let MirInst::Call { dest, dest_hi: None, target, .. } = inst
                    && let Some(&(lo, hi)) = returns.get(target)
                {
                    seeds.insert(*dest, Range { lo, hi });
                }
            }
        }
    }
    fold(f, &seeds)
}

/// The `[lo, hi]` every `return` of `f` gives, when its result is one
/// `int` that facts or constants bound on every path to a return.
pub fn return_range(f: &MirFunc) -> Option<(i64, i64)> {
    if f.ret_ty != Some(MirTy::I64) {
        return None;
    }
    let returns: Vec<(BlockId, ValueId)> = f
        .blocks
        .iter()
        .filter_map(|b| match &b.term {
            Some(Terminator::Return { lo: Some(v), hi: None, .. }) => Some((b.id, *v)),
            _ => None,
        })
        .collect();
    if returns.is_empty() {
        return None;
    }
    let a = Analysis::new(f, &HashMap::default());
    let ranges = a.ranges();
    let mut hull: Option<Range> = None;
    for (at, v) in returns {
        let r = ranges.of(v, at, PHI_DEPTH);
        if r == Range::FULL {
            return None;
        }
        hull = Some(hull.map_or(r, |h| h.join(r)));
    }
    hull.filter(|r| !r.is_empty()).map(|r| (r.lo, r.hi))
}

/// What one body's compares, constants, branch edges and φs say.
struct Analysis {
    consts: HashMap<ValueId, i64>,
    cmps: HashMap<ValueId, (MirCmpOp, ValueId, ValueId)>,
    facts: Vec<(BlockId, Fact)>,
    edges: HashMap<(BlockId, BlockId), Vec<Fact>>,
    phis: HashMap<ValueId, Phi>,
    seeds: HashMap<ValueId, Range>,
    dom: Dominators,
}

impl Analysis {
    fn new(f: &MirFunc, seeds: &HashMap<ValueId, Range>) -> Analysis {
        let mut consts: HashMap<ValueId, i64> = HashMap::default();
        let mut cmps: HashMap<ValueId, (MirCmpOp, ValueId, ValueId)> = HashMap::default();
        for b in &f.blocks {
            for inst in &b.insts {
                match inst {
                    MirInst::Const { dest, c: MirConst::I64(k) } => {
                        consts.insert(*dest, *k);
                    }
                    MirInst::Cmp { dest, op, ty: MirTy::I64, lhs, rhs } if !op.is_unsigned() => {
                        cmps.insert(*dest, (*op, *lhs, *rhs));
                    }
                    _ => {}
                }
            }
        }
        let preds = f.preds();
        let mut facts: Vec<(BlockId, Fact)> = Vec::new();
        // What each branch edge proves, also into a join: a φ input arriving
        // on that edge.
        let mut edges: HashMap<(BlockId, BlockId), Vec<Fact>> = HashMap::default();
        for b in &f.blocks {
            let Some(Terminator::Br { cond, taken, not_taken }) = &b.term else { continue };
            if taken == not_taken {
                continue;
            }
            for (to, holds) in [(*taken, true), (*not_taken, false)] {
                let mut proved = vec![Fact::Cond(*cond, holds)];
                if let Some(&(op, lhs, rhs)) = cmps.get(cond) {
                    let op = if holds { op } else { op.negate() };
                    proved.push(Fact::Cmp(lhs, op, rhs));
                }
                if to != f.entry && preds.get(to.index()).map(Vec::as_slice) == Some(&[b.id]) {
                    facts.extend(proved.iter().map(|fact| (to, *fact)));
                }
                edges.insert((b.id, to), proved);
            }
        }
        let mut phis: HashMap<ValueId, Phi> = HashMap::default();
        for b in &f.blocks {
            for inst in &b.insts {
                if let MirInst::Phi { dest, ty: MirTy::I64, args } = inst {
                    phis.insert(*dest, (b.id, args.clone()));
                }
            }
        }
        let dom = Dominators::new(f, &preds);
        Analysis { consts, cmps, facts, edges, phis, seeds: seeds.clone(), dom }
    }

    fn ranges(&self) -> Ranges<'_> {
        Ranges {
            consts: &self.consts,
            phis: &self.phis,
            edges: &self.edges,
            facts: &self.facts,
            seeds: &self.seeds,
            dom: &self.dom,
        }
    }
}

fn fold(f: &mut MirFunc, seeds: &HashMap<ValueId, Range>) -> usize {
    let a = Analysis::new(f, seeds);
    if a.facts.is_empty() && a.phis.is_empty() && a.seeds.is_empty() {
        return 0;
    }
    let (cmps, facts, dom) = (&a.cmps, &a.facts, &a.dom);
    let known = |at: BlockId| facts.iter().filter(move |(from, _)| dom.dominates(*from, at)).map(|(_, fact)| *fact);
    let ranges = a.ranges();

    // Compares: replaced by their value where it is decided.
    let mut values: HashMap<ValueId, bool> = HashMap::default();
    for b in &f.blocks {
        for inst in &b.insts {
            let MirInst::Cmp { dest, .. } = inst else { continue };
            let Some(&(op, lhs, rhs)) = cmps.get(dest) else { continue };
            if let Some(v) = decide(known(b.id), &ranges, b.id, op, lhs, rhs) {
                values.insert(*dest, v);
            }
        }
    }
    // Branches: on a folded compare, or on a condition a dominating edge
    // fixes (the same test made twice).
    let mut jumps: Vec<(usize, bool)> = Vec::new();
    for (i, b) in f.blocks.iter().enumerate() {
        let Some(Terminator::Br { cond, taken, not_taken }) = &b.term else { continue };
        if taken == not_taken {
            continue;
        }
        let v = values.get(cond).copied().or_else(|| {
            known(b.id).find_map(|fact| match fact {
                Fact::Cond(c, holds) if c == *cond => Some(holds),
                _ => None,
            })
        });
        if let Some(v) = v {
            jumps.push((i, v));
        }
    }
    let count = values.len() + jumps.len();
    if count == 0 {
        return 0;
    }
    for b in &mut f.blocks {
        for inst in &mut b.insts {
            if let MirInst::Cmp { dest, .. } = inst
                && let Some(&v) = values.get(dest)
            {
                *inst = MirInst::Const { dest: *dest, c: MirConst::Bool(v) };
            }
        }
    }
    for (i, v) in jumps {
        if let Some(Terminator::Br { taken, not_taken, .. }) = f.blocks[i].term {
            f.blocks[i].term = Some(Terminator::Jump { dest: if v { taken } else { not_taken } });
        }
    }
    prune_unreachable(f);
    count
}

/// The value of `lhs op rhs` under `facts`, if they decide it.
fn decide(
    facts: impl Iterator<Item = Fact>,
    ranges: &Ranges,
    at: BlockId,
    op: MirCmpOp,
    lhs: ValueId,
    rhs: ValueId,
) -> Option<bool> {
    let consts = ranges.consts;
    // `x op k` with the constant on the right, if either side is one.
    let against = |op: MirCmpOp, l: ValueId, r: ValueId| match (consts.get(&l), consts.get(&r)) {
        (None, Some(&k)) => Some((l, op, k)),
        (Some(&k), None) => Some((r, op.swap(), k)),
        _ => None,
    };
    let check_k = against(op, lhs, rhs);
    let mut range = match check_k {
        Some((x, _, _)) => ranges.of(x, at, PHI_DEPTH),
        None => Range::FULL,
    };
    let mut not_eq: Vec<i64> = Vec::new();
    for fact in facts {
        let Fact::Cmp(a, fop, b) = fact else { continue };
        // The same two values.
        if (a, b) == (lhs, rhs) {
            if let Some(v) = implies(fop, op) {
                return Some(v);
            }
        } else if (a, b) == (rhs, lhs)
            && let Some(v) = implies(fop, op.swap())
        {
            return Some(v);
        }
        // One value against constants.
        if let Some((x, _, _)) = check_k
            && let Some((y, fop, k)) = against(fop, a, b)
            && x == y
        {
            if fop == MirCmpOp::Ne {
                not_eq.push(k);
            } else if let Some(r) = Range::of(fop, k) {
                range = range.meet(r);
            }
        }
    }
    let (_, cop, k) = check_k?;
    if range.is_empty() {
        return None;
    }
    match cop {
        MirCmpOp::Eq => decide_eq(&range, &not_eq, k),
        MirCmpOp::Ne => decide_eq(&range, &not_eq, k).map(|v| !v),
        _ => {
            let holds = Range::of(cop, k)?;
            if range.within(holds) {
                Some(true)
            } else if range.meet(holds).is_empty() {
                Some(false)
            } else {
                None
            }
        }
    }
}

fn decide_eq(range: &Range, not_eq: &[i64], k: i64) -> Option<bool> {
    if !range.contains(k) || not_eq.contains(&k) {
        Some(false)
    } else if range.lo == k && range.hi == k {
        Some(true)
    } else {
        None
    }
}

/// Whether `a fact b` decides `a check b`: `Some(true)` when it implies
/// it, `Some(false)` when it implies its negation.
fn implies(fact: MirCmpOp, check: MirCmpOp) -> Option<bool> {
    use MirCmpOp::*;
    let implied: &[MirCmpOp] = match fact {
        Lt => &[Lt, Le, Ne],
        Le => &[Le],
        Gt => &[Gt, Ge, Ne],
        Ge => &[Ge],
        Eq => &[Eq, Le, Ge],
        Ne => &[Ne],
        _ => return None,
    };
    if implied.contains(&check) {
        Some(true)
    } else if implied.contains(&check.negate()) {
        Some(false)
    } else {
        None
    }
}

/// How many φs deep [`Ranges::of`] looks through.
const PHI_DEPTH: u32 = 3;

/// The ranges values hold where facts and constants bound them.
struct Ranges<'a> {
    consts: &'a HashMap<ValueId, i64>,
    /// Each `int` φ: its block and inputs.
    phis: &'a HashMap<ValueId, Phi>,
    edges: &'a HashMap<(BlockId, BlockId), Vec<Fact>>,
    facts: &'a [(BlockId, Fact)],
    /// What calls are known to return.
    seeds: &'a HashMap<ValueId, Range>,
    dom: &'a Dominators,
}

impl Ranges<'_> {
    /// The values `x` may hold in `at`: a constant's own, a φ's inputs'
    /// (each where it arrives, `depth` φs deep), met with the facts on
    /// `x` against constants that hold there.
    fn of(&self, x: ValueId, at: BlockId, depth: u32) -> Range {
        if let Some(&k) = self.consts.get(&x) {
            return Range { lo: k, hi: k };
        }
        let mut range = match self.phis.get(&x) {
            Some((block, args)) if depth > 0 && !args.is_empty() => {
                let mut hull: Option<Range> = None;
                for &(from, v) in args {
                    let mut r = self.of(v, from, depth - 1);
                    for fact in self.edges.get(&(from, *block)).into_iter().flatten() {
                        r = r.meet(self.bound(*fact, v));
                    }
                    hull = Some(hull.map_or(r, |h| h.join(r)));
                    if hull == Some(Range::FULL) {
                        break;
                    }
                }
                hull.unwrap_or(Range::FULL)
            }
            _ => Range::FULL,
        };
        if let Some(r) = self.seeds.get(&x) {
            range = range.meet(*r);
        }
        for (from, fact) in self.facts {
            if self.dom.dominates(*from, at) {
                range = range.meet(self.bound(*fact, x));
            }
        }
        range
    }

    /// What `fact` bounds `x` to: `x op k` (either side), else anything.
    fn bound(&self, fact: Fact, x: ValueId) -> Range {
        let Fact::Cmp(a, op, b) = fact else { return Range::FULL };
        let r = match (self.consts.get(&a), self.consts.get(&b)) {
            (None, Some(&k)) if a == x => Range::of(op, k),
            (Some(&k), None) if b == x => Range::of(op.swap(), k),
            _ => None,
        };
        r.unwrap_or(Range::FULL)
    }
}

/// The closed interval `[lo, hi]` of `int`s a value may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    lo: i64,
    hi: i64,
}

impl Range {
    const FULL: Range = Range { lo: i64::MIN, hi: i64::MAX };

    /// The values `x` with `x op k`; `None` for `!=` (two intervals) and
    /// for an empty set at the edge of the type.
    fn of(op: MirCmpOp, k: i64) -> Option<Range> {
        use MirCmpOp::*;
        Some(match op {
            Lt => Range { lo: i64::MIN, hi: k.checked_sub(1)? },
            Le => Range { lo: i64::MIN, hi: k },
            Gt => Range { lo: k.checked_add(1)?, hi: i64::MAX },
            Ge => Range { lo: k, hi: i64::MAX },
            Eq => Range { lo: k, hi: k },
            _ => return None,
        })
    }

    fn meet(self, o: Range) -> Range {
        Range { lo: self.lo.max(o.lo), hi: self.hi.min(o.hi) }
    }

    /// The smallest interval holding both (an empty one adds nothing).
    fn join(self, o: Range) -> Range {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        Range { lo: self.lo.min(o.lo), hi: self.hi.max(o.hi) }
    }

    fn is_empty(&self) -> bool {
        self.lo > self.hi
    }

    fn contains(&self, k: i64) -> bool {
        self.lo <= k && k <= self.hi
    }

    fn within(&self, o: Range) -> bool {
        o.lo <= self.lo && self.hi <= o.hi
    }
}

#[cfg(test)]
#[path = "cond_fold.tests.rs"]
mod tests;
