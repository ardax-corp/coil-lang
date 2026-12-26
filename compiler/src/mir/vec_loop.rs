//! Counted map and reduce loops as one [`MirInst::VecLoop`], anywhere in a
//! function (`docs/internals/simd.md`).
//!
//! A loop `vectorize` matches (`s = s ⊕ term(i)`, or `a[i + k] = value(i)`
//! stores) gets a guarded vector loop in front of its header:
//!
//! ```text
//! P:  ok = i0 < n && every read and write of lanes i0 .. n is in range
//!     br ok, F, E
//! F:  s1 = vecloop i0 .. n    (the reduce or the stores, 8 lanes a time,
//!                              the last block cut at `n`)
//! E:  (empty: the φ copies of the skip, so `P` branches without them)
//! J:  i' = φ(i0 from E, n from F), s' = φ(s0 from E, s1 from F)
//! H:  the old loop, entered at i' (done at once after `F`)
//! ```
//!
//! A failed guard runs the loop as written, panic and all. Stores keep
//! the scalar order however the arrays alias: every read comes before the
//! first store in the body, every store writes at one offset `S`, and no
//! read is behind it (`k >= S`), so a block never reads a lane an earlier
//! iteration would have written after it.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use common::{dense, simd};

use super::byte_scan::{relayout, retarget, Builder, PhiArgs};
use super::func::MirFunc;
use super::inst::{BlockId, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirInst, Terminator, ValueId, VecExpr, VecLoopKind};
use super::licm::{natural_loops, LoopInfo};
use super::ty::MirTy;
use super::vectorize::{match_cond_reduce_on, match_if_store_on, match_push_on, match_reduce_on, match_store_on, may_trap, Bounds, Off, VOp};

/// Rewrite every loop that qualifies. Returns how many did.
pub fn vec_loops(func: &mut MirFunc) -> usize {
    if func.debug_keep {
        return 0;
    }
    let mut done: HashSet<BlockId> = HashSet::default();
    let mut runs: Vec<(BlockId, Vec<BlockId>)> = Vec::new();
    'outer: for _ in 0..16 {
        for lp in &natural_loops(func) {
            if !done.insert(lp.header) {
                continue;
            }
            if let Some(plan) = plan_loop(func, lp) {
                let run = apply(func, lp, plan);
                runs.push((lp.header, run));
                continue 'outer;
            }
        }
        break;
    }
    if !runs.is_empty() {
        relayout(func, &runs);
    }
    runs.len()
}

/// A loop body's tree with constant offsets (`VOp`), before its values
/// are placed in front of the loop.
enum Shape {
    Reduce { acc: ValueId, ty: u8, fold: u8, term: VOp, stores: Vec<(ValueId, Off, u8, VOp)> },
    Store { stores: Vec<(ValueId, Off, u8, VOp)> },
    /// `acc.push(value)`; `acc` is the header's φ of the array.
    Push { acc: ValueId, ty: u8, value: VOp },
}

struct Plan {
    iv: ValueId,
    init: ValueId,
    n: ValueId,
    shape: Shape,
    /// Invariants the guard checks the ranges of.
    bounds: Bounds,
}

fn plan_loop(func: &MirFunc, lp: &LoopInfo) -> Option<Plan> {
    if lp.header == func.entry {
        return None;
    }
    let plan = if let Some(r) = match_reduce_on(func, lp).or_else(|| match_cond_reduce_on(func, lp)) {
        // The index lane is an int lane.
        if !index_int(&r.term, r.ty == dense::TY_I64) {
            return None;
        }
        if !r.stores.is_empty() {
            // As a store loop: every read before the first store, one
            // store offset, no read behind it (the fold's reads included).
            let body = lp.blocks.iter().copied().find(|&b| b != lp.header)?;
            let insts = &func.block(body).insts;
            let first_store = insts.iter().position(|i| matches!(i, MirInst::StoreIndex { .. }))?;
            if insts[first_store..].iter().any(|i| matches!(i, MirInst::Index { .. })) {
                return None;
            }
            let at = r.stores[0].index_off;
            if r.stores.iter().any(|st| st.index_off != at || !loads_not_behind(&st.value, at)) || !loads_not_behind(&r.term, at) {
                return None;
            }
            if r.stores.iter().any(|st| !index_int(&st.value, st.ty == dense::TY_I64)) {
                return None;
            }
        }
        Plan {
            iv: r.iv,
            init: r.iv_init,
            n: r.n,
            shape: Shape::Reduce {
                acc: r.acc,
                ty: r.ty,
                fold: r.fold,
                term: r.term,
                stores: r.stores.into_iter().map(|st| (st.array, st.index_off, st.ty, st.value)).collect(),
            },
            bounds: Bounds::new(),
        }
    } else if let Some(p) = match_push_on(func, lp) {
        if !index_int(&p.value, p.ty == dense::TY_I64) {
            return None;
        }
        Plan { iv: p.iv, init: p.init, n: p.n, shape: Shape::Push { acc: p.acc, ty: p.ty, value: p.value }, bounds: p.bounds }
    } else {
        let s = match_store_on(func, lp).or_else(|| match_if_store_on(func, lp))?;
        let insts: Vec<&MirInst> = s.body.iter().flat_map(|&b| &func.block(b).insts).collect();
        // Every read before the first store, one store offset, no read
        // behind it.
        let first_store = insts.iter().position(|i| matches!(i, MirInst::StoreIndex { .. }))?;
        if insts[first_store..].iter().any(|i| matches!(i, MirInst::Index { .. })) {
            return None;
        }
        let at = s.stores[0].index_off;
        if s.stores.iter().any(|st| st.index_off != at || !loads_not_behind(&st.value, at)) {
            return None;
        }
        // The index lane is an int lane.
        if s.stores.iter().any(|st| !index_int(&st.value, st.ty == dense::TY_I64)) {
            return None;
        }
        Plan {
            iv: s.iv,
            init: s.init,
            n: s.n,
            shape: Shape::Store { stores: s.stores.into_iter().map(|st| (st.array, st.index_off, st.ty, st.value)).collect() },
            bounds: s.bounds,
        }
    };
    // Every value the vector loop reads must be placeable in front of it.
    let mut vals = vec![plan.n];
    match &plan.shape {
        Shape::Reduce { term, stores, .. } => {
            leaves(term, &mut vals)?;
            for (array, off, _, v) in stores {
                vals.push(*array);
                if let Off::V(o) = off {
                    vals.push(*o);
                }
                leaves(v, &mut vals)?;
            }
        }
        Shape::Store { stores } => {
            for (array, off, _, v) in stores {
                vals.push(*array);
                if let Off::V(o) = off {
                    vals.push(*o);
                }
                leaves(v, &mut vals)?;
            }
        }
        Shape::Push { value, .. } => leaves(value, &mut vals)?,
    }
    vals.extend(plan.bounds.iter().map(|b| b.0));
    vals.iter().all(|&v| placeable(func, lp, v)).then_some(plan)
}

/// Every index lane of `op` is read as an int (`int_lane`: `op` itself
/// is), so a float tree takes the index only through a cast.
fn index_int(op: &VOp, int_lane: bool) -> bool {
    match op {
        VOp::Iota => int_lane,
        VOp::Splat { .. } | VOp::Load { .. } => true,
        VOp::Bin { kind, lhs, rhs } => {
            let float = matches!(*kind, simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64)
                || (simd::FCMP..simd::FCMP + 6).contains(kind);
            index_int(lhs, !float) && index_int(rhs, !float)
        }
        VOp::Unary { kind, src } => index_int(src, matches!(*kind, simd::INEG | simd::I2F)),
        VOp::Select { mask, then, els } => index_int(mask, true) && index_int(then, int_lane) && index_int(els, int_lane),
        VOp::Fma { ty, a, b, c } => {
            let int = *ty == dense::TY_I64;
            index_int(a, int) && index_int(b, int) && index_int(c, int)
        }
    }
}

/// Every load of `op` reads at or ahead of a store at offset `at`: with a
/// constant store offset, every load is constant and `>= at`; with a value
/// offset, every load uses that same value.
fn loads_not_behind(op: &VOp, at: Off) -> bool {
    match op {
        VOp::Load { off, .. } => match (*off, at) {
            (Off::K(k), Off::K(s)) => k >= s,
            (Off::V(v), Off::V(s)) => v == s,
            _ => false,
        },
        VOp::Splat { .. } | VOp::Iota => true,
        VOp::Bin { lhs, rhs, .. } => loads_not_behind(lhs, at) && loads_not_behind(rhs, at),
        VOp::Unary { src, .. } => loads_not_behind(src, at),
        VOp::Select { mask, then, els } => loads_not_behind(mask, at) && loads_not_behind(then, at) && loads_not_behind(els, at),
        VOp::Fma { a, b, c, .. } => loads_not_behind(a, at) && loads_not_behind(b, at) && loads_not_behind(c, at),
    }
}

/// The values `op` reads; `None` for a shape the vector loop lacks (a
/// load offset past the body word's reach).
fn leaves(op: &VOp, out: &mut Vec<ValueId>) -> Option<()> {
    match op {
        VOp::Splat { v, .. } => out.push(*v),
        VOp::Iota => {}
        VOp::Load { array, off, .. } => {
            match *off {
                Off::K(k) if !(-127..=127).contains(&k) => return None,
                Off::K(_) => {}
                Off::V(v) => out.push(v),
            }
            out.push(*array);
        }
        VOp::Bin { lhs, rhs, .. } => {
            leaves(lhs, out)?;
            leaves(rhs, out)?;
        }
        VOp::Unary { src, .. } => leaves(src, out)?,
        VOp::Select { mask, then, els } => {
            leaves(mask, out)?;
            leaves(then, out)?;
            leaves(els, out)?;
        }
        VOp::Fma { a, b, c, .. } => {
            leaves(a, out)?;
            leaves(b, out)?;
            leaves(c, out)?;
        }
    }
    Some(())
}

fn def_in<'a>(func: &'a MirFunc, lp: &LoopInfo, v: ValueId) -> Option<&'a MirInst> {
    lp.blocks.iter().flat_map(|&b| func.block(b).insts.iter()).find(|i| i.dest() == v)
}

/// `v` is defined outside the loop, or in it from such values by ops that
/// can be computed again in front of it (`vectorize::is_invariant`'s).
fn placeable(func: &MirFunc, lp: &LoopInfo, v: ValueId) -> bool {
    match def_in(func, lp, v) {
        None => true,
        Some(MirInst::Const { .. }) => true,
        Some(MirInst::ArrayLen { array, .. }) => placeable(func, lp, *array),
        Some(MirInst::Bin { lhs, rhs, .. }) => placeable(func, lp, *lhs) && placeable(func, lp, *rhs),
        Some(MirInst::Unary { src, .. }) => placeable(func, lp, *src),
        Some(_) => false,
    }
}

struct Place<'a, 'f> {
    b: Builder<'f>,
    lp: &'a LoopInfo,
    at: BlockId,
    done: HashMap<ValueId, ValueId>,
    /// One constant per value, so the same stream offset is one value
    /// (one guard, one load of a node the body reads twice).
    konsts: HashMap<i64, ValueId>,
}

impl Place<'_, '_> {
    /// `v` computed in front of the loop, in block `at`.
    fn value(&mut self, v: ValueId) -> ValueId {
        if let Some(&w) = self.done.get(&v) {
            return w;
        }
        let Some(inst) = def_in(self.b.func, self.lp, v).cloned() else {
            return v;
        };
        let mut inst = inst;
        let ops = inst.operands();
        let mapped: HashMap<ValueId, ValueId> = ops.iter().map(|&o| (o, self.value(o))).collect();
        inst.rewrite_values(|x| mapped.get(&x).copied().unwrap_or(x));
        let dest = self.b.value(self.b.func.ty(v));
        *inst.dest_mut() = dest;
        self.b.push(self.at, inst);
        self.done.insert(v, dest);
        dest
    }

    fn konst(&mut self, k: i64) -> ValueId {
        if let Some(&v) = self.konsts.get(&k) {
            return v;
        }
        let v = self.b.konst(self.at, MirConst::I64(k));
        self.konsts.insert(k, v);
        v
    }

    fn off(&mut self, off: Off) -> ValueId {
        match off {
            Off::K(k) => self.konst(k),
            Off::V(v) => self.value(v),
        }
    }

    fn cmp(&mut self, op: MirCmpOp, lhs: ValueId, rhs: ValueId) -> ValueId {
        let dest = self.b.value(MirTy::Bool);
        self.b.push(self.at, MirInst::Cmp { dest, op, ty: MirTy::I64, lhs, rhs })
    }

    /// A heap reference's word, to compare identities.
    fn word(&mut self, v: ValueId) -> ValueId {
        let dest = self.b.value(MirTy::I64);
        self.b.push(self.at, MirInst::Cast { dest, kind: MirCastKind::Word, to: MirTy::I64, src: v })
    }

    fn bin(&mut self, op: MirBinOp, ty: MirTy, lhs: ValueId, rhs: ValueId) -> ValueId {
        let dest = self.b.value(ty);
        self.b.push(self.at, MirInst::Bin { dest, op, ty, lhs, rhs })
    }

    /// The tree with its values placed and its offsets as constants.
    fn expr(&mut self, op: &VOp) -> VecExpr {
        match op {
            VOp::Splat { v, ty } => VecExpr::Splat { v: self.value(*v), ty: *ty },
            VOp::Iota => VecExpr::Index,
            VOp::Load { array, ty, off } => VecExpr::Load { array: self.value(*array), off: self.off(*off), ty: *ty },
            VOp::Bin { kind, lhs, rhs } => VecExpr::Bin { kind: *kind, lhs: Box::new(self.expr(lhs)), rhs: Box::new(self.expr(rhs)) },
            // A cast of an invariant is cast once, in front of the loop.
            VOp::Unary { kind: kind @ (simd::I2F | simd::F2I | simd::ROUND32), src } if matches!(src.as_ref(), VOp::Splat { .. }) => {
                let VOp::Splat { v, .. } = src.as_ref() else { unreachable!() };
                let v = self.value(*v);
                let (cast, to, ty) = match *kind {
                    simd::I2F => (MirCastKind::IntToFloat, MirTy::F64, dense::TY_F64),
                    simd::F2I => (MirCastKind::FloatToInt, MirTy::I64, dense::TY_I64),
                    _ => (MirCastKind::RoundF32, MirTy::F64, dense::TY_F64),
                };
                let dest = self.b.value(to);
                self.b.push(self.at, MirInst::Cast { dest, kind: cast, to, src: v });
                VecExpr::Splat { v: dest, ty }
            }
            VOp::Unary { kind, src } => VecExpr::Unary { kind: *kind, src: Box::new(self.expr(src)) },
            VOp::Select { mask, then, els } => VecExpr::Select {
                mask: Box::new(self.expr(mask)),
                then: Box::new(self.expr(then)),
                els: Box::new(self.expr(els)),
            },
            VOp::Fma { ty, a, b, c } => VecExpr::Fma {
                ty: *ty,
                a: Box::new(self.expr(a)),
                b: Box::new(self.expr(b)),
                c: Box::new(self.expr(c)),
            },
        }
    }
}

/// The streams a tree reads: `(array, offset)`.
fn streams(op: &VecExpr, out: &mut Vec<(ValueId, ValueId)>) {
    match op {
        VecExpr::Load { array, off, .. } => out.push((*array, *off)),
        VecExpr::Splat { .. } | VecExpr::Index => {}
        VecExpr::Bin { lhs, rhs, .. } => {
            streams(lhs, out);
            streams(rhs, out);
        }
        VecExpr::Unary { src, .. } => streams(src, out),
        VecExpr::Select { mask, then, els } => {
            streams(mask, out);
            streams(then, out);
            streams(els, out);
        }
        VecExpr::Fma { a, b, c, .. } => {
            streams(a, out);
            streams(b, out);
            streams(c, out);
        }
    }
}

fn apply(func: &mut MirFunc, lp: &LoopInfo, plan: Plan) -> Vec<BlockId> {
    let h = lp.header;
    let trap_loc = trap_loc(func, lp, plan.iv);
    let outside: Vec<BlockId> = func.preds_of(h).into_iter().filter(|p| !lp.blocks.contains(p)).collect();
    let phis: Vec<(ValueId, MirTy, PhiArgs)> = func
        .block(h)
        .insts
        .iter()
        .filter_map(|i| match i {
            MirInst::Phi { dest, ty, args } => Some((*dest, *ty, args.clone())),
            _ => None,
        })
        .collect();

    let mut b = Builder { func };
    let (pre, fast, skip, join) = (b.block(), b.block(), b.block(), b.block());
    for &o in &outside {
        retarget(b.func, o, h, pre);
    }
    let mut init = HashMap::default();
    for (p, ty, args) in &phis {
        let ins: PhiArgs = args.iter().copied().filter(|(from, _)| outside.contains(from)).collect();
        let v = if let [(_, v)] = ins[..] {
            v
        } else {
            let dest = b.value(*ty);
            b.push(pre, MirInst::Phi { dest, ty: *ty, args: ins })
        };
        init.insert(*p, v);
    }
    let i0 = init.get(&plan.iv).copied().unwrap_or(plan.init);
    let mut at = Place { b, lp, at: pre, done: HashMap::default(), konsts: HashMap::default() };
    let n = at.value(plan.n);
    let kind = match &plan.shape {
        Shape::Reduce { acc, ty, fold, term, stores } => VecLoopKind::Reduce {
            init: init[acc],
            ty: *ty,
            fold: *fold,
            term: at.expr(term),
            stores: stores
                .iter()
                .map(|(array, off, ty, value)| (at.value(*array), at.off(*off), *ty, at.expr(value)))
                .collect(),
        },
        Shape::Store { stores } => VecLoopKind::Store {
            stores: stores
                .iter()
                .map(|(array, off, ty, value)| (at.value(*array), at.off(*off), *ty, at.expr(value)))
                .collect(),
        },
        Shape::Push { acc, ty, value } => VecLoopKind::Push { out: init[acc], ty: *ty, value: at.expr(value) },
    };
    // `i0 < n`, and each stream's lanes `i0 + k .. n + k` in its array.
    let mut ok = at.cmp(MirCmpOp::Lt, i0, n);
    let mut reads = Vec::new();
    match &kind {
        VecLoopKind::Reduce { term, stores, .. } => {
            streams(term, &mut reads);
            for (array, off, _, value) in stores {
                reads.push((*array, *off));
                streams(value, &mut reads);
            }
        }
        VecLoopKind::Store { stores } => {
            for (array, off, _, value) in stores {
                reads.push((*array, *off));
                streams(value, &mut reads);
            }
        }
        VecLoopKind::Push { value, .. } => streams(value, &mut reads),
    }
    // Each invariant an arm's range rests on, in its range.
    for &(v, lo, hi) in &plan.bounds {
        let v = at.value(v);
        let (lo, hi) = (at.konst(lo), at.konst(hi));
        let ge = at.cmp(MirCmpOp::Ge, v, lo);
        let le = at.cmp(MirCmpOp::Le, v, hi);
        let both = at.bin(MirBinOp::BitAnd, MirTy::Bool, ge, le);
        ok = at.bin(MirBinOp::BitAnd, MirTy::Bool, ok, both);
    }
    let mut seen = HashSet::default();
    reads.retain(|r| seen.insert(*r));
    // One length per array; the bound's own when it is one (`i < a.len()`).
    let mut lens: HashMap<ValueId, ValueId> = HashMap::default();
    if let Some(MirInst::ArrayLen { array, .. }) = at.b.func.blocks.iter().flat_map(|b| &b.insts).find(|i| i.dest() == n) {
        lens.insert(*array, n);
    }
    // A push grows its array: it is none the loop reads, and not the
    // bound's (`i < out.len()` would never end).
    if let VecLoopKind::Push { out, .. } = &kind {
        let out = *out;
        let mut others: Vec<ValueId> = reads.iter().map(|&(a, _)| a).chain(lens.keys().copied()).collect();
        others.sort();
        others.dedup();
        let w = at.word(out);
        for a in others {
            let wa = at.word(a);
            let ne = at.b.value(MirTy::Bool);
            at.b.push(pre, MirInst::Cmp { dest: ne, op: MirCmpOp::Ne, ty: MirTy::I64, lhs: w, rhs: wa });
            ok = at.bin(MirBinOp::BitAnd, MirTy::Bool, ok, ne);
        }
    }
    // A value offset `o` needs `0 <= o <= len` before `len - o` can be
    // computed without overflowing: those compares go in `pre`, the
    // subtraction and its compare in a second guard block `pre2`.
    let mut later: Vec<(ValueId, ValueId)> = Vec::new();
    for (array, off) in reads {
        let len = match lens.get(&array) {
            Some(&len) => len,
            None => {
                let dest = at.b.value(MirTy::I64);
                let len = at.b.push(pre, MirInst::ArrayLen { dest, array });
                lens.insert(array, len);
                len
            }
        };
        match at.b.func.const_i64(off) {
            Some(k) => {
                let lo = at.konst(-k);
                let from_ok = at.cmp(MirCmpOp::Ge, i0, lo);
                let hi = at.bin(MirBinOp::Sub, MirTy::I64, len, off);
                let to_ok = at.cmp(MirCmpOp::Le, n, hi);
                let both = at.bin(MirBinOp::BitAnd, MirTy::Bool, from_ok, to_ok);
                ok = at.bin(MirBinOp::BitAnd, MirTy::Bool, ok, both);
            }
            None => {
                let zero = at.konst(0);
                let i0_ok = at.cmp(MirCmpOp::Ge, i0, zero);
                let off_lo = at.cmp(MirCmpOp::Ge, off, zero);
                let off_hi = at.cmp(MirCmpOp::Le, off, len);
                let a = at.bin(MirBinOp::BitAnd, MirTy::Bool, i0_ok, off_lo);
                let b = at.bin(MirBinOp::BitAnd, MirTy::Bool, a, off_hi);
                ok = at.bin(MirBinOp::BitAnd, MirTy::Bool, ok, b);
                later.push((len, off));
            }
        }
    }
    let Place { mut b, .. } = at;
    let pre2 = if later.is_empty() {
        b.func.block_mut(pre).term = Some(Terminator::Br { cond: ok, taken: fast, not_taken: skip });
        None
    } else {
        let pre2 = b.block();
        b.func.block_mut(pre).term = Some(Terminator::Br { cond: ok, taken: pre2, not_taken: skip });
        let mut ok2 = None;
        for (len, off) in later {
            let hi = b.value(MirTy::I64);
            b.push(pre2, MirInst::Bin { dest: hi, op: MirBinOp::Sub, ty: MirTy::I64, lhs: len, rhs: off });
            let to_ok = b.value(MirTy::Bool);
            b.push(pre2, MirInst::Cmp { dest: to_ok, op: MirCmpOp::Le, ty: MirTy::I64, lhs: n, rhs: hi });
            ok2 = Some(match ok2 {
                None => to_ok,
                Some(prev) => {
                    let both = b.value(MirTy::Bool);
                    b.push(pre2, MirInst::Bin { dest: both, op: MirBinOp::BitAnd, ty: MirTy::Bool, lhs: prev, rhs: to_ok })
                }
            });
        }
        let cond = ok2.expect("a value offset");
        b.func.block_mut(pre2).term = Some(Terminator::Br { cond, taken: fast, not_taken: skip });
        Some(pre2)
    };
    b.func.block_mut(skip).term = Some(Terminator::Jump { dest: join });

    // F: every lane; `VLoop` cuts its last block at `n` (archive 6.16).
    let end = n;
    let acc = match &plan.shape {
        Shape::Reduce { acc, .. } | Shape::Push { acc, .. } => Some(*acc),
        Shape::Store { .. } => None,
    };
    let dest = b.value(acc.map_or(MirTy::I64, |a| b.func.ty(a)));
    let pos = kind.uses_index().then(|| b.value(MirTy::I64));
    // A lane that would trap stops the lanes there: the scalar loop runs it
    // and traps at the op that does, in its own frame (#2860).
    let stop = b.value(MirTy::I64);
    b.push(fast, MirInst::VecLoop { dest, pos, stop: Some(stop), from: i0, to: end, kind });
    if let Some(loc) = trap_loc {
        b.func.value_locs.insert(dest, loc);
    }
    b.func.block_mut(fast).term = Some(Terminator::Jump { dest: join });

    // J: where the scalar loop picks up.
    let iv = b.value(MirTy::I64);
    b.push(join, MirInst::Phi { dest: iv, ty: MirTy::I64, args: vec![(skip, i0), (fast, stop)] });
    let acc_in = acc.map(|a| {
        let ty = b.func.ty(a);
        let v = b.value(ty);
        b.push(join, MirInst::Phi { dest: v, ty, args: vec![(skip, init[&a]), (fast, dest)] })
    });
    b.func.block_mut(join).term = Some(Terminator::Jump { dest: h });
    for inst in &mut b.func.block_mut(h).insts {
        if let MirInst::Phi { dest: p, args, .. } = inst {
            let entry = if *p == plan.iv {
                iv
            } else if Some(*p) == acc {
                acc_in.expect("an accumulator")
            } else {
                init[p]
            };
            args.retain(|(from, _)| !outside.contains(from));
            args.push((join, entry));
        }
    }
    let mut run = vec![pre];
    run.extend(pre2);
    run.extend([fast, skip, join]);
    run
}

/// Where the loop reports a runtime error of its own (the lanes' traps
/// stop it, `MirInst::VecLoop::stop`), and where a `VecLoop` without
/// `stop` reports a lane that traps: the location of the loop
/// body's outermost op that can trap, the one whose span holds the most of
/// the others' (the first such in body order). That is the op the scalar
/// loop traps at when it is the only one that can, or when the others are
/// its operands (`100 / (i - k)`, #2539). The induction step is the loop's
/// own. `None` when no such op has a location.
fn trap_loc(func: &MirFunc, lp: &LoopInfo, iv: ValueId) -> Option<common::DebugLoc> {
    let step: Vec<ValueId> = func
        .block(lp.header)
        .insts
        .iter()
        .find_map(|i| match i {
            MirInst::Phi { dest, args, .. } if *dest == iv => Some(args.iter().filter(|(from, _)| lp.blocks.contains(from)).map(|&(_, v)| v).collect()),
            _ => None,
        })
        .unwrap_or_default();
    let locs: Vec<common::DebugLoc> = (0..func.blocks.len())
        .map(|k| BlockId(k as u32))
        .filter(|b| lp.blocks.contains(b))
        .flat_map(|b| &func.block(b).insts)
        .filter(|i| may_trap(func, i) && !step.contains(&i.dest()))
        .map(|i| func.op_loc(i.dest()))
        .filter(|l| l.is_known())
        .collect();
    let holds = |outer: &common::DebugLoc, inner: &common::DebugLoc| {
        outer.file == inner.file && outer.start_byte <= inner.start_byte && inner.end_byte <= outer.end_byte
    };
    let mut best: Option<(usize, common::DebugLoc)> = None;
    for l in &locs {
        let held = locs.iter().filter(|o| holds(l, o)).count();
        if best.is_none_or(|(n, _)| held > n) {
            best = Some((held, *l));
        }
    }
    best.map(|(_, l)| l)
}
