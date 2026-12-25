//! If-conversion of small value-picking joins into `Select`.
//!
//! A branch whose arms only compute a few cheap numbers and meet again,
//! as `if x > n { x = n }` (a triangle) or `if c { 1 } else { 2 }` (a
//! diamond) lower:
//!
//! ```text
//! A:  brif c, T, F      T:  ...; jump J      F:  ...; jump J
//! J:  v = phi.i64 [T: a, F: b]
//! ```
//!
//! computes both arms in `A` and picks with `v = select.i64 c, a, b`, then
//! jumps to `J`: native code emits a conditional move instead of a branch
//! that a data-dependent test mispredicts.
//!
//! What moves into `A` must be safe to run on the path that did not run
//! it: each arm holds at most [`MAX_ARM`] constants, compares, casts and
//! arithmetic that cannot trap (bit ops, float math, `bool` logic), none
//! with an effect. Every φ of `J` must be a number word a select can carry
//! (`bool`, an `i64` that is a number by its definition, never one that
//! may hold an object: reference counting never counts a select's word,
//! or an `f64` that is the min or max of the two words the test compares,
//! as native code's own picks take one), and `J` must be entered only from
//! the two arms. A debugger's body keeps its branches.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::effects::Effects;
use super::func::MirFunc;
use super::inst::{BlockId, MirBinOp, MirCastKind, MirConst, MirInst, MirUnaryOp, Terminator, ValueId};
use super::ty::MirTy;

/// Most instructions an arm may hold.
const MAX_ARM: usize = 3;
/// Most φs a join may pick at once.
const MAX_PHIS: usize = 4;

/// Turn each small value-picking diamond or triangle into selects.
/// Returns how many φs became selects.
pub fn form_selects(func: &mut MirFunc) -> usize {
    if func.debug_keep {
        return 0;
    }
    let numbers = number_words(func);
    let mut formed = 0;
    let mut dead: Vec<BlockId> = Vec::new();
    let mut preds = func.preds();
    for ai in 0..func.blocks.len() {
        let Some(plan) = plan(func, &preds, &numbers, func.blocks[ai].id) else { continue };
        formed += plan.selects.len();
        let a = func.blocks[ai].id;
        let mut moved: Vec<MirInst> = Vec::new();
        for &arm in &plan.arms {
            moved.append(&mut func.block_mut(arm).insts);
            func.block_mut(arm).term = Some(Terminator::Unreachable);
            dead.push(arm);
        }
        let j = func.block_mut(plan.join);
        j.insts.retain(|i| !i.is_phi());
        let block = func.block_mut(a);
        block.insts.append(&mut moved);
        block.insts.extend(plan.selects);
        block.term = Some(Terminator::Jump { dest: plan.join });
        preds = func.preds();
    }
    if formed > 0 {
        let order: Vec<BlockId> = func.blocks.iter().map(|b| b.id).filter(|b| !dead.contains(b)).collect();
        super::from_hir::tidy(func, &order);
    }
    formed
}

struct Plan {
    /// The arm blocks whose instructions move into the branch's block.
    arms: Vec<BlockId>,
    join: BlockId,
    /// One per φ of the join, with the φ's dest.
    selects: Vec<MirInst>,
}

/// The rewrite of the branch ending block `a`, when it fits.
fn plan(func: &MirFunc, preds: &[Vec<BlockId>], numbers: &HashSet<ValueId>, a: BlockId) -> Option<Plan> {
    let Some(Terminator::Br { cond, taken, not_taken }) = func.block(a).term else { return None };
    if taken == not_taken || taken == a || not_taken == a || func.ty(cond) != MirTy::Bool {
        return None;
    }
    // An arm: entered only from `a`, cheap, and jumping on to one block.
    let arm = |b: BlockId| -> Option<BlockId> {
        let block = func.block(b);
        if b == func.entry || preds[b.index()].as_slice() != [a] || block.insts.len() > MAX_ARM {
            return None;
        }
        if !block.insts.iter().all(|i| hoistable(func, i)) {
            return None;
        }
        match block.term {
            Some(Terminator::Jump { dest }) if dest != b && dest != a => Some(dest),
            _ => None,
        }
    };
    // Each way into the join: the block it comes from, and whether it is
    // an arm whose instructions move.
    let (join, from_then, from_else, arms) = match (arm(taken), arm(not_taken)) {
        (Some(j1), Some(j2)) if j1 == j2 => (j1, taken, not_taken, vec![taken, not_taken]),
        (Some(j), _) if j == not_taken => (j, taken, a, vec![taken]),
        (_, Some(j)) if j == taken => (j, a, not_taken, vec![not_taken]),
        _ => return None,
    };
    let mut ways = preds[join.index()].clone();
    ways.sort();
    let mut want = vec![from_then, from_else];
    want.sort();
    if ways != want || join == func.entry {
        return None;
    }
    let phis: Vec<&MirInst> = func.block(join).insts.iter().take_while(|i| i.is_phi()).collect();
    if phis.is_empty() || phis.len() > MAX_PHIS {
        return None;
    }
    // The two words the test compares, when a compare in `a` makes it.
    let compared = func.block(a).insts.iter().find_map(|i| match i {
        MirInst::Cmp { dest, lhs, rhs, .. } if *dest == cond => Some((*lhs, *rhs)),
        _ => None,
    });
    let mut selects = Vec::with_capacity(phis.len());
    for phi in phis {
        let MirInst::Phi { dest, ty, args } = phi else { return None };
        if args.len() != 2 {
            return None;
        }
        let from = |p: BlockId| args.iter().find(|(b, _)| *b == p).map(|&(_, v)| v);
        let (then, els) = (from(from_then)?, from(from_else)?);
        let ok = |v: ValueId| {
            func.ty(v) == *ty
                && match ty {
                    MirTy::F64 | MirTy::Bool => true,
                    MirTy::I64 => !func.opaque_words && numbers.contains(&v),
                    _ => false,
                }
        };
        if func.ty(*dest) != *ty || !ok(then) || !ok(els) {
            return None;
        }
        // A select waits for its test where a predicted branch does not: a
        // `float` pick is one only as a min or a max of the two compared
        // words, as native code's own picks (`coil-native`'s `pick`).
        if *ty == MirTy::F64 && then != els && compared.is_none_or(|(l, r)| (then, els) != (l, r) && (then, els) != (r, l)) {
            return None;
        }
        selects.push(MirInst::Select { dest: *dest, ty: *ty, cond, then, els });
    }
    Some(Plan { arms, join, selects })
}

/// A number word's type: never an object.
fn plain(t: MirTy) -> bool {
    matches!(t, MirTy::I64 | MirTy::F64 | MirTy::Bool)
}

/// An instruction that may run on a path that did not ask for it: no
/// trap, no effect, on number words only.
fn hoistable(func: &MirFunc, inst: &MirInst) -> bool {
    let cheap = match inst {
        MirInst::Const { .. } | MirInst::Cmp { .. } | MirInst::Bin { .. } | MirInst::Unary { .. } | MirInst::Select { .. } => true,
        MirInst::Cast { kind, .. } => matches!(kind, MirCastKind::IntToFloat | MirCastKind::FloatToInt | MirCastKind::Word | MirCastKind::RoundF32),
        _ => false,
    };
    let props = inst.props();
    cheap
        && !props.barrier
        && props.effects == Effects::No
        && !props.gc_edge
        && !props.allocates
        && !inst.may_trap(func)
        && plain(func.ty(inst.dest()))
        && inst.operands().iter().all(|&v| plain(func.ty(v)))
}

/// The `i64` words that are numbers by their definition, never an object
/// a type does not say: a constant, arithmetic, a length, a float's
/// integer part, a word of a ground number type, a ground body's `int`
/// parameter, and bit ops, φs and selects of only such words (found
/// optimistically, as `rc_insert` finds them).
fn number_words(func: &MirFunc) -> HashSet<ValueId> {
    let insts = || func.blocks.iter().flat_map(|b| &b.insts);
    let int = |v: ValueId| func.ty(v) == MirTy::I64;
    let mut out: HashSet<ValueId> = insts()
        .filter(|i| {
            matches!(
                i,
                MirInst::Const { c: MirConst::I64(_), .. }
                    | MirInst::ArrayLen { .. }
                    | MirInst::ByteScan { .. }
                    | MirInst::Phi { .. }
                    | MirInst::Select { .. }
                    | MirInst::Cast { kind: MirCastKind::FloatToInt, .. }
                    | MirInst::Unary { op: MirUnaryOp::Neg, .. }
                    | MirInst::Bin { .. }
            )
        })
        .map(MirInst::dest)
        .filter(|&v| int(v))
        .collect();
    out.extend(func.scalar_words.iter().copied().filter(|&v| int(v)));
    if !func.opaque_words {
        out.extend(func.params.iter().copied().filter(|&p| int(p)));
    }
    let defs: HashMap<ValueId, &MirInst> = insts().map(|i| (i.dest(), i)).collect();
    // A bit op may untag a pointer word: a number only of numbers.
    let bit = |i: &MirInst| matches!(i, MirInst::Bin { op: MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor, .. });
    loop {
        let before = out.len();
        for (&v, &i) in &defs {
            if !out.contains(&v) || func.scalar_words.contains(&v) {
                continue;
            }
            let all = |vs: &[ValueId]| vs.iter().all(|a| out.contains(a));
            let keep = match i {
                MirInst::Phi { args, .. } => all(&args.iter().map(|&(_, a)| a).collect::<Vec<_>>()),
                MirInst::Select { then, els, .. } => all(&[*then, *els]),
                i if bit(i) => all(&i.operands()),
                _ => true,
            };
            if !keep {
                out.remove(&v);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

#[cfg(test)]
#[path = "select_form.tests.rs"]
mod tests;
