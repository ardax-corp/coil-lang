//! InstCombine on numeric MIR (COI-281 / COI-285).
//!
//! HIR folding (`hir::fold`) only sees literal operands in the source tree.
//! After SSA lower, identities apply to any `ValueId` (binop results included).
//!
//! **Flag policy:** no fast-math / contract / reassoc flag. Default is IEEE-safe
//! only. FMA is not formed (`a*b+c` stays two roundings; a fused op would
//! change mandelbrot checksums and needs a Dense FMA kind that does not exist).
//! Reciprocal is `x / 2^k` → `x * 2^{-k}` when the reciprocal is exact.
//! Known-finite folds apply only to values proven finite (finite const,
//! `int→float`, `fneg` of those, φ of those).

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::cse::dce;
use super::func::{MirFunc, resolve};
use super::inst::{
    BlockId, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirInst, MirUnaryOp, Terminator, ValueId,
};
use super::ty::MirTy;

const F64_PLUS_ZERO: u64 = 0.0_f64.to_bits();
const F64_PLUS_ONE: u64 = 1.0_f64.to_bits();
const F64_PLUS_TWO: u64 = 2.0_f64.to_bits();

/// Cheap typed rewrites. Returns how many instructions were rewritten.
pub fn instcombine(func: &mut MirFunc) -> usize {
    combine(func, true)
}

fn combine(func: &mut MirFunc, strength: bool) -> usize {
    let before = reachable(func);
    let mut total = 0;
    for _ in 0..8 {
        let n = instcombine_once(func, strength);
        if n == 0 {
            break;
        }
        total += n;
    }
    if total > 0 {
        drop_cut_blocks(func, &before);
        dce(func);
    }
    total
}

/// The blocks the entry reaches.
fn reachable(func: &MirFunc) -> HashSet<BlockId> {
    let mut seen = HashSet::from_iter([func.entry]);
    let mut work = vec![func.entry];
    while let Some(b) = work.pop() {
        for s in func.block(b).term.as_ref().map(Terminator::succs).unwrap_or_default() {
            if seen.insert(s) {
                work.push(s);
            }
        }
    }
    seen
}

/// A block a folded branch cut off empties: it would read values whose
/// blocks no longer dominate it (a dead arm after `x && true` became `x`
/// and a constant). Its successors forget it as a way in.
fn drop_cut_blocks(func: &mut MirFunc, before: &HashSet<BlockId>) {
    let after = reachable(func);
    let cut: Vec<BlockId> = before.iter().copied().filter(|b| !after.contains(b)).collect();
    if cut.is_empty() {
        return;
    }
    for &b in &cut {
        let block = func.block_mut(b);
        block.insts.clear();
        block.term = Some(Terminator::Unreachable);
        func.term_locs.remove(&b);
    }
    for block in &mut func.blocks {
        for inst in &mut block.insts {
            if let MirInst::Phi { args, .. } = inst {
                args.retain(|(p, _)| !cut.contains(p));
            }
        }
    }
}

fn instcombine_once(func: &mut MirFunc, strength: bool) -> usize {
    let mut subst: HashMap<ValueId, ValueId> = HashMap::default();
    let mut hits = 0usize;
    let mut drop: HashSet<ValueId> = HashSet::default();
    // LICM parks Const in the preheader; look up by ValueId, not block.
    let mut consts: HashMap<ValueId, MirConst> = HashMap::default();
    for block in &func.blocks {
        for inst in &block.insts {
            if let MirInst::Const { dest, c } = *inst {
                consts.insert(dest, c);
            }
        }
    }
    if strength {
        hits += exact_recip_divs(func, &mut consts);
    }
    hits += reassoc_int_consts(func, &mut consts);

    let finite = known_finite(func, &consts);
    let nonzero = known_nonzero(&consts);
    let neg_of = neg_sources(func);
    let singles = single_values(func, &consts);

    for block in &mut func.blocks {
        for inst in &mut block.insts {
            inst.rewrite_values(|v| resolve(&subst, v));
            if inst.is_phi() {
                continue;
            }
            if let MirInst::Const { dest, c } = *inst {
                consts.insert(dest, c);
                continue;
            }
            if let MirInst::Cast { kind: MirCastKind::RoundF32, src, dest, .. } = *inst
                && singles.contains(&src)
            {
                // Rounding a single changes nothing.
                subst.insert(dest, src);
                drop.insert(dest);
                hits += 1;
                continue;
            }
            match fold_inst(inst, &consts, &finite, &nonzero, &neg_of, strength) {
                Fold::Subst(keep) => {
                    let dest = inst.dest();
                    subst.insert(dest, keep);
                    drop.insert(dest);
                    hits += 1;
                }
                Fold::ToConst(c) => {
                    let dest = inst.dest();
                    *inst = MirInst::Const { dest, c };
                    consts.insert(dest, c);
                    hits += 1;
                }
                Fold::Rewrite => hits += 1,
                Fold::None => {}
            }
        }
        if let Some(term) = &mut block.term {
            term.rewrite_values(|v| resolve(&subst, v));
        }
    }

    func.replace_uses(&subst);
    for block in &mut func.blocks {
        block.insts.retain(|i| !drop.contains(&i.dest()));
    }

    let mut known: HashMap<ValueId, MirConst> = HashMap::default();
    for block in &func.blocks {
        for inst in &block.insts {
            if let MirInst::Const { dest, c } = *inst {
                known.insert(dest, c);
            }
        }
    }
    // A branch on `!c` branches on `c` with its arms swapped.
    let nots: HashMap<ValueId, ValueId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match *i {
            MirInst::Unary { dest, op: MirUnaryOp::Not, src } if func.ty(src) == MirTy::Bool => Some((dest, src)),
            _ => None,
        })
        .collect();
    for block in &mut func.blocks {
        if let Some(Terminator::Br { cond, taken, not_taken }) = &mut block.term
            && let Some(&src) = nots.get(cond)
        {
            *cond = src;
            std::mem::swap(taken, not_taken);
            hits += 1;
        }
    }
    // Each folded branch's (block, successor it no longer reaches).
    let mut dead_edges: Vec<(BlockId, BlockId)> = Vec::new();
    for block in &mut func.blocks {
        let Some(term) = &mut block.term else {
            continue;
        };
        let Terminator::Br {
            cond,
            taken,
            not_taken,
        } = *term
        else {
            continue;
        };
        let Some(MirConst::Bool(c)) = known.get(&cond).copied() else {
            continue;
        };
        let (dest, dead) = if c { (taken, not_taken) } else { (not_taken, taken) };
        *term = Terminator::Jump { dest };
        if dead != dest {
            dead_edges.push((block.id, dead));
        }
        hits += 1;
    }
    // The join a folded branch no longer reaches drops that edge's phi
    // inputs, so phi preds stay the block's preds (#1899).
    for (from, to) in dead_edges {
        let Some(block) = func.blocks.iter_mut().find(|b| b.id == to) else {
            continue;
        };
        for inst in &mut block.insts {
            if let MirInst::Phi { args, .. } = inst {
                args.retain(|(pred, _)| *pred != from);
            }
        }
    }

    hits
}

/// Doubles that are exactly a single: `RoundF32` results, constants a
/// single holds, and the φs of only such values (a greatest fixed point,
/// so a loop's φ of itself counts).
fn single_values(func: &MirFunc, consts: &HashMap<ValueId, MirConst>) -> HashSet<ValueId> {
    let insts = || func.blocks.iter().flat_map(|b| &b.insts);
    let exact = |c: &MirConst| matches!(c, MirConst::F64(b) if f64::from(f64::from_bits(*b) as f32).to_bits() == *b);
    let mut set: HashSet<ValueId> = insts()
        .filter_map(|i| match i {
            MirInst::Cast { dest, kind: MirCastKind::RoundF32, .. } => Some(*dest),
            _ => None,
        })
        .chain(consts.iter().filter(|(_, c)| exact(c)).map(|(v, _)| *v))
        .collect();
    let phis: Vec<(ValueId, Vec<ValueId>)> = insts()
        .filter_map(|i| match i {
            MirInst::Phi { dest, ty: MirTy::F64, args } => Some((*dest, args.iter().map(|(_, v)| *v).collect())),
            _ => None,
        })
        .collect();
    let mut live: HashSet<ValueId> = phis.iter().map(|(d, _)| *d).collect();
    loop {
        let gone: Vec<ValueId> = phis
            .iter()
            .filter(|(d, srcs)| live.contains(d) && !srcs.iter().all(|s| set.contains(s) || live.contains(s)))
            .map(|(d, _)| *d)
            .collect();
        if gone.is_empty() {
            break;
        }
        for d in gone {
            live.remove(&d);
        }
    }
    set.extend(live);
    set
}

/// The constant `inst` computes from the constants in `consts`, when it
/// folds to one without trapping (for [`super::sccp`]). Identities that
/// keep an operand do not count.
pub(super) fn const_of(inst: &MirInst, consts: &HashMap<ValueId, MirConst>) -> Option<MirConst> {
    if let MirInst::Const { c, .. } = inst {
        return Some(*c);
    }
    let mut copy = inst.clone();
    match fold_inst(&mut copy, consts, &HashSet::default(), &HashSet::default(), &HashMap::default(), false) {
        Fold::ToConst(c) => Some(c),
        _ => None,
    }
}

enum Fold {
    None,
    /// Replace dest with an existing value (identity).
    Subst(ValueId),
    ToConst(MirConst),
    /// In-place rewrite (strength reduce).
    Rewrite,
}

fn fold_inst(
    inst: &mut MirInst,
    consts: &HashMap<ValueId, MirConst>,
    finite: &HashSet<ValueId>,
    nonzero: &HashSet<ValueId>,
    neg_of: &HashMap<ValueId, ValueId>,
    strength: bool,
) -> Fold {
    match inst {
        MirInst::Bin {
            op,
            ty,
            lhs,
            rhs,
            dest: _,
        } => fold_bin(FoldBinArgs {
            op: *op,
            ty: *ty,
            lhs: *lhs,
            rhs: *rhs,
            consts,
            finite,
            nonzero,
            neg_of,
            strength,
            inst,
        }),
        MirInst::Cmp {
            op,
            ty,
            lhs,
            rhs,
            dest: _,
        } => {
            if let Some(c) = cmp_identity(*op, *ty, *lhs, *rhs, consts) {
                return Fold::ToConst(MirConst::Bool(c));
            }
            let (Some(a), Some(b)) = (consts.get(lhs).copied(), consts.get(rhs).copied()) else {
                return Fold::None;
            };
            match eval_cmp(*op, *ty, a, b) {
                Some(c) => Fold::ToConst(MirConst::Bool(c)),
                None => Fold::None,
            }
        }
        // A known pick, or two picks of one word, is that word.
        MirInst::Select { cond, then, els, .. } => {
            let pick = match consts.get(cond) {
                Some(MirConst::Bool(true)) => *then,
                Some(MirConst::Bool(false)) => *els,
                _ if then == els => *then,
                _ => return Fold::None,
            };
            match consts.get(&pick) {
                Some(&c) => Fold::ToConst(c),
                None => Fold::Subst(pick),
            }
        }
        MirInst::Unary { op, src, dest: _ } => match *op {
            MirUnaryOp::Neg => {
                if let Some(&inner) = neg_of.get(src) {
                    return Fold::Subst(inner);
                }
                match consts.get(src).copied().and_then(eval_neg) {
                    Some(n) => Fold::ToConst(n),
                    None => Fold::None,
                }
            }
            MirUnaryOp::Not => match consts.get(src).copied() {
                Some(MirConst::Bool(b)) => Fold::ToConst(MirConst::Bool(!b)),
                _ => Fold::None,
            },
        },
        MirInst::Cast {
            kind,
            to,
            src,
            dest: _,
        } => {
            let Some(c) = consts.get(src).copied() else {
                return Fold::None;
            };
            match eval_cast(*kind, *to, c) {
                Some(n) => Fold::ToConst(n),
                None => Fold::None,
            }
        }
        _ => Fold::None,
    }
}

/// A compare its operands decide without their values: a word against
/// itself (not a `float`, which may be NaN), and an unsigned compare with
/// `0` (no word is below it).
fn cmp_identity(op: MirCmpOp, ty: MirTy, lhs: ValueId, rhs: ValueId, consts: &HashMap<ValueId, MirConst>) -> Option<bool> {
    if lhs == rhs && ty != MirTy::F64 {
        return Some(matches!(op, MirCmpOp::Eq | MirCmpOp::Le | MirCmpOp::Ge | MirCmpOp::ULe | MirCmpOp::UGe));
    }
    if ty != MirTy::I64 {
        return None;
    }
    let zero = |v: ValueId| consts.get(&v) == Some(&MirConst::I64(0));
    match op {
        MirCmpOp::ULt if zero(rhs) => Some(false),
        MirCmpOp::UGe if zero(rhs) => Some(true),
        MirCmpOp::UGt if zero(lhs) => Some(false),
        MirCmpOp::ULe if zero(lhs) => Some(true),
        _ => None,
    }
}

struct FoldBinArgs<'args> {
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    consts: &'args HashMap<ValueId, MirConst>,
    finite: &'args HashSet<ValueId>,
    nonzero: &'args HashSet<ValueId>,
    neg_of: &'args HashMap<ValueId, ValueId>,
    strength: bool,
    inst: &'args mut MirInst,
}

fn fold_bin(args: FoldBinArgs<'_>) -> Fold {
    let FoldBinArgs {
        op,
        ty,
        lhs,
        rhs,
        consts,
        finite,
        nonzero,
        neg_of,
        strength,
        inst,
    } = args;

    let lc = consts.get(&lhs).copied();
    let rc = consts.get(&rhs).copied();
    if let (Some(a), Some(b)) = (lc, rc)
        && let Some(c) = eval_bin(op, ty, a, b) {
            return Fold::ToConst(c);
        }
    if let Some(keep) = identity(op, ty, lhs, rhs, lc, rc) {
        return Fold::Subst(keep);
    }
    if let Some(zero) = zeroing(op, ty, lhs, rhs, lc, rc) {
        return Fold::ToConst(zero);
    }
    if let Some(c) = finite_fold(op, ty, lhs, rhs, finite, nonzero, neg_of) {
        return Fold::ToConst(c);
    }
    if !strength {
        return Fold::None;
    }
    if strength_mul2(op, ty, lhs, rhs, lc, rc, inst) {
        return Fold::Rewrite;
    }
    if strength_mul_neg1(op, ty, lhs, rhs, lc, rc, inst) {
        return Fold::Rewrite;
    }
    Fold::None
}

/// `x-x` / `x+(-x)` → `+0`, `x/x` → `+1` when x is proven finite (and nonzero for div).
fn finite_fold(
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    finite: &HashSet<ValueId>,
    nonzero: &HashSet<ValueId>,
    neg_of: &HashMap<ValueId, ValueId>,
) -> Option<MirConst> {
    if !ty.is_float() {
        return None;
    }
    let plus_zero = match ty {
        MirTy::F64 => MirConst::F64(F64_PLUS_ZERO),
        _ => return None,
    };
    let plus_one = match ty {
        MirTy::F64 => MirConst::F64(F64_PLUS_ONE),
        _ => return None,
    };
    match op {
        MirBinOp::Sub if lhs == rhs && finite.contains(&lhs) => Some(plus_zero),
        MirBinOp::Add
            if finite.contains(&lhs) && neg_of.get(&rhs) == Some(&lhs)
                || finite.contains(&rhs) && neg_of.get(&lhs) == Some(&rhs) =>
        {
            Some(plus_zero)
        }
        MirBinOp::Div
            if lhs == rhs && finite.contains(&lhs) && nonzero.contains(&lhs) =>
        {
            Some(plus_one)
        }
        _ => None,
    }
}

fn strength_mul_neg1(
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    lc: Option<MirConst>,
    rc: Option<MirConst>,
    inst: &mut MirInst,
) -> bool {
    if op != MirBinOp::Mul || !ty.is_float() {
        return false;
    }
    let src = if is_minus_one(ty, rc) {
        lhs
    } else if is_minus_one(ty, lc) {
        rhs
    } else {
        return false;
    };
    let dest = inst.dest();
    *inst = MirInst::Unary {
        dest,
        op: MirUnaryOp::Neg,
        src,
    };
    true
}

fn is_minus_one(ty: MirTy, c: Option<MirConst>) -> bool {
    match (ty, c) {
        (MirTy::F64, Some(MirConst::F64(b))) => b == (-1.0_f64).to_bits(),
        _ => false,
    }
}

/// Exact `1/c` when `c` is a normal power of two (mantissa 0), including sign.
fn exact_recip(c: MirConst) -> Option<MirConst> {
    match c {
        MirConst::F64(bits) => {
            let x = f64::from_bits(bits);
            if !x.is_finite() || x == 0.0 {
                return None;
            }
            if bits & ((1u64 << 52) - 1) != 0 {
                return None;
            }
            let r = 1.0 / x;
            if !r.is_finite() {
                return None;
            }
            Some(MirConst::F64(r.to_bits()))
        }
        _ => None,
    }
}

/// `x / c` → `x * (1/c)` when `c` is a power of two, so `1/c` is exact.
/// Each division gets its own reciprocal const: `c` itself may also be
/// returned, read elsewhere, or held in a debug or deopt slot.
fn exact_recip_divs(func: &mut MirFunc, consts: &mut HashMap<ValueId, MirConst>) -> usize {
    let mut hits = 0;
    for bi in 0..func.blocks.len() {
        let mut i = 0;
        while i < func.blocks[bi].insts.len() {
            let MirInst::Bin {
                op: MirBinOp::Div,
                ty,
                rhs,
                ..
            } = func.blocks[bi].insts[i]
            else {
                i += 1;
                continue;
            };
            let Some(r) = ty
                .is_float()
                .then(|| consts.get(&rhs).copied().and_then(exact_recip))
                .flatten()
            else {
                i += 1;
                continue;
            };
            let dest = ValueId(func.types.len() as u32);
            func.types.push(ty);
            consts.insert(dest, r);
            let block = &mut func.blocks[bi];
            if let MirInst::Bin { op, rhs, .. } = &mut block.insts[i] {
                *op = MirBinOp::Mul;
                *rhs = dest;
            }
            block.insts.insert(i, MirInst::Const { dest, c: r });
            hits += 1;
            i += 2;
        }
    }
    hits
}

/// `(x + a) + b` → `x + (a + b)` on `int` when `a` and `b` have one sign
/// (a `-` of a constant counts as `+` of its negation): the sum traps
/// exactly when the two steps would, as each step moves `x` the same way.
/// The inner add stays where anything else reads it, and where its trap
/// is not the outer one's ([`drop_covered_steps`]).
fn reassoc_int_consts(func: &mut MirFunc, consts: &mut HashMap<ValueId, MirConst>) -> usize {
    let steps: HashMap<ValueId, (ValueId, i64)> = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| const_step(i, consts).map(|s| (i.dest(), s)))
        .collect();
    let mut hits = 0;
    for bi in 0..func.blocks.len() {
        let mut i = 0;
        while i < func.blocks[bi].insts.len() {
            let Some((inner, b)) = const_step(&func.blocks[bi].insts[i], consts) else {
                i += 1;
                continue;
            };
            let Some(&(x, a)) = steps.get(&inner) else {
                i += 1;
                continue;
            };
            let Some(k) = a.checked_add(b).filter(|_| (a >= 0) == (b >= 0) && a != 0 && b != 0) else {
                i += 1;
                continue;
            };
            let dest = ValueId(func.types.len() as u32);
            func.types.push(MirTy::I64);
            consts.insert(dest, MirConst::I64(k));
            let block = &mut func.blocks[bi];
            if let MirInst::Bin { op, lhs, rhs, .. } = &mut block.insts[i] {
                *op = MirBinOp::Add;
                *lhs = x;
                *rhs = dest;
            }
            block.insts.insert(i, MirInst::Const { dest, c: MirConst::I64(k) });
            hits += 1;
            i += 2;
        }
    }
    if hits > 0 {
        drop_covered_steps(func, consts);
    }
    hits
}

/// Drop `x + a` that nothing reads when an `x + b` further on, of the same
/// sign and at least as far, traps whenever it would, with nothing between
/// them a panic could come before or after. `dce` keeps it for its trap.
fn drop_covered_steps(func: &mut MirFunc, consts: &HashMap<ValueId, MirConst>) {
    let mut read: HashSet<ValueId> = HashSet::default();
    for block in &func.blocks {
        read.extend(block.insts.iter().flat_map(|i| i.operands()));
        read.extend(block.term.iter().flat_map(|t| t.uses()));
    }
    let mut covered: HashSet<ValueId> = HashSet::default();
    for block in &func.blocks {
        // The furthest step from each value to come, by its sign.
        let mut ahead: HashMap<(ValueId, bool), i64> = HashMap::default();
        for inst in block.insts.iter().rev() {
            let Some((x, k)) = const_step(inst, consts) else {
                if inst.is_effect_barrier() || inst.may_trap(func) {
                    ahead.clear();
                }
                continue;
            };
            let far = ahead.get(&(x, k >= 0)).copied();
            if !read.contains(&inst.dest()) && far.is_some_and(|f| f.unsigned_abs() >= k.unsigned_abs()) {
                covered.insert(inst.dest());
                continue;
            }
            // Its own trap comes before those of other values' steps.
            ahead.retain(|(y, _), _| *y == x);
            ahead.insert((x, k >= 0), k);
        }
    }
    for block in &mut func.blocks {
        block.insts.retain(|i| !covered.contains(&i.dest()));
    }
}

/// `x + k` (or `x - k`) on `int` as `(x, k)`.
fn const_step(inst: &MirInst, consts: &HashMap<ValueId, MirConst>) -> Option<(ValueId, i64)> {
    let MirInst::Bin { op, ty: MirTy::I64, lhs, rhs, .. } = *inst else {
        return None;
    };
    let Some(MirConst::I64(k)) = consts.get(&rhs).copied() else {
        return None;
    };
    match op {
        MirBinOp::Add => Some((lhs, k)),
        MirBinOp::Sub => Some((lhs, k.checked_neg()?)),
        _ => None,
    }
}

fn known_finite(func: &MirFunc, consts: &HashMap<ValueId, MirConst>) -> HashSet<ValueId> {
    let mut finite = HashSet::default();
    for (&v, &c) in consts {
        match c {
            MirConst::F64(b) if f64::from_bits(b).is_finite() => {
                finite.insert(v);
            }
            _ => {}
        }
    }
    for _ in 0..8 {
        let n = finite.len();
        for block in &func.blocks {
            for inst in &block.insts {
                match inst {
                    MirInst::Cast {
                        kind: MirCastKind::IntToFloat,
                        dest,
                        ..
                    } => {
                        finite.insert(*dest);
                    }
                    MirInst::Unary {
                        op: MirUnaryOp::Neg,
                        src,
                        dest,
                    } if finite.contains(src) => {
                        finite.insert(*dest);
                    }
                    MirInst::Phi { dest, args, ty, .. } if ty.is_float()
                        && args.iter().all(|(_, v)| finite.contains(v)) => {
                            finite.insert(*dest);
                        }
                    _ => {}
                }
            }
        }
        if finite.len() == n {
            break;
        }
    }
    finite
}

fn known_nonzero(consts: &HashMap<ValueId, MirConst>) -> HashSet<ValueId> {
    let mut out = HashSet::default();
    for (&v, &c) in consts {
        match c {
            MirConst::F64(b) if f64::from_bits(b) != 0.0 => {
                out.insert(v);
            }
            _ => {}
        }
    }
    out
}

fn neg_sources(func: &MirFunc) -> HashMap<ValueId, ValueId> {
    let mut m = HashMap::default();
    for block in &func.blocks {
        for inst in &block.insts {
            if let MirInst::Unary {
                op: MirUnaryOp::Neg,
                src,
                dest,
            } = *inst
                && !func.ty(src).is_int()
            {
                // `-(-x)` is `x` for floats; for an int, `x == MIN` traps.
                m.insert(dest, src);
            }
        }
    }
    m
}

fn identity(
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    lc: Option<MirConst>,
    rc: Option<MirConst>,
) -> Option<ValueId> {
    match op {
        MirBinOp::Add if is_plus_zero(ty, rc) => Some(lhs),
        MirBinOp::Add if is_plus_zero(ty, lc) => Some(rhs),
        MirBinOp::Sub if is_int_zero(ty, rc) => Some(lhs),
        MirBinOp::Mul if is_plus_one(ty, rc) => Some(lhs),
        MirBinOp::Mul if is_plus_one(ty, lc) => Some(rhs),
        MirBinOp::Div if is_plus_one(ty, rc) => Some(lhs),
        MirBinOp::BitOr | MirBinOp::Xor | MirBinOp::Shl | MirBinOp::Shr
            if is_int_zero(ty, rc) =>
        {
            Some(lhs)
        }
        MirBinOp::BitAnd if is_int_minus_one(ty, rc) => Some(lhs),
        MirBinOp::BitAnd if is_int_minus_one(ty, lc) => Some(rhs),
        // `x && true`, `x || false`, `x != false`: a test's part a fold
        // made constant (a flag [`super::thread_loop_exits`] retired).
        MirBinOp::BitAnd if is_bool(ty, rc, true) => Some(lhs),
        MirBinOp::BitAnd if is_bool(ty, lc, true) => Some(rhs),
        MirBinOp::BitOr | MirBinOp::Xor if is_bool(ty, rc, false) => Some(lhs),
        MirBinOp::BitOr | MirBinOp::Xor if is_bool(ty, lc, false) => Some(rhs),
        _ => None,
    }
}

fn zeroing(
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    lc: Option<MirConst>,
    rc: Option<MirConst>,
) -> Option<MirConst> {
    if !ty.is_int() {
        return None;
    }
    match op {
        MirBinOp::Sub if lhs == rhs => Some(MirConst::I64(0)),
        MirBinOp::Mul if is_int_zero(ty, lc) || is_int_zero(ty, rc) => Some(MirConst::I64(0)),
        MirBinOp::BitAnd if is_int_zero(ty, lc) || is_int_zero(ty, rc) => Some(MirConst::I64(0)),
        MirBinOp::Rem if is_plus_one(ty, rc) => Some(MirConst::I64(0)),
        _ => None,
    }
}

fn strength_mul2(
    op: MirBinOp,
    ty: MirTy,
    lhs: ValueId,
    rhs: ValueId,
    lc: Option<MirConst>,
    rc: Option<MirConst>,
    inst: &mut MirInst,
) -> bool {
    if op != MirBinOp::Mul {
        return false;
    }
    let src = if is_plus_two(ty, rc) {
        lhs
    } else if is_plus_two(ty, lc) {
        rhs
    } else {
        return false;
    };
    if let MirInst::Bin {
        op, lhs, rhs, dest: _, ty: _,
    } = inst
    {
        *op = MirBinOp::Add;
        *lhs = src;
        *rhs = src;
        return true;
    }
    false
}

fn is_plus_zero(ty: MirTy, c: Option<MirConst>) -> bool {
    match (ty, c) {
        (MirTy::I64, Some(MirConst::I64(0))) => true,
        (MirTy::F64, Some(MirConst::F64(b))) => b == F64_PLUS_ZERO,
        _ => false,
    }
}

fn is_plus_one(ty: MirTy, c: Option<MirConst>) -> bool {
    match (ty, c) {
        (MirTy::I64, Some(MirConst::I64(1))) => true,
        (MirTy::F64, Some(MirConst::F64(b))) => b == F64_PLUS_ONE,
        _ => false,
    }
}

fn is_plus_two(ty: MirTy, c: Option<MirConst>) -> bool {
    match (ty, c) {
        (MirTy::I64, Some(MirConst::I64(2))) => true,
        (MirTy::F64, Some(MirConst::F64(b))) => b == F64_PLUS_TWO,
        _ => false,
    }
}

fn is_int_zero(ty: MirTy, c: Option<MirConst>) -> bool {
    matches!((ty, c), (MirTy::I64, Some(MirConst::I64(0))))
}

fn is_bool(ty: MirTy, c: Option<MirConst>, k: bool) -> bool {
    ty == MirTy::Bool && c == Some(MirConst::Bool(k))
}

fn is_int_minus_one(ty: MirTy, c: Option<MirConst>) -> bool {
    matches!((ty, c), (MirTy::I64, Some(MirConst::I64(-1))))
}

/// `a op b` on constants of `ty`, unless it would trap at run time.
pub(super) fn eval_bin(op: MirBinOp, ty: MirTy, a: MirConst, b: MirConst) -> Option<MirConst> {
    match ty {
        MirTy::I64 => {
            let (MirConst::I64(x), MirConst::I64(y)) = (a, b) else {
                return None;
            };
            Some(MirConst::I64(eval_i64(op, x, y)?))
        }
        MirTy::F64 => {
            let (MirConst::F64(x), MirConst::F64(y)) = (a, b) else {
                return None;
            };
            Some(MirConst::F64(eval_f64(op, x, y)?))
        }
        _ => None,
    }
}

/// An int op that traps at run time (overflow, division by zero) is not
/// folded, so the trap stays.
fn eval_i64(op: MirBinOp, a: i64, b: i64) -> Option<i64> {
    use common::int_arith;
    Some(match op {
        MirBinOp::Add => int_arith::add(a, b).ok()?,
        MirBinOp::Sub => int_arith::sub(a, b).ok()?,
        MirBinOp::Mul => int_arith::mul(a, b).ok()?,
        MirBinOp::Div => int_arith::div(a, b).ok()?,
        MirBinOp::Rem => int_arith::rem(a, b).ok()?,
        MirBinOp::BitAnd => a & b,
        MirBinOp::BitOr => a | b,
        MirBinOp::Xor => a ^ b,
        MirBinOp::Shl if (0..64).contains(&b) => a.wrapping_shl(b as u32),
        MirBinOp::Shr if (0..64).contains(&b) => a.wrapping_shr(b as u32),
        _ => return None,
    })
}

fn eval_f64(op: MirBinOp, a_bits: u64, b_bits: u64) -> Option<u64> {
    let a = f64::from_bits(a_bits);
    let b = f64::from_bits(b_bits);
    let r = match op {
        MirBinOp::Add => a + b,
        MirBinOp::Sub => a - b,
        MirBinOp::Mul => a * b,
        MirBinOp::Div if b != 0.0 => a / b,
        MirBinOp::Rem if b != 0.0 => a % b,
        _ => return None,
    };
    Some(r.to_bits())
}

fn eval_cmp(op: MirCmpOp, ty: MirTy, a: MirConst, b: MirConst) -> Option<bool> {
    match (ty, a, b) {
        (MirTy::I64, MirConst::I64(x), MirConst::I64(y)) => Some(cmp_int(op, x, y)),
        (MirTy::F64, MirConst::F64(x), MirConst::F64(y)) => {
            cmp_float(op, f64::from_bits(x), f64::from_bits(y))
        }
        _ => None,
    }
}

fn cmp_int(op: MirCmpOp, a: i64, b: i64) -> bool {
    let (ua, ub) = (a as u64, b as u64);
    match op {
        MirCmpOp::Lt => a < b,
        MirCmpOp::Le => a <= b,
        MirCmpOp::Gt => a > b,
        MirCmpOp::Ge => a >= b,
        MirCmpOp::Eq => a == b,
        MirCmpOp::Ne => a != b,
        MirCmpOp::ULt => ua < ub,
        MirCmpOp::ULe => ua <= ub,
        MirCmpOp::UGt => ua > ub,
        MirCmpOp::UGe => ua >= ub,
    }
}

/// Ordered float compares (dense `fcmp.o*`). Refuse NaN — leave the cmp.
fn cmp_float<T: PartialOrd>(op: MirCmpOp, a: T, b: T) -> Option<bool> {
    a.partial_cmp(&b)?;
    Some(match op {
        MirCmpOp::Lt => a < b,
        MirCmpOp::Le => a <= b,
        MirCmpOp::Gt => a > b,
        MirCmpOp::Ge => a >= b,
        MirCmpOp::Eq => a == b,
        MirCmpOp::Ne => a != b,
        // Never on floats.
        MirCmpOp::ULt | MirCmpOp::ULe | MirCmpOp::UGt | MirCmpOp::UGe => return None,
    })
}

fn eval_neg(c: MirConst) -> Option<MirConst> {
    Some(match c {
        MirConst::I64(v) => MirConst::I64(v.checked_neg()?),
        MirConst::F64(b) => MirConst::F64((-f64::from_bits(b)).to_bits()),
        MirConst::Bool(_) => return None,
    })
}

fn eval_cast(kind: MirCastKind, to: MirTy, c: MirConst) -> Option<MirConst> {
    match (kind, to, c) {
        (MirCastKind::IntToFloat, MirTy::F64, MirConst::I64(v)) => {
            Some(MirConst::f64(v as f64))
        }
        (MirCastKind::FloatToInt, MirTy::I64, MirConst::F64(b)) => {
            Some(MirConst::I64(f64::from_bits(b) as i64))
        }
        (MirCastKind::RoundF32, MirTy::F64, MirConst::F64(b)) => {
            Some(MirConst::f64(f64::from(f64::from_bits(b) as f32)))
        }
        _ => None,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::builder::MirBuilder;
    use crate::mir::{MirBinOp, MirCastKind, MirCmpOp, MirConst, MirTy, MirUnaryOp};

    fn count_bin(func: &MirFunc, op: MirBinOp) -> usize {
        func.blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter(|i| matches!(i, MirInst::Bin { op: o, .. } if *o == op))
            .count()
    }

    #[test]
    fn folded_branch_drops_the_dead_edge_phi_input() {
        // A `brif` on a constant becomes a `jump` (#1899): the join's phi
        // loses the input from the edge that no longer exists.
        let text = "func @f(v0: i64) -> i64 {
bb0:
    v1 = bconst true
    brif v1, bb1, bb2
bb1:
    v2 = iconst.i64 1
    jump bb2
bb2:
    v3 = phi.i64 [bb0: v0, bb1: v2]
    return v3
}";
        let mut f = crate::mir::parse_func(text).expect(text);
        f.verify().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
    }

    #[test]
    fn f64_identity_on_binop_result() {
        let mut b = MirBuilder::new("id");
        let x = b.add_param(MirTy::F64).unwrap();
        let y = b.add_param(MirTy::F64).unwrap();
        let s = b.ins_binop(MirBinOp::Add, x, y).unwrap();
        let one = b.ins_const(MirConst::f64(1.0)).unwrap();
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        let t = b.ins_binop(MirBinOp::Mul, s, one).unwrap();
        let u = b.ins_binop(MirBinOp::Add, t, z).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(u)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 1);
        assert_eq!(count_bin(&f, MirBinOp::Add), 2);
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 0);
        assert_eq!(count_bin(&f, MirBinOp::Add), 1);
    }

    #[test]
    fn i64_add_zero_and_const_fold() {
        let mut b = MirBuilder::new("i");
        let x = b.add_param(MirTy::I64).unwrap();
        let two = b.ins_const(MirConst::I64(2)).unwrap();
        let three = b.ins_const(MirConst::I64(3)).unwrap();
        let k = b.ins_binop(MirBinOp::Mul, two, three).unwrap();
        let s = b.ins_binop(MirBinOp::Add, x, k).unwrap();
        let z = b.ins_const(MirConst::I64(0)).unwrap();
        let t = b.ins_binop(MirBinOp::Add, s, z).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(t)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 0);
        assert_eq!(count_bin(&f, MirBinOp::Add), 1);
    }

    #[test]
    fn mul2_sees_const_in_other_block() {
        let mut b = MirBuilder::new("pre");
        let x = b.add_param(MirTy::F64).unwrap();
        let two = b.ins_const(MirConst::f64(2.0)).unwrap();
        let body = b.create_block();
        b.jump(body).unwrap();
        b.switch_to_block(body);
        let p = b.ins_binop(MirBinOp::Mul, x, two).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(p)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 0);
        assert_eq!(count_bin(&f, MirBinOp::Add), 1);
    }

    #[test]
    fn const_cmp_folds_branch() {
        let mut b = MirBuilder::new("br");
        let x = b.add_param(MirTy::F64).unwrap();
        let four = b.ins_const(MirConst::f64(4.0)).unwrap();
        let two = b.ins_const(MirConst::f64(2.0)).unwrap();
        let cond = b.ins_cmp(MirCmpOp::Gt, four, two).unwrap();
        let yes = b.create_block();
        let no = b.create_block();
        b.branch(cond, yes, no).unwrap();
        b.switch_to_block(yes);
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(x)).unwrap();
        b.switch_to_block(no);
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        b.ret(Some(z)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert!(
            f.blocks.iter().any(|bl| matches!(bl.term, Some(Terminator::Jump { .. }))),
            "const-true compare must become a goto"
        );
        assert!(
            !f.blocks.iter().any(|bl| {
                bl.insts
                    .iter()
                    .any(|i| matches!(i, MirInst::Cmp { .. }))
            }),
            "folded compare is dead"
        );
    }

    #[test]
    fn refuses_float_mul_zero() {
        let mut b = MirBuilder::new("nan");
        let x = b.add_param(MirTy::F64).unwrap();
        let z = b.ins_const(MirConst::f64(0.0)).unwrap();
        let p = b.ins_binop(MirBinOp::Mul, x, z).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(p)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(instcombine(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 1);
    }

    #[test]
    fn refuses_div_by_zero() {
        let mut b = MirBuilder::new("div0");
        let two = b.ins_const(MirConst::I64(2)).unwrap();
        let z = b.ins_const(MirConst::I64(0)).unwrap();
        let q = b.ins_binop(MirBinOp::Div, two, z).unwrap();
        b.set_ret_ty(MirTy::I64);
        b.ret(Some(q)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(instcombine(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
    }

    #[test]
    fn exact_recip_pow2_is_mul() {
        let mut b = MirBuilder::new("rcp");
        let x = b.add_param(MirTy::F64).unwrap();
        let eight = b.ins_const(MirConst::f64(8.0)).unwrap();
        let q = b.ins_binop(MirBinOp::Div, x, eight).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 0);
        assert_eq!(count_bin(&f, MirBinOp::Mul), 1);
    }

    #[test]
    fn exact_recip_keeps_a_shared_divisor() {
        // `x / s + s`: the divisor is read again, so it must keep its value.
        let mut b = MirBuilder::new("rcp_shared");
        let x = b.add_param(MirTy::F64).unwrap();
        let eight = b.ins_const(MirConst::f64(8.0)).unwrap();
        let q = b.ins_binop(MirBinOp::Div, x, eight).unwrap();
        let s = b.ins_binop(MirBinOp::Add, q, eight).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(s)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        let consts: HashMap<ValueId, MirConst> = f
            .blocks
            .iter()
            .flat_map(|bl| &bl.insts)
            .filter_map(|i| match *i {
                MirInst::Const { dest, c } => Some((dest, c)),
                _ => None,
            })
            .collect();
        for inst in f.blocks.iter().flat_map(|bl| &bl.insts) {
            match *inst {
                MirInst::Bin { op: MirBinOp::Mul, rhs, .. } => assert_eq!(consts[&rhs], MirConst::f64(0.125)),
                MirInst::Bin { op: MirBinOp::Add, rhs, .. } => assert_eq!(consts[&rhs], MirConst::f64(8.0)),
                _ => {}
            }
        }
    }

    #[test]
    fn exact_recip_keeps_a_returned_divisor() {
        // `x / s` kept for its effect while `s` is returned.
        let mut b = MirBuilder::new("rcp_ret");
        let x = b.add_param(MirTy::F64).unwrap();
        let eight = b.ins_const(MirConst::f64(8.0)).unwrap();
        let _q = b.ins_binop(MirBinOp::Div, x, eight).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(eight)).unwrap();
        let mut f = b.finish().unwrap();
        instcombine(&mut f);
        f.verify().unwrap();
        let ret = f.blocks.iter().find_map(|bl| match bl.term {
            Some(Terminator::Return { lo: Some(v), .. }) => Some(v),
            _ => None,
        });
        let c = f.blocks.iter().flat_map(|bl| &bl.insts).find_map(|i| match *i {
            MirInst::Const { dest, c } if Some(dest) == ret => Some(c),
            _ => None,
        });
        assert_eq!(c, Some(MirConst::f64(8.0)));
    }

    #[test]
    fn refuses_inexact_recip() {
        let mut b = MirBuilder::new("rcp3");
        let x = b.add_param(MirTy::F64).unwrap();
        let three = b.ins_const(MirConst::f64(3.0)).unwrap();
        let q = b.ins_binop(MirBinOp::Div, x, three).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(instcombine(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 1);
    }

    #[test]
    fn cast_minus_self_is_plus_zero() {
        let mut b = MirBuilder::new("xx");
        let i = b.add_param(MirTy::I64).unwrap();
        let xf = b.ins_cast(MirCastKind::IntToFloat, MirTy::F64, i).unwrap();
        let z = b.ins_binop(MirBinOp::Sub, xf, xf).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(z)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Sub), 0);
        assert!(f.blocks.iter().any(|bl| {
            bl.insts.iter().any(|inst| {
                matches!(inst, MirInst::Const { c: MirConst::F64(bits), .. } if *bits == 0.0_f64.to_bits())
            })
        }));
    }

    #[test]
    fn refuses_param_minus_self() {
        let mut b = MirBuilder::new("nan");
        let x = b.add_param(MirTy::F64).unwrap();
        let z = b.ins_binop(MirBinOp::Sub, x, x).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(z)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(instcombine(&mut f), 0);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Sub), 1);
    }

    #[test]
    fn finite_const_div_self_is_one() {
        let mut b = MirBuilder::new("divx");
        let two = b.ins_const(MirConst::f64(2.0)).unwrap();
        let q = b.ins_binop(MirBinOp::Div, two, two).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(q)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Div), 0);
    }

    #[test]
    fn mul_minus_one_is_neg() {
        let mut b = MirBuilder::new("neg1");
        let x = b.add_param(MirTy::F64).unwrap();
        let m = b.ins_const(MirConst::f64(-1.0)).unwrap();
        let p = b.ins_binop(MirBinOp::Mul, x, m).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(p)).unwrap();
        let mut f = b.finish().unwrap();
        assert!(instcombine(&mut f) >= 1);
        f.verify().unwrap();
        assert_eq!(count_bin(&f, MirBinOp::Mul), 0);
        assert!(f.blocks.iter().any(|bl| {
            bl.insts
                .iter()
                .any(|i| matches!(i, MirInst::Unary { op: MirUnaryOp::Neg, .. }))
        }));
    }

    fn count_round(func: &MirFunc) -> usize {
        func.blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter(|i| matches!(i, MirInst::Cast { kind: MirCastKind::RoundF32, .. }))
            .count()
    }

    /// A `RoundF32` of a value that is already single is that value: a
    /// rounded `float32` parameter read again, or a single constant.
    #[test]
    fn round_f32_of_a_single_is_dropped() {
        let mut b = MirBuilder::new("single");
        let x = b.add_param(MirTy::F64).unwrap();
        let r = b.ins_cast(MirCastKind::RoundF32, MirTy::F64, x).unwrap();
        let again = b.ins_cast(MirCastKind::RoundF32, MirTy::F64, r).unwrap();
        let k = b.ins_const(MirConst::f64(0.5)).unwrap();
        let rk = b.ins_cast(MirCastKind::RoundF32, MirTy::F64, k).unwrap();
        let s = b.ins_binop(MirBinOp::Add, again, rk).unwrap();
        b.set_ret_ty(MirTy::F64);
        b.ret(Some(s)).unwrap();
        let mut f = b.finish().unwrap();
        assert_eq!(count_round(&f), 3);
        instcombine(&mut f);
        f.verify().unwrap();
        assert_eq!(count_round(&f), 1, "{f}");
    }

    fn combined(text: &str) -> MirFunc {
        let mut f = crate::mir::parse_func(text).expect(text);
        f.verify().unwrap();
        instcombine(&mut f);
        f.verify().unwrap_or_else(|e| panic!("{e}\n{f}"));
        f
    }

    #[test]
    fn a_word_compared_with_itself_or_an_unsigned_zero_is_known() {
        // `n <= n` and `i >=u 0` hold, `i <u 0` does not: the branches go.
        let f = combined(
            "func @f(v0: i64, v1: i64) -> i64 {
bb0:
    v2 = iconst.i64 0
    v3 = icmp.sle v1, v1
    v4 = icmp.uge v0, v2
    v5 = iand v3, v4
    brif v5, bb1, bb2
bb1:
    v6 = icmp.ult v0, v2
    brif v6, bb2, bb3
bb2:
    return v2
bb3:
    return v0
}",
        );
        assert!(f.blocks.iter().all(|b| !matches!(b.term, Some(Terminator::Br { .. }))), "{f}");
        assert!(!f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::Cmp { .. })), "{f}");
    }

    #[test]
    fn a_float_compared_with_itself_stays() {
        // NaN is not equal to itself.
        let f = combined("func @f(v0: f64) -> bool {\nbb0:\n    v1 = fcmp.oeq v0, v0\n    return v1\n}\n");
        assert!(f.blocks[0].insts.iter().any(|i| matches!(i, MirInst::Cmp { .. })), "{f}");
    }

    #[test]
    fn a_branch_on_a_not_swaps_its_arms() {
        let f = combined(
            "func @f(v0: bool, v1: i64, v2: i64) -> i64 {
bb0:
    v3 = lnot v0
    brif v3, bb1, bb2
bb1:
    return v1
bb2:
    return v2
}",
        );
        assert!(matches!(f.blocks[0].term, Some(Terminator::Br { cond: ValueId(0), taken: BlockId(2), not_taken: BlockId(1) })), "{f}");
    }

    #[test]
    fn constant_steps_of_one_sign_add_up() {
        // `(x + 2) + 3` is `x + 5`, `(x - 2) - 3` is `x - 5`; `(x + 2) - 3`
        // stays, as `x + 2` may trap where `x - 1` does not.
        let f = combined(
            "func @f(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 2
    v2 = iconst.i64 3
    v3 = iadd v0, v1
    v4 = iadd v3, v2
    v5 = isub v0, v1
    v6 = isub v5, v2
    v7 = isub v3, v2
    v8 = iadd v4, v6
    v9 = iadd v8, v7
    return v9
}",
        );
        let consts: HashMap<ValueId, i64> = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match *i {
                MirInst::Const { dest, c: MirConst::I64(k) } => Some((dest, k)),
                _ => None,
            })
            .collect();
        let add_of_x = |k: i64| {
            f.blocks[0].insts.iter().any(|i| matches!(*i, MirInst::Bin { op: MirBinOp::Add, lhs: ValueId(0), rhs, .. } if consts.get(&rhs) == Some(&k)))
        };
        assert!(add_of_x(5), "{f}");
        assert!(add_of_x(-5), "{f}");
        assert!(f.blocks[0].insts.iter().any(|i| matches!(*i, MirInst::Bin { op: MirBinOp::Sub, lhs: ValueId(3), .. })), "{f}");
    }

    #[test]
    fn a_step_a_longer_one_covers_goes() {
        // `x + 1 + 2 + 3` leaves one add; a store between keeps the first,
        // whose trap would come before it.
        let adds = |between: &str| {
            count_bin(
                &combined(&format!(
                    "func @f(v0: i64, v1: heapref) -> i64 {{
bb0:
    v2 = iconst.i64 1
    v3 = iconst.i64 2
    v4 = iconst.i64 3
    v5 = iadd v0, v2
    {between}
    v7 = iadd v5, v3
    v8 = iadd v7, v4
    return v8
}}"
                )),
                MirBinOp::Add,
            )
        };
        assert_eq!(adds(""), 1);
        assert_eq!(adds("v6 = heapsetfield.num v1, v0, 0"), 2);
    }
}
