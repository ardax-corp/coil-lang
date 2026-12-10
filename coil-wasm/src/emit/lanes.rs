//! Vector loops (`VecLoop`) compiled in place, as native code runs them
//! (`coil-native`'s `native_reduce`, `native_store` and `native_push`,
//! `docs/internals/native.md`): a guard shows every element the loop reads
//! or writes in its array's view, then one lane at a time computes every
//! value of lane `p` first, then folds and stores. A trap in lane `p` (an
//! int overflow, a division by zero) leaves lane `p` untouched and runs the
//! rest, from `p` with the fold so far, on the runtime's lane code
//! (`coil_native_vector`), which raises it. An access the guard cannot show
//! in place runs the whole op there.
//!
//! Arrays the loop only reads and writes `float` lanes of may hold `f32`s:
//! one loop per mix of word and `f32` storage, as native code takes them.

use std::collections::{HashMap, HashSet};

use common::{dense, simd};
use compiler::native_mir::{MirFunc, MirInst, ValueId, VecExpr, VecLoopKind};

use super::{Lower, VIEW_LOAD, VIEW_SINGLES, VIEW_STORE, lay};
use crate::enc;

/// `i64.div_s`.
const I64_DIV_S: u8 = 0x7f;
/// `i64.lt_s` of a value against zero is its sign.
const IF_I32: u8 = 0x7f;

/// Most `float` arrays a loop tries each mix of word and `f32` storage for
/// (`2^n - 1` loops past the all-words one); past it only all of them.
const MAX_SINGLES_SPLIT: usize = 3;

/// Bounds and offsets a guard takes: in `-2^40 ..= 2^40`, so no sum of two
/// overflows.
const SPAN: i64 = 1 << 40;

/// One loop's view of its lanes.
struct Lanes {
    /// The lane, an `i64` local.
    p: u32,
    /// The `i32` address of element `0 + off` of each `(array, off)` read
    /// or stored, in the layout the loop runs.
    bases: HashMap<(ValueId, ValueId), u32>,
    /// The arrays read and stored as `f32`s in this layout.
    singles: HashSet<ValueId>,
    /// The `br` depth of the trap exit from the loop's body.
    trap: u32,
}

/// What a loop does with each lane.
enum Shape<'k> {
    Reduce { init: ValueId, float: bool, fold: u8, term: &'k VecExpr, stores: &'k [(ValueId, ValueId, u8, VecExpr)] },
    Store { stores: &'k [(ValueId, ValueId, u8, VecExpr)] },
    Push { out: ValueId, value: &'k VecExpr },
}

impl Shape<'_> {
    fn stores(&self) -> &[(ValueId, ValueId, u8, VecExpr)] {
        match self {
            Self::Reduce { stores, .. } | Self::Store { stores } => stores,
            Self::Push { .. } => &[],
        }
    }

    /// Every lane expression: the stores' values, then the term or the
    /// pushed value.
    fn exprs(&self) -> Vec<&VecExpr> {
        let mut out: Vec<&VecExpr> = self.stores().iter().map(|s| &s.3).collect();
        match self {
            Self::Reduce { term, .. } => out.push(term),
            Self::Push { value, .. } => out.push(value),
            Self::Store { .. } => {}
        }
        out
    }
}

/// Whether `e`'s lanes run in place: number lanes of the ops native code
/// runs per lane.
fn native(e: &VecExpr, depth: u32) -> bool {
    if depth > 32 {
        return false;
    }
    match e {
        VecExpr::Splat { ty, .. } => matches!(*ty, dense::TY_I64 | dense::TY_F64),
        VecExpr::Index => true,
        VecExpr::Load { ty, .. } => matches!(*ty, dense::TY_I64 | dense::TY_F64),
        VecExpr::Bin { kind, lhs, rhs } => {
            let known = matches!(
                *kind,
                simd::IADD64 | simd::ISUB64 | simd::IMUL64 | simd::IDIV64 | simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 | simd::IAND64 | simd::IOR64 | simd::IXOR64
            ) || (simd::ICMP..simd::ICMP + 6).contains(kind)
                || (simd::FCMP..simd::FCMP + 6).contains(kind);
            known && native(lhs, depth + 1) && native(rhs, depth + 1)
        }
        VecExpr::Unary { kind, src } => matches!(*kind, simd::INEG | simd::FNEG | simd::I2F | simd::F2I | simd::ROUND32) && native(src, depth + 1),
        VecExpr::Select { mask, then, els } => native(mask, depth + 1) && native(then, depth + 1) && native(els, depth + 1),
        VecExpr::Fma { ty, a, b, c } => matches!(*ty, dense::TY_I64 | dense::TY_F64) && native(a, depth + 1) && native(b, depth + 1) && native(c, depth + 1),
    }
}

/// Each `(array, off, lane type)` `e` loads.
fn loads(e: &VecExpr, out: &mut Vec<(ValueId, ValueId, u8)>) {
    match e {
        VecExpr::Splat { .. } | VecExpr::Index => {}
        VecExpr::Load { array, off, ty } => out.push((*array, *off, *ty)),
        VecExpr::Bin { lhs, rhs, .. } => {
            loads(lhs, out);
            loads(rhs, out);
        }
        VecExpr::Unary { src, .. } => loads(src, out),
        VecExpr::Select { mask, then, els } => {
            loads(mask, out);
            loads(then, out);
            loads(els, out);
        }
        VecExpr::Fma { a, b, c, .. } => {
            loads(a, out);
            loads(b, out);
            loads(c, out);
        }
    }
}

/// Whether `e` differs from lane to lane.
fn varies(e: &VecExpr) -> bool {
    match e {
        VecExpr::Splat { .. } => false,
        VecExpr::Index | VecExpr::Load { .. } => true,
        VecExpr::Bin { lhs, rhs, .. } => varies(lhs) || varies(rhs),
        VecExpr::Unary { src, .. } => varies(src),
        VecExpr::Select { mask, then, els } => varies(mask) || varies(then) || varies(els),
        VecExpr::Fma { a, b, c, .. } => varies(a) || varies(b) || varies(c),
    }
}

fn value_used(f: &MirFunc, v: ValueId) -> bool {
    f.blocks.iter().any(|b| b.insts.iter().any(|i| i.operands().contains(&v)) || b.term.as_ref().is_some_and(|t| t.uses().any(|u| u == v) || t.binds().contains(&v)))
}

/// The arrays to try as `f32`s: those the loop loads and stores only
/// `float` lanes of; each nonempty subset, largest first (past
/// [`MAX_SINGLES_SPLIT`] only all of them).
fn singles_layouts(shape: &Shape) -> Vec<HashSet<ValueId>> {
    let mut tys = Vec::new();
    for e in shape.exprs() {
        let mut l = Vec::new();
        loads(e, &mut l);
        tys.extend(l.into_iter().map(|(a, _, t)| (a, t)));
    }
    for (array, _, ty, _) in shape.stores() {
        tys.push((*array, *ty));
    }
    let float: HashSet<ValueId> = tys.iter().filter(|(_, t)| *t == dense::TY_F64).map(|(a, _)| *a).collect();
    let int: HashSet<ValueId> = tys.iter().filter(|(_, t)| *t != dense::TY_F64).map(|(a, _)| *a).collect();
    let mut all: Vec<ValueId> = float.difference(&int).copied().collect();
    all.sort_unstable();
    if all.is_empty() {
        return Vec::new();
    }
    if all.len() > MAX_SINGLES_SPLIT {
        return vec![all.into_iter().collect()];
    }
    let mut out: Vec<HashSet<ValueId>> = (1u32..1 << all.len()).map(|m| all.iter().enumerate().filter(|(i, _)| m & (1 << i) != 0).map(|(_, a)| *a).collect()).collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

/// Whether int fold `fold` has the same result in any order: each lane of
/// a vector keeps its own, folded into the scalar one at the end of a run.
/// A min or max needs an order only between ties, which are one value on
/// ints. An add's lanes stay exact under [`vector_run`]'s bounds.
fn lanewise(fold: u8) -> bool {
    matches!(fold, simd::REDUCE_ADD | simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR) || (simd::REDUCE_TAKE + dense::CMP_LT..=simd::REDUCE_TAKE + dense::CMP_GE).contains(&fold)
}

/// Whether `e` runs on `i64x2` / `f64x2` vectors: no op SIMD128 lacks for
/// 64-bit lanes (a multiply or a division of ints, a conversion), and of
/// the ops that trap only an int add, subtract or negation, whose
/// overflow a vector shows.
fn vectorizes(e: &VecExpr) -> bool {
    match e {
        VecExpr::Splat { .. } | VecExpr::Index | VecExpr::Load { .. } => true,
        VecExpr::Bin { kind, lhs, rhs } => {
            let ok = matches!(*kind, simd::IADD64 | simd::ISUB64 | simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 | simd::IAND64 | simd::IOR64 | simd::IXOR64)
                || (simd::ICMP..simd::ICMP + 6).contains(kind)
                || (simd::FCMP..simd::FCMP + 6).contains(kind);
            ok && vectorizes(lhs) && vectorizes(rhs)
        }
        VecExpr::Unary { kind, src } => matches!(*kind, simd::INEG | simd::FNEG | simd::ROUND32) && vectorizes(src),
        VecExpr::Select { mask, then, els } => vectorizes(mask) && vectorizes(then) && vectorizes(els),
        VecExpr::Fma { ty, a, b, c } => *ty == dense::TY_F64 && vectorizes(a) && vectorizes(b) && vectorizes(c),
    }
}

/// Most pairs a run of an int add folds before its lanes go into the
/// scalar fold: with every term in `-2^52 ..= 2^52` and the fold in
/// `-2^61 ..= 2^61` at the start, no partial sum of any order passes
/// `2^62`, so the lanes' sum is the one lane by lane, and neither
/// overflows.
const ADD_PAIRS: i32 = 256;
/// Terms an add's run takes: in `-2^52 ..= 2^52`.
const ADD_TERM: i64 = 1 << 52;
/// A fold an add's run starts from: in `-2^61 ..= 2^61`.
const ADD_ROOM: i64 = 1 << 61;

/// The arrays `kind` reads or stores elements of in place.
pub(super) fn arrays(kind: &VecLoopKind, out: &mut Vec<ValueId>) {
    let mut l = Vec::new();
    match kind {
        VecLoopKind::Reduce { term, stores, .. } => {
            loads(term, &mut l);
            for (array, _, _, value) in stores {
                loads(value, &mut l);
                out.push(*array);
            }
        }
        VecLoopKind::Store { stores } => {
            for (array, _, _, value) in stores {
                loads(value, &mut l);
                out.push(*array);
            }
        }
        VecLoopKind::Push { value, .. } => loads(value, &mut l),
    }
    out.extend(l.into_iter().map(|(a, _, _)| a));
}

impl Lower<'_> {
    /// `inst` as a loop in place when it is a `VecLoop` the lanes of which
    /// run here; `false`: nothing emitted (the runtime runs it).
    pub(super) fn vec_loop(&mut self, inst: &MirInst, site: u64) -> Result<bool, String> {
        let MirInst::VecLoop { pos, from, to, kind, .. } = inst else {
            return Ok(false);
        };
        let f = self.f;
        if pos.is_some_and(|p| value_used(f, p)) {
            return Ok(false);
        }
        let shape = match kind {
            VecLoopKind::Reduce { init, ty, fold, term, stores } => {
                let float = match *ty {
                    dense::TY_I64 => false,
                    dense::TY_F64 => true,
                    _ => return Ok(false),
                };
                let fold_ok = match *fold {
                    simd::REDUCE_ADD | simd::REDUCE_MUL => true,
                    simd::REDUCE_ADD32 | simd::REDUCE_MUL32 => float,
                    simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => !float,
                    k => (simd::REDUCE_TAKE..simd::REDUCE_TAKE + 6).contains(&k),
                };
                if !fold_ok {
                    return Ok(false);
                }
                Shape::Reduce { init: *init, float, fold: *fold, term, stores }
            }
            VecLoopKind::Store { stores } if !stores.is_empty() => Shape::Store { stores },
            // The same value each lane: MIR fills that in one host call.
            VecLoopKind::Push { out, ty, value } if matches!(*ty, dense::TY_I64 | dense::TY_F64) && varies(value) => Shape::Push { out: *out, value },
            _ => return Ok(false),
        };
        // Numbers over numbers: no store changes a count.
        if !shape.stores().iter().all(|s| matches!(s.2, dense::TY_I64 | dense::TY_F64)) || !shape.exprs().iter().all(|e| native(e, 0)) {
            return Ok(false);
        }
        // Every element read or stored: `(array, off, store)`.
        let mut refs: Vec<(ValueId, ValueId, bool)> = Vec::new();
        for e in shape.exprs() {
            let mut l = Vec::new();
            loads(e, &mut l);
            refs.extend(l.into_iter().map(|(a, o, _)| (a, o, false)));
        }
        refs.extend(shape.stores().iter().map(|s| (s.0, s.1, true)));
        refs.dedup();
        if let Shape::Push { out, .. } = shape
            && refs.iter().any(|r| r.0 == out)
        {
            return Ok(false);
        }
        let mut arrays: Vec<(ValueId, bool)> = Vec::new();
        for &(a, _, s) in &refs {
            match arrays.iter_mut().find(|x| x.0 == a) {
                Some(x) => x.1 |= s,
                None => arrays.push((a, s)),
            }
        }
        // Singles are tried for a reduce only when it stores nothing.
        let layouts = match &shape {
            Shape::Reduce { stores, .. } if !stores.is_empty() => Vec::new(),
            _ => singles_layouts(&shape),
        };

        // Pairs of lanes on SIMD128 vectors: stores, and folds whose int
        // result is the same in any order.
        let vector = match &shape {
            Shape::Store { .. } => true,
            Shape::Reduce { float: false, fold, .. } => lanewise(*fold),
            _ => false,
        } && shape.exprs().iter().all(|e| vectorizes(e));
        let (lo, hi) = (self.l(*from), self.l(*to));
        let p = self.local(enc::I64);
        let float = matches!(shape, Shape::Reduce { float: true, .. });
        let acc = self.local(if float { enc::F64 } else { enc::I64 });
        // Push: `out`'s address, element pointer, length and capacity.
        let push = matches!(shape, Shape::Push { .. }).then(|| [self.local(enc::I32), self.local(enc::I32), self.local(enc::I32), self.local(enc::I32)]);
        // A push grows `out` first; that call may move other storage, so
        // the views come after it.
        self.c.local_get(lo).local_set(p);
        if let Shape::Reduce { init, .. } = shape {
            self.get(init);
            if float {
                self.c.raw(enc::F64_REINTERPRET_I64);
            }
            self.c.local_set(acc);
        }
        for &(a, store) in &arrays {
            self.take_view(a, store);
        }
        // block $out; block $rt
        self.c.block().block();
        if let (Shape::Push { out, .. }, Some([o, ..])) = (&shape, push) {
            self.push_guard(*out, o);
        }
        let mut layout_list = vec![HashSet::new()];
        layout_list.extend(layouts);
        for singles in layout_list {
            // block $next
            self.c.block();
            self.lanes_guard(&refs, &singles, lo, hi);
            self.c.i32_eqz().br_if(0);
            let mut bases = HashMap::new();
            for &(a, off, _) in &refs {
                if bases.contains_key(&(a, off)) {
                    continue;
                }
                let b = self.local(enc::I32);
                let view = self.views[&a];
                let shift = if singles.contains(&a) { 2 } else { 3 };
                self.c.local_get(view.ptr);
                self.get(off);
                self.c.raw(enc::I32_WRAP_I64).i32_const(shift).raw(enc::I32_SHL).i32_add().local_set(b);
                bases.insert((a, off), b);
            }
            if let (Shape::Push { out, .. }, Some([o, ptr, len, cap])) = (&shape, push) {
                let _ = out;
                let e = self.env;
                let l = |i: usize| e.layout[i];
                self.c.local_get(o).i32_load(l(lay::A_PTR_AT)).local_set(ptr);
                self.c.local_get(o).i32_load(l(lay::A_LEN_AT)).local_set(len);
                self.c.local_get(o).i32_load(l(lay::A_CAP_AT)).local_set(cap);
                self.c.local_get(o).i32_const(1).i32_store8(l(lay::A_REFS_AT));
            }
            // block $done; loop $l: the trap exit ($rt) is 3 out.
            self.c.block().loop_();
            self.c.local_get(p).local_get(hi).raw(enc::I64_GE_S).br_if(1);
            let lanes = Lanes { p, bases, singles, trap: 3 };
            if vector {
                // A run of pairs on vectors, then one lane on its own.
                self.vector_run(&shape, &lanes, acc, hi);
                self.c.local_get(p).local_get(hi).raw(enc::I64_GE_S).br_if(1);
            }
            self.lane_step(&shape, &lanes, acc, push, site);
            self.c.local_get(p).i64_const(1).raw(enc::I64_ADD).local_set(p);
            self.c.br(0).end().end();
            // Every lane ran: out past the runtime's lane code.
            self.native_exit(inst, &shape, acc, hi);
            // $next is 0, $rt 1, $out 2.
            self.c.br(2).end();
        }
        self.c.end();
        // $rt: the runtime's lane code from lane `p`, with the fold so far.
        self.lanes_on_runtime(inst, &shape, p, acc, site)?;
        self.c.end();
        Ok(true)
    }

    /// Push whether `out` is this heap's array of words, its address in
    /// `o`; branch to `$rt` (the enclosing block) when it is not.
    fn push_guard(&mut self, out: ValueId, o: u32) {
        let e = self.env;
        let l = |i: usize| e.layout[i];
        let a = self.l(out);
        let scratch = self.u3;
        self.c.local_get(a).i64_eqz().br_if(0);
        self.in_span(a, scratch);
        self.c.i32_eqz().br_if(0);
        self.c.local_get(a).raw(enc::I32_WRAP_I64).local_tee(o).i32_load8_u(l(lay::A_KIND_AT)).i32_const(l(lay::A_KIND) as i32).raw(enc::I32_NE).br_if(0);
        self.c.local_get(o).i32_load8_u(l(lay::A_DATA_AT)).i32_const(l(lay::A_WORDS_TAG) as i32).raw(enc::I32_NE).br_if(0);
    }

    /// Push whether every access `(array, off, store)` of every lane
    /// `lo .. hi` is in its array's view: `f32`s for `singles`, words
    /// otherwise (a store's view for a store).
    fn lanes_guard(&mut self, refs: &[(ValueId, ValueId, bool)], singles: &HashSet<ValueId>, lo: u32, hi: u32) {
        // In range: no sum below overflows.
        let in_span = |me: &mut Self, l: u32| {
            me.c.local_get(l).i64_const(SPAN).raw(enc::I64_ADD).i64_const(2 * SPAN).raw(enc::I64_LE_U);
        };
        in_span(self, lo);
        in_span(self, hi);
        self.c.raw(enc::I32_AND);
        for &(array, off, store) in refs {
            let view = self.views[&array];
            self.c.local_get(view.state);
            if singles.contains(&array) {
                self.c.i32_const(VIEW_SINGLES).raw(enc::I32_EQ);
            } else if store {
                self.c.i32_const(VIEW_STORE).raw(enc::I32_EQ);
            } else {
                self.c.i32_const(VIEW_LOAD).i32_sub().i32_const(VIEW_STORE - VIEW_LOAD).raw(enc::I32_LE_U);
            }
            self.c.raw(enc::I32_AND);
            let o = self.l(off);
            in_span(self, o);
            self.c.raw(enc::I32_AND);
            self.c.local_get(lo).local_get(o).raw(enc::I64_ADD).i64_const(0).raw(enc::I64_GE_S).raw(enc::I32_AND);
            self.c.local_get(hi).local_get(o).raw(enc::I64_ADD).local_get(view.len).raw(enc::I64_LE_S).raw(enc::I32_AND);
        }
    }

    /// One lane: every value, then the fold, then the stores (or the push).
    fn lane_step(&mut self, shape: &Shape, l: &Lanes, acc: u32, push: Option<[u32; 4]>, site: u64) {
        let mut values = Vec::new();
        for (array, _, ty, value) in shape.stores() {
            let (x, fl) = self.lane(value, l, l.trap);
            let want = *ty == dense::TY_F64;
            let x = self.coerced(x, fl, want || l.singles.contains(array));
            values.push(x);
        }
        let x = match shape {
            Shape::Reduce { term, float, .. } => {
                let (x, fl) = self.lane(term, l, l.trap);
                Some(self.coerced(x, fl, *float))
            }
            Shape::Push { value, .. } => {
                let (x, fl) = self.lane(value, l, l.trap);
                Some(self.coerced(x, fl, false))
            }
            Shape::Store { .. } => None,
        };
        // Into `f32`s: a value that is no single runs on the runtime (which
        // moves the array to words).
        for ((array, _, _, _), &v) in shape.stores().iter().zip(&values) {
            if l.singles.contains(array) {
                self.c.local_get(v).raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
                self.c.local_get(v).raw(enc::I64_REINTERPRET_F64).raw(enc::I64_NE).br_if(l.trap);
            }
        }
        match shape {
            Shape::Reduce { float, fold, .. } => {
                let x = x.expect("a term");
                self.fold_step(*fold, *float, acc, x, l.trap);
            }
            Shape::Push { .. } => {
                let x = x.expect("a pushed value");
                let [o, ptr, len, cap] = push.expect("a push's locals");
                self.push_lane(o, [ptr, len, cap], x, l, site);
            }
            Shape::Store { .. } => {}
        }
        for ((array, off, ty, _), v) in shape.stores().iter().zip(values) {
            let b = l.bases[&(*array, *off)];
            if l.singles.contains(array) {
                self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_add();
                self.c.local_get(v).raw(enc::F32_DEMOTE_F64).f32_store(0);
            } else {
                self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
                self.c.local_get(v);
                if *ty == dense::TY_F64 {
                    self.c.raw(enc::I64_REINTERPRET_F64);
                }
                self.c.i64_store(0);
            }
        }
    }

    /// From lane `l.p`, pairs of lanes on vectors while two are left
    /// below `hi` and none would trap; then the lanes' folds into `acc`.
    /// A pair that would trap (or store a value no single holds) is left
    /// untouched for the lane-by-lane loop, which takes it next.
    fn vector_run(&mut self, shape: &Shape, l: &Lanes, acc: u32, hi: u32) {
        let fold = match shape {
            Shape::Reduce { fold, .. } => Some(*fold),
            _ => None,
        };
        let add = fold == Some(simd::REDUCE_ADD);
        let bad = self.local(enc::I32);
        let vacc = fold.map(|_| self.local(enc::V128));
        let pairs = add.then(|| self.local(enc::I32));
        // block $skip
        self.c.block();
        self.c.local_get(hi).local_get(l.p).raw(enc::I64_SUB).i64_const(2).raw(enc::I64_LT_S).br_if(0);
        if add {
            // The fold in room for a run.
            self.c.local_get(acc).i64_const(ADD_ROOM).raw(enc::I64_ADD).i64_const(2 * ADD_ROOM).raw(enc::I64_GT_U).br_if(0);
        }
        if let (Some(fold), Some(v)) = (fold, vacc) {
            match fold {
                simd::REDUCE_ADD | simd::REDUCE_OR | simd::REDUCE_XOR => self.c.v128_i64x2(0, 0),
                simd::REDUCE_AND => self.c.v128_i64x2(-1, -1),
                _ => self.c.local_get(acc).simd(enc::simd::I64X2_SPLAT),
            };
            self.c.local_set(v);
        }
        if let Some(n) = pairs {
            self.c.i32_const(ADD_PAIRS).local_set(n);
        }
        // block $flush; loop $pairs
        self.c.block().loop_();
        self.c.local_get(hi).local_get(l.p).raw(enc::I64_SUB).i64_const(2).raw(enc::I64_LT_S).br_if(1);
        if let Some(n) = pairs {
            self.c.local_get(n).i32_eqz().br_if(1);
        }
        self.c.i32_const(0).local_set(bad);
        let mut values = Vec::new();
        for (array, _, _, value) in shape.stores() {
            let x = self.vlane(value, l, bad);
            if l.singles.contains(array) {
                // Exactly a single, each lane.
                self.c.local_get(x).simd(enc::simd::F32X4_DEMOTE_F64X2_ZERO).simd(enc::simd::F64X2_PROMOTE_LOW_F32X4);
                self.c.local_get(x).simd(enc::simd::I64X2_NE).simd(enc::simd::V128_ANY_TRUE);
                self.c.local_get(bad).raw(enc::I32_OR).local_set(bad);
            }
            values.push(x);
        }
        let term = match shape {
            Shape::Reduce { term, .. } => Some(self.vlane(term, l, bad)),
            _ => None,
        };
        if let (true, Some(t)) = (add, term) {
            // Every term in range.
            self.c.local_get(t).i64_const(ADD_TERM).simd(enc::simd::I64X2_SPLAT).simd(enc::simd::I64X2_ADD);
            self.c.i32_const(53).simd(enc::simd::I64X2_SHR_U).simd(enc::simd::V128_ANY_TRUE);
            self.c.local_get(bad).raw(enc::I32_OR).local_set(bad);
        }
        self.c.local_get(bad).br_if(1);
        for ((array, off, _, _), x) in shape.stores().iter().zip(values) {
            let b = l.bases[&(*array, *off)];
            if l.singles.contains(array) {
                self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_add();
                self.c.local_get(x).simd(enc::simd::F32X4_DEMOTE_F64X2_ZERO).v128_store64_lane(0, 0);
            } else {
                self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
                self.c.local_get(x).simd_mem(enc::simd::V128_STORE, 0);
            }
        }
        if let (Some(fold), Some(v), Some(t)) = (fold, vacc, term) {
            match fold {
                simd::REDUCE_ADD => {
                    self.c.local_get(v).local_get(t).simd(enc::simd::I64X2_ADD);
                }
                simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => {
                    let op = match fold {
                        simd::REDUCE_AND => enc::simd::V128_AND,
                        simd::REDUCE_OR => enc::simd::V128_OR,
                        _ => enc::simd::V128_XOR,
                    };
                    self.c.local_get(v).local_get(t).simd(op);
                }
                k => {
                    // Take `t` where `t pred acc`.
                    self.c.local_get(t).local_get(v);
                    self.c.local_get(t).local_get(v).simd(vcmp_op(k - simd::REDUCE_TAKE, false));
                    self.c.simd(enc::simd::V128_BITSELECT);
                }
            }
            self.c.local_set(v);
        }
        if let Some(n) = pairs {
            self.c.local_get(n).i32_const(1).i32_sub().local_set(n);
        }
        self.c.local_get(l.p).i64_const(2).raw(enc::I64_ADD).local_set(l.p);
        self.c.br(0).end().end();
        // The lanes into the scalar fold, in order.
        if let (Some(fold), Some(v)) = (fold, vacc) {
            let x = self.local(enc::I64);
            for lane in 0..2 {
                self.c.local_get(v).simd_lane(enc::simd::I64X2_EXTRACT_LANE, lane).local_set(x);
                if fold == simd::REDUCE_ADD {
                    // In range: no overflow (see `ADD_PAIRS`).
                    self.c.local_get(acc).local_get(x).raw(enc::I64_ADD).local_set(acc);
                } else {
                    self.fold_step(fold, false, acc, x, 0);
                }
            }
        }
        self.c.end();
    }

    /// Lanes `l.p` and `l.p + 1` of `e` in a new `v128` local; a lane that
    /// would trap sets `bad`.
    fn vlane(&mut self, e: &VecExpr, l: &Lanes, bad: u32) -> u32 {
        use enc::simd as v;
        let r = self.local(enc::V128);
        match e {
            VecExpr::Splat { v: x, .. } => {
                self.get(*x);
                self.c.simd(v::I64X2_SPLAT);
            }
            VecExpr::Index => {
                self.c.local_get(l.p).simd(v::I64X2_SPLAT).v128_i64x2(0, 1).simd(v::I64X2_ADD);
            }
            VecExpr::Load { array, off, .. } => {
                let b = l.bases[&(*array, *off)];
                if l.singles.contains(array) {
                    self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_add();
                    self.c.simd_mem(v::V128_LOAD64_ZERO, 0).simd(v::F64X2_PROMOTE_LOW_F32X4);
                } else {
                    self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
                    self.c.simd_mem(v::V128_LOAD, 0);
                }
            }
            VecExpr::Bin { kind, lhs, rhs } => {
                let a = self.vlane(lhs, l, bad);
                let b = self.vlane(rhs, l, bad);
                match *kind {
                    simd::IADD64 | simd::ISUB64 => {
                        let sub = *kind == simd::ISUB64;
                        self.c.local_get(a).local_get(b).simd(if sub { v::I64X2_SUB } else { v::I64X2_ADD }).local_set(r);
                        // Overflow: as the scalar test, on each lane's sign.
                        if sub {
                            self.c.local_get(a).local_get(b).simd(v::V128_XOR).local_get(a).local_get(r).simd(v::V128_XOR).simd(v::V128_AND);
                        } else {
                            self.c.local_get(a).local_get(r).simd(v::V128_XOR).local_get(b).local_get(r).simd(v::V128_XOR).simd(v::V128_AND);
                        }
                        self.c.simd(v::I64X2_BITMASK).local_get(bad).raw(enc::I32_OR).local_set(bad);
                        return r;
                    }
                    k if (simd::ICMP..simd::ICMP + 6).contains(&k) || (simd::FCMP..simd::FCMP + 6).contains(&k) => {
                        let float = k >= simd::FCMP;
                        let pred = if float { k - simd::FCMP } else { k - simd::ICMP };
                        // All ones where it holds: negated, `1`.
                        self.c.local_get(a).local_get(b).simd(vcmp_op(pred, float)).simd(v::I64X2_NEG);
                    }
                    k => {
                        let op = match k {
                            simd::FADD64 => v::F64X2_ADD,
                            simd::FSUB64 => v::F64X2_SUB,
                            simd::FMUL64 => v::F64X2_MUL,
                            simd::FDIV64 => v::F64X2_DIV,
                            simd::IAND64 => v::V128_AND,
                            simd::IOR64 => v::V128_OR,
                            _ => v::V128_XOR,
                        };
                        self.c.local_get(a).local_get(b).simd(op);
                    }
                }
            }
            VecExpr::Unary { kind: simd::ROUND32, src } if matches!(src.as_ref(), VecExpr::Load { array, .. } if l.singles.contains(array)) => {
                return self.vlane(src, l, bad);
            }
            VecExpr::Unary { kind, src } => {
                let a = self.vlane(src, l, bad);
                match *kind {
                    simd::INEG => {
                        self.c.local_get(a).i64_const(i64::MIN).simd(v::I64X2_SPLAT).simd(v::I64X2_EQ).simd(v::V128_ANY_TRUE);
                        self.c.local_get(bad).raw(enc::I32_OR).local_set(bad);
                        self.c.local_get(a).simd(v::I64X2_NEG);
                    }
                    simd::FNEG => {
                        self.c.local_get(a).simd(v::F64X2_NEG);
                    }
                    _ => {
                        self.c.local_get(a).simd(v::F32X4_DEMOTE_F64X2_ZERO).simd(v::F64X2_PROMOTE_LOW_F32X4);
                    }
                }
            }
            VecExpr::Select { mask, then, els } => {
                let m = self.vlane(mask, l, bad);
                let t = self.vlane(then, l, bad);
                let e = self.vlane(els, l, bad);
                self.c.local_get(t).local_get(e);
                self.c.local_get(m).v128_i64x2(0, 0).simd(v::I64X2_NE);
                self.c.simd(v::V128_BITSELECT);
            }
            VecExpr::Fma { a, b, c, .. } => {
                let x = self.vlane(a, l, bad);
                let y = self.vlane(b, l, bad);
                let z = self.vlane(c, l, bad);
                self.c.local_get(x).local_get(y).simd(v::F64X2_MUL).local_get(z).simd(v::F64X2_ADD);
            }
        }
        self.c.local_set(r);
        r
    }

    /// Append the word in `x` to `out` (address `o`), growing it first when
    /// it is full; its length goes back to the object each lane, so the
    /// runtime goes on from the right one after a trap.
    fn push_lane(&mut self, o: u32, [ptr, len, cap]: [u32; 3], x: u32, l: &Lanes, site: u64) {
        let e = self.env;
        let la = |i: usize| e.layout[i];
        self.c.local_get(len).local_get(cap).raw(enc::I32_GE_U).if_();
        // Room for `min(rest, max(len, 64))` more.
        self.ctx();
        self.c.local_get(o).raw(enc::I64_EXTEND_I32_U);
        self.c.local_get(len).raw(enc::I64_EXTEND_I32_U).local_tee(self.t1).i64_const(64).local_get(self.t1).i64_const(64).raw(enc::I64_GT_U).raw(enc::SELECT);
        let _ = l;
        self.call_helper("coil_native_array_reserve");
        self.c.drop_();
        self.check(site);
        self.c.local_get(o).i32_load(la(lay::A_PTR_AT)).local_set(ptr);
        self.c.local_get(o).i32_load(la(lay::A_CAP_AT)).local_set(cap);
        self.c.end();
        self.c.local_get(ptr).local_get(len).i32_const(3).raw(enc::I32_SHL).i32_add().local_get(x).i64_store(0);
        self.c.local_get(o).local_get(len).i32_const(1).i32_add().local_tee(len).i32_store(la(lay::A_LEN_AT));
    }

    /// `acc ⊕ x` for fold `fold` into `acc`; an int add or multiply that
    /// overflows leaves for the trap exit at `trap`.
    fn fold_step(&mut self, fold: u8, float: bool, acc: u32, x: u32, trap: u32) {
        match fold {
            simd::REDUCE_ADD | simd::REDUCE_MUL | simd::REDUCE_ADD32 | simd::REDUCE_MUL32 if float => {
                self.c.local_get(acc).local_get(x);
                self.c.raw(if matches!(fold, simd::REDUCE_ADD | simd::REDUCE_ADD32) { enc::F64_ADD } else { enc::F64_MUL });
                if matches!(fold, simd::REDUCE_ADD32 | simd::REDUCE_MUL32) {
                    self.c.raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32);
                }
                self.c.local_set(acc);
            }
            simd::REDUCE_ADD => {
                let r = self.local(enc::I64);
                self.checked_add(acc, x, r, false, trap);
                self.c.local_get(r).local_set(acc);
            }
            simd::REDUCE_MUL => {
                let r = self.local(enc::I64);
                self.checked_mul(acc, x, r, trap);
                self.c.local_get(r).local_set(acc);
            }
            simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => {
                let op = match fold {
                    simd::REDUCE_AND => enc::I64_AND,
                    simd::REDUCE_OR => enc::I64_OR,
                    _ => enc::I64_XOR,
                };
                self.c.local_get(acc).local_get(x).raw(op).local_set(acc);
            }
            k => {
                // Take `x` when `x pred acc`.
                self.c.local_get(x).local_get(acc);
                self.c.local_get(x).local_get(acc).raw(cmp_op(k - simd::REDUCE_TAKE, float));
                self.c.raw(enc::SELECT).local_set(acc);
            }
        }
    }

    /// `r = a + b` (or `a - b`); an overflow leaves for `trap`.
    fn checked_add(&mut self, a: u32, b: u32, r: u32, sub: bool, trap: u32) {
        self.c.local_get(a).local_get(b).raw(if sub { enc::I64_SUB } else { enc::I64_ADD }).local_set(r);
        if sub {
            // Operands of different signs, and a result of `b`'s.
            self.c.local_get(a).local_get(b).raw(enc::I64_XOR).local_get(a).local_get(r).raw(enc::I64_XOR).raw(enc::I64_AND);
        } else {
            // Operands of one sign, and a result of the other.
            self.c.local_get(a).local_get(r).raw(enc::I64_XOR).local_get(b).local_get(r).raw(enc::I64_XOR).raw(enc::I64_AND);
        }
        self.c.i64_const(0).raw(enc::I64_LT_S).br_if(trap);
    }

    /// `r = a * b`; an overflow leaves for `trap`. Two factors of 32 bits
    /// cannot overflow; past that the product divided back shows it.
    fn checked_mul(&mut self, a: u32, b: u32, r: u32, trap: u32) {
        self.c.local_get(a).local_get(b).raw(enc::I64_MUL).local_set(r);
        let fits = |me: &mut Self, v: u32| {
            me.c.local_get(v).i64_const(1 << 31).raw(enc::I64_ADD).i64_const(1 << 32).raw(enc::I64_LT_U);
        };
        fits(self, a);
        fits(self, b);
        self.c.raw(enc::I32_AND).i32_eqz();
        self.c.raw(0x04).raw(IF_I32);
        // `a == -1`: only `b == MIN` overflows.
        self.c.local_get(a).i64_const(-1).raw(enc::I64_EQ).local_get(b).i64_const(i64::MIN).raw(enc::I64_EQ).raw(enc::I32_AND);
        // `a` neither `0` nor `-1`: `r / a != b`. The divisor is `1` else,
        // so the division cannot trap.
        self.c.local_get(r);
        self.c.i64_const(1).local_get(a);
        self.c.local_get(a).i64_eqz().local_get(a).i64_const(-1).raw(enc::I64_EQ).raw(enc::I32_OR).raw(enc::SELECT);
        self.c.raw(I64_DIV_S).local_get(b).raw(enc::I64_NE);
        self.c.local_get(a).i64_eqz().i32_eqz().raw(enc::I32_AND);
        self.c.local_get(a).i64_const(-1).raw(enc::I64_NE).raw(enc::I32_AND);
        self.c.raw(enc::I32_OR);
        self.c.else_().i32_const(0).end();
        self.c.br_if(trap);
    }

    /// The local of `x` (a lane of `float`ness `fl`) as `want` says.
    fn coerced(&mut self, x: u32, fl: bool, want: bool) -> u32 {
        if fl == want {
            return x;
        }
        let r = self.local(if want { enc::F64 } else { enc::I64 });
        self.c.local_get(x).raw(if want { enc::F64_REINTERPRET_I64 } else { enc::I64_REINTERPRET_F64 }).local_set(r);
        r
    }

    /// Lane `l.p` of `e` in a new local: `(local, float)`. A trap leaves for
    /// the exit `trap` out.
    fn lane(&mut self, e: &VecExpr, l: &Lanes, trap: u32) -> (u32, bool) {
        match e {
            VecExpr::Splat { v, ty } => {
                let fl = *ty == dense::TY_F64;
                let x = self.l(*v);
                (self.coerced(x, false, fl), fl)
            }
            VecExpr::Index => (l.p, false),
            VecExpr::Load { array, off, ty } => {
                let b = l.bases[&(*array, *off)];
                if l.singles.contains(array) {
                    let r = self.local(enc::F64);
                    self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_add();
                    self.c.f32_load(0).raw(enc::F64_PROMOTE_F32).local_set(r);
                    (r, true)
                } else {
                    let r = self.local(enc::I64);
                    self.c.local_get(b).local_get(l.p).raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
                    self.c.i64_load(0).local_set(r);
                    let fl = *ty == dense::TY_F64;
                    (self.coerced(r, false, fl), fl)
                }
            }
            VecExpr::Bin { kind, lhs, rhs } => {
                let (a, af) = self.lane(lhs, l, trap);
                let (b, bf) = self.lane(rhs, l, trap);
                match *kind {
                    simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 => {
                        let (a, b) = (self.coerced(a, af, true), self.coerced(b, bf, true));
                        let op = match *kind {
                            simd::FADD64 => enc::F64_ADD,
                            simd::FSUB64 => enc::F64_SUB,
                            simd::FMUL64 => enc::F64_MUL,
                            _ => enc::F64_DIV,
                        };
                        let r = self.local(enc::F64);
                        self.c.local_get(a).local_get(b).raw(op).local_set(r);
                        (r, true)
                    }
                    k if (simd::FCMP..simd::FCMP + 6).contains(&k) => {
                        let (a, b) = (self.coerced(a, af, true), self.coerced(b, bf, true));
                        let r = self.local(enc::I64);
                        self.c.local_get(a).local_get(b).raw(cmp_op(k - simd::FCMP, true)).raw(enc::I64_EXTEND_I32_U).local_set(r);
                        (r, false)
                    }
                    k => {
                        let (a, b) = (self.coerced(a, af, false), self.coerced(b, bf, false));
                        let r = self.local(enc::I64);
                        match k {
                            simd::IADD64 | simd::ISUB64 => self.checked_add(a, b, r, k == simd::ISUB64, trap),
                            simd::IMUL64 => self.checked_mul(a, b, r, trap),
                            simd::IDIV64 => {
                                self.c.local_get(b).i64_eqz().br_if(trap);
                                self.c.local_get(a).i64_const(i64::MIN).raw(enc::I64_EQ).local_get(b).i64_const(-1).raw(enc::I64_EQ).raw(enc::I32_AND).br_if(trap);
                                self.c.local_get(a).local_get(b).raw(I64_DIV_S).local_set(r);
                            }
                            simd::IAND64 | simd::IOR64 | simd::IXOR64 => {
                                let op = match k {
                                    simd::IAND64 => enc::I64_AND,
                                    simd::IOR64 => enc::I64_OR,
                                    _ => enc::I64_XOR,
                                };
                                self.c.local_get(a).local_get(b).raw(op).local_set(r);
                            }
                            k => {
                                self.c.local_get(a).local_get(b).raw(cmp_op(k - simd::ICMP, false)).raw(enc::I64_EXTEND_I32_U).local_set(r);
                            }
                        }
                        (r, false)
                    }
                }
            }
            // A single read from `f32` storage is one already.
            VecExpr::Unary { kind: simd::ROUND32, src } if matches!(src.as_ref(), VecExpr::Load { array, .. } if l.singles.contains(array)) => self.lane(src, l, trap),
            VecExpr::Unary { kind, src } => {
                let (a, af) = self.lane(src, l, trap);
                match *kind {
                    simd::INEG => {
                        let a = self.coerced(a, af, false);
                        let r = self.local(enc::I64);
                        self.c.local_get(a).i64_const(i64::MIN).raw(enc::I64_EQ).br_if(trap);
                        self.c.i64_const(0).local_get(a).raw(enc::I64_SUB).local_set(r);
                        (r, false)
                    }
                    simd::FNEG => {
                        let a = self.coerced(a, af, true);
                        let r = self.local(enc::F64);
                        self.c.local_get(a).raw(enc::F64_NEG).local_set(r);
                        (r, true)
                    }
                    simd::I2F => {
                        let a = self.coerced(a, af, false);
                        let r = self.local(enc::F64);
                        self.c.local_get(a).raw(enc::F64_CONVERT_I64_S).local_set(r);
                        (r, true)
                    }
                    simd::ROUND32 => {
                        let a = self.coerced(a, af, true);
                        let r = self.local(enc::F64);
                        self.c.local_get(a).raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).local_set(r);
                        (r, true)
                    }
                    _ => {
                        let a = self.coerced(a, af, true);
                        let r = self.local(enc::I64);
                        self.c.local_get(a).fc(enc::TRUNC_SAT_F64_S_I64).local_set(r);
                        (r, false)
                    }
                }
            }
            VecExpr::Select { mask, then, els } => {
                let (m, mf) = self.lane(mask, l, trap);
                let m = self.coerced(m, mf, false);
                let (t, tf) = self.lane(then, l, trap);
                let (e, ef) = self.lane(els, l, trap);
                let e = self.coerced(e, ef, tf);
                let r = self.local(if tf { enc::F64 } else { enc::I64 });
                self.c.local_get(t).local_get(e).local_get(m).i64_eqz().i32_eqz().raw(enc::SELECT).local_set(r);
                (r, tf)
            }
            VecExpr::Fma { ty, a, b, c } => {
                let fl = *ty == dense::TY_F64;
                let (x, xf) = self.lane(a, l, trap);
                let (y, yf) = self.lane(b, l, trap);
                let (z, zf) = self.lane(c, l, trap);
                let (x, y, z) = (self.coerced(x, xf, fl), self.coerced(y, yf, fl), self.coerced(z, zf, fl));
                if fl {
                    let r = self.local(enc::F64);
                    self.c.local_get(x).local_get(y).raw(enc::F64_MUL).local_get(z).raw(enc::F64_ADD).local_set(r);
                    (r, true)
                } else {
                    let m = self.local(enc::I64);
                    self.checked_mul(x, y, m, trap);
                    let r = self.local(enc::I64);
                    self.checked_add(m, z, r, false, trap);
                    (r, false)
                }
            }
        }
    }

    /// Every lane ran in place: the op's results.
    fn native_exit(&mut self, inst: &MirInst, shape: &Shape, acc: u32, hi: u32) {
        let MirInst::VecLoop { dest, pos, stop, .. } = inst else {
            unreachable!("a vector loop");
        };
        match shape {
            Shape::Reduce { float, .. } => {
                self.c.local_get(acc);
                if *float {
                    self.c.raw(enc::I64_REINTERPRET_F64);
                }
                self.set(*dest);
            }
            Shape::Store { .. } => self.zero(*dest),
            Shape::Push { out, .. } => {
                // Another name of `out` has its old length.
                self.drop_views();
                self.get(*out);
                self.set(*dest);
            }
        }
        if let Some(p) = pos {
            self.zero(*p);
        }
        if let Some(s) = stop {
            self.c.local_get(hi);
            self.set(*s);
        }
    }

    /// The runtime's lane code (`coil_native_vector`) from lane `p`, a
    /// reduce's slot `0` at the fold so far (`acc`).
    fn lanes_on_runtime(&mut self, inst: &MirInst, shape: &Shape, p: u32, acc: u32, site: u64) -> Result<(), String> {
        let MirInst::VecLoop { dest, pos, stop, to, .. } = inst else {
            unreachable!("a vector loop");
        };
        let op = compiler::native_mir::vector_op(inst).ok_or("a vector op the runtime's encoding cannot hold")?;
        let at = self.env.data_at + 8 * self.data.len() as u32;
        self.data.extend_from_slice(&op.body);
        let mut frame = vec![op.start, None];
        frame.extend(op.inputs.iter().map(|v| Some(*v)));
        self.ctx();
        self.c.i64_const(op.kind as i64).i64_const(i64::from(op.flags)).i32_const(at as i32).i64_const(op.body.len() as i64);
        let bytes = self.words(&frame, &[]);
        if let Shape::Reduce { float, .. } = shape {
            self.c.local_get(self.spt).local_get(acc);
            if *float {
                self.c.raw(enc::I64_REINTERPRET_F64);
            }
            self.c.i64_store(0);
        }
        self.c.i64_const(frame.len() as i64);
        self.c.local_get(p);
        self.get(*to);
        self.call_helper("coil_native_vector");
        self.c.local_set(self.t0);
        self.c.local_get(self.spt).i64_load(0);
        self.set(*dest);
        if let Some(q) = pos {
            self.c.local_get(self.spt).i64_load(8);
            self.set(*q);
        }
        if let Some(st) = stop {
            self.c.local_get(self.t0);
            self.set(*st);
        }
        self.release(bytes);
        self.check(site);
        Ok(())
    }
}

/// The SIMD128 compare of `a pred b` on two lanes, as [`cmp_op`].
fn vcmp_op(pred: u8, float: bool) -> u32 {
    use enc::simd as v;
    match (pred, float) {
        (dense::CMP_LT, false) => v::I64X2_EQ + 2,
        (dense::CMP_GT, false) => v::I64X2_EQ + 3,
        (dense::CMP_LE, false) => v::I64X2_EQ + 4,
        (dense::CMP_GE, false) => v::I64X2_EQ + 5,
        (dense::CMP_EQ, false) => v::I64X2_EQ,
        (_, false) => v::I64X2_NE,
        (dense::CMP_EQ, true) => v::F64X2_EQ,
        (dense::CMP_LT, true) => v::F64X2_EQ + 2,
        (dense::CMP_GT, true) => v::F64X2_EQ + 3,
        (dense::CMP_LE, true) => v::F64X2_EQ + 4,
        (dense::CMP_GE, true) => v::F64X2_EQ + 5,
        (_, true) => v::F64X2_EQ + 1,
    }
}

/// The wasm compare of `a pred b` (`dense::CMP_*`): signed on ints, IEEE
/// on floats (a NaN is unordered and unequal), as the runtime's lanes.
fn cmp_op(pred: u8, float: bool) -> u8 {
    match (pred, float) {
        (dense::CMP_LT, false) => enc::I64_LT_S,
        (dense::CMP_LE, false) => enc::I64_LE_S,
        (dense::CMP_GT, false) => enc::I64_GT_S,
        (dense::CMP_GE, false) => enc::I64_GE_S,
        (dense::CMP_EQ, false) => enc::I64_EQ,
        (_, false) => enc::I64_NE,
        (dense::CMP_LT, true) => enc::F64_LT,
        (dense::CMP_LE, true) => enc::F64_LE,
        (dense::CMP_GT, true) => enc::F64_GT,
        (dense::CMP_GE, true) => enc::F64_GE,
        (dense::CMP_EQ, true) => enc::F64_EQ,
        (_, true) => enc::F64_NE,
    }
}
