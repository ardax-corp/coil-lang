//! Typed inlining (HIR phase 7): copy a small callee's HIR into its caller.
//!
//! A callee's body is spliced in before lowering: its locals become caller locals, its parameters become
//! `let`s (or the argument itself, when that is a literal or a local the
//! callee never rebinds), and the call becomes its result. The caller then
//! lowers the inlined code with its own context, so a receiver that is
//! only read through fields can stay in frame slots (SROA) and a callee
//! with locals inlines at any depth.
//!
//! The callee must be straight-line code plus `if` values with at most a
//! trailing `return`; see [`inlinable`]. A call site whose operands
//! evaluated before the call are pure locals and literals hoists the
//! callee's statements ahead of the enclosing statement, which keeps the
//! evaluation order; a call evaluated with no operand below it otherwise
//! runs in place as a block value. Calls inside inlined code inline in the
//! next round (`Compiler::hir_inline_round`).

use super::{Callee, HirArm, HirBody, HirExpr, HirFlags, HirId, HirInlineScope, HirKind, IndexKind, HirLocal, HirPat, HirPatFields, LocalId, LocalKind};
use super::{BinOp, BodyKind, Builtin, Lit};
use crate::typechecking::ty;

/// What a callee's body splices in as: its statements and its result.
#[derive(Debug, Clone)]
pub struct Shape {
    stmts: Vec<HirId>,
    result: Option<HirId>,
    /// The trailing `return` (dropped in the copy).
    ret: Option<HirId>,
    /// The result is a heap value: a temp holding it past the statement
    /// would keep it alive, so the call must be the statement's operand.
    heap_result: bool,
    /// Callee locals holding heap values: the caller's frame would keep
    /// them alive past the call, so they are cleared after the statement.
    heap_locals: Vec<LocalId>,
    /// The callee is another module's: its nodes take the call's span.
    foreign: bool,
    /// The call passes a lambda, which the callee's loop calls: the loop
    /// splices outside a loop too, as each trip saves the call.
    callback: bool,
    /// A foreign callee's source file: its nodes keep their own place in
    /// it ([`super::HirExpr::src`]).
    file: Option<u32>,
    /// The callee's frame name when it is not the body's: a clone's entry
    /// (`f$inst$int`), as a call of it shows.
    frame: Option<String>,
    /// In a loop, `heap_locals` keep their value until the next trip
    /// rebinds them, as the loop's own locals do (nothing observes when
    /// those values die), and are not cleared.
    loop_inert: bool,
    /// The callee has a loop: it inlines only at a call inside a loop,
    /// where the call is paid per trip. Elsewhere the call runs once and
    /// the loop keeps its own body (and tier).
    looping: bool,
    /// The callee is a scan ([`Shape::small_loop`]).
    scan: bool,
    /// A lambda's captures, as the caller's locals it reads in their place:
    /// each inner local, then the caller's ([`Shape::with_outer`]).
    outer: Vec<(LocalId, LocalId)>,
}

impl Shape {
    /// The callee has a loop.
    pub fn looping(&self) -> bool {
        self.looping
    }

    /// The callee has a loop but is a scan: no bigger than
    /// [`SMALL_LOOP_COST`], calling nothing but `len`, its one loop storing
    /// into no array and stopping on what it reads or at a bound it is given
    /// (`while i < b.len() && b[i] == " " { i = i + 1; }`, `while i < j`).
    /// It typically runs a few trips, which cost less than its call, so it
    /// inlines at any site, in a loop or not. A loop that calls more (a
    /// lookup that compares keys) or walks a whole collection (a sum, a map)
    /// keeps its frame.
    pub fn small_loop(&self) -> bool {
        self.looping && self.scan
    }

    pub fn with_foreign(mut self, foreign: bool) -> Self {
        self.foreign = foreign;
        self
    }

    pub fn with_callback(mut self, callback: bool) -> Self {
        self.callback = callback;
        self
    }

    pub fn with_file(mut self, file: Option<u32>) -> Self {
        self.file = file;
        self
    }

    pub fn with_frame(mut self, frame: &str) -> Self {
        self.frame = Some(frame.to_string());
        self
    }

    pub fn with_heap_result(mut self, heap: bool) -> Self {
        self.heap_result = heap;
        self
    }

    pub fn with_heap_locals(mut self, locals: Vec<LocalId>) -> Self {
        self.heap_locals = locals;
        self
    }

    pub fn with_loop_inert(mut self, inert: bool) -> Self {
        self.loop_inert = inert;
        self
    }

    /// The callee is a lambda whose captures `(inner, outer)` hold the
    /// values the caller's locals still hold at the call: its reads of
    /// `inner` read `outer`.
    pub fn with_outer(mut self, outer: Vec<(LocalId, LocalId)>) -> Self {
        self.outer = outer;
        self
    }
}

/// HIR call weight in [`inlinable`]'s cost.
const CALL_COST: usize = 25;

/// HIR loop weight in [`inlinable`]'s cost.
const LOOP_COST: usize = 4;

/// The most a looping callee may cost to inline whatever its trip count
/// and wherever it is called ([`Shape::small_loop`]).
pub const SMALL_LOOP_COST: usize = 50;

/// Whether `callee` can be inlined within `budget`, and how.
pub fn inlinable(callee: &HirBody, budget: usize) -> Result<Shape, &'static str> {
    if !matches!(callee.kind, BodyKind::Function | BodyKind::Method | BodyKind::Lambda) {
        return Err("kind");
    }
    // The call claims the finalizer before entering its body. A splice
    // cannot perform that claim, including for a resolved method clone.
    if callee.kind == BodyKind::Method && callee.params.len() == 1 && callee.name.ends_with("::drop") {
        return Err("finalizer");
    }
    // A Result-mode body's returns are explicit `Ok` / `Err` values.
    if callee.is_coro || callee.is_generic || !callee.captures.is_empty() || !callee.fn_key_sites.is_empty() {
        return Err("body");
    }
    // A fixed array, tuple or record argument is shared with the callee,
    // but a `let` of it copies: only a parameter the callee just reads from
    // can be bound by a `let`.
    if callee.params.iter().any(|&p| value_ty(&callee.local(p).ty) && !reads_only(callee, p)) || value_ty(&callee.ret) {
        return Err("value-param");
    }
    let root = callee.root.ok_or("no-body")?;
    let HirKind::Block { stmts, tail } = &callee.expr(root).kind else {
        return Err("root");
    };
    let mut cost = 0;
    let mut returns = 0;
    let mut looping = false;
    let mut calls_len_only = true;
    for e in &callee.exprs {
        if let HirKind::Call { callee: c, args } = &e.kind {
            let name = match c {
                Callee::Method { name } | Callee::Named { name, .. } => name.as_str(),
                Callee::Resolved(r) => r.key.as_str(),
                Callee::Value(_) => "",
            };
            calls_len_only &= args.len() == 1 && name.rsplit("::").next() == Some("len");
        }
        looping |= matches!(e.kind, HirKind::Loop { .. } | HirKind::ForIn { .. }) && !e.flags.contains(HirFlags::ONCE);
        cost += match &e.kind {
            HirKind::Lambda { .. }
            | HirKind::Defer { .. }
            | HirKind::Yield { .. }
            | HirKind::Resume { .. }
            | HirKind::Named { .. }
            | HirKind::Spread(_)
            | HirKind::Unsupported(_) => return Err("construct"),
            HirKind::Return(_) => {
                returns += 1;
                0
            }
            // Copy-on-write ops splice with the body: they act on the
            // places they name, which the splice keeps (see `cow`).
            HirKind::Builtin { op: Builtin::Cow { .. } | Builtin::CowPin | Builtin::CowUnpin, .. } => 1,
            // A panic (`panic(msg)`, a failed `ensures` check) splices like
            // a call: its message is its argument, and it keeps its span.
            // A failed `requires` (a second argument) blames the callee's
            // caller, which needs the callee's own frame.
            HirKind::Builtin { op: Builtin::Panic { .. }, args } if args.len() == 1 => 1,
            HirKind::Builtin { .. } => return Err("construct"),
            HirKind::Call { .. } => CALL_COST,
            // A loop's body splices whole (its `break` / `continue` still
            // name the callee's loop); the loop itself costs its test.
            HirKind::Loop { .. } | HirKind::ForIn { .. } => LOOP_COST,
            HirKind::Break | HirKind::Continue => 0,
            HirKind::Block { .. } | HirKind::Lit(_) | HirKind::Local(_) => 0,
            _ => 1,
        };
    }
    if cost > budget {
        return Err("cost");
    }
    let mut stmts = stmts.clone();
    let (result, ret) = match (tail, stmts.last().map(|&s| &callee.expr(s).kind)) {
        (Some(t), _) if returns == 0 => (Some(*t), None),
        (Some(t), _) if returns == 1 && let HirKind::Return(v) = callee.expr(*t).kind => (v, Some(*t)),
        (None, Some(HirKind::Return(v))) if returns == 1 => {
            let v = *v;
            let ret = stmts.pop();
            (v, ret)
        }
        (None, _) if returns == 0 => (None, None),
        _ => return Err("return"),
    };
    Ok(Shape {
        stmts,
        result,
        ret,
        heap_result: false,
        heap_locals: Vec::new(),
        foreign: false,
        callback: false,
        file: None,
        frame: None,
        looping,
        loop_inert: false,
        scan: cost <= SMALL_LOOP_COST && calls_len_only && exits_early(callee),
        outer: Vec::new(),
    })
}

/// `b` has one loop, which stores into no array and does not walk a whole
/// collection: it can exit before its bound (a `break` besides the one a
/// `while` ends with, or a `while` test that is an `&&` / `||`), or its
/// bound is a parameter (`while i < j`, `for i in 0..j`), the end of a
/// range the caller picked.
fn exits_early(b: &HirBody) -> bool {
    let whiles = b.exprs.iter().filter(|e| matches!(e.kind, HirKind::Loop { .. }) && !e.flags.contains(HirFlags::ONCE)).count();
    let loops = whiles + b.exprs.iter().filter(|e| matches!(e.kind, HirKind::ForIn { .. })).count();
    let stores = b.exprs.iter().any(|e| match e.kind {
        HirKind::Assign { place, .. } => matches!(b.expr(place).kind, HirKind::Index { .. }),
        HirKind::Append { .. } => true,
        _ => false,
    });
    if loops != 1 || stores {
        return false;
    }
    // A `return` in the loop ([`loop_exit`]) is a search that may run to the
    // end of what it walks (`find_byte`, `is_ascii`): no scan.
    if loop_returns(b) {
        return false;
    }
    let breaks = b.exprs.iter().filter(|e| matches!(e.kind, HirKind::Break)).count();
    let param = |e: HirId| matches!(b.expr(e).kind, HirKind::Local(l) if b.params.contains(&l) && !rebinds(b, l));
    let to_param = |cond: HirId| match b.expr(cond).kind {
        HirKind::Bin { lhs, rhs, .. } => param(lhs) || param(rhs),
        _ => false,
    };
    breaks > whiles
        || b.exprs.iter().any(|e| match e.kind {
            HirKind::If { cond, els: Some(els), .. } if matches!(b.expr(els).kind, HirKind::Break) => {
                matches!(b.expr(cond).kind, HirKind::Logic { .. }) || to_param(cond)
            }
            HirKind::ForIn { iterable, .. } => {
                matches!(&b.expr(iterable).kind, HirKind::Make { kind: super::MakeKind::Range { .. }, args } if args.last().is_some_and(|&hi| param(hi)))
            }
            _ => false,
        })
}

/// `b` returns from inside a loop: [`loop_exit`] wrapped it.
pub fn loop_returns(b: &HirBody) -> bool {
    b.exprs.iter().any(|e| e.flags.contains(HirFlags::ONCE))
}

/// `body` with one exit, as another module splices it: as it is when it
/// has one, else its guard returns folded ([`single_exit`]); code after a
/// statement that always exits (a folded `if true { return a; }`) dropped
/// first when they do not fold with it. `None` when they still do not.
pub fn one_exit(mut body: HirBody) -> Option<HirBody> {
    if inlinable(&body, usize::MAX).err() != Some("return") {
        return Some(body);
    }
    if let Some(folded) = single_exit(&body) {
        return Some(folded);
    }
    blank_unreachable(&mut body);
    match inlinable(&body, usize::MAX) {
        Err("return") => single_exit(&body),
        _ => Some(body),
    }
}

/// `callee` with its guard returns folded into `if` values, so it has a
/// single exit [`inlinable`] can splice: `if c { ..; return a; } rest`
/// becomes `if c { ..; a } else { rest }`, and a last `if` whose branches
/// both return becomes the tail. `None` when some `return` sits anywhere
/// else (in a loop, a match, an operand) or there is nothing to fold.
pub fn single_exit(callee: &HirBody) -> Option<HirBody> {
    let root = callee.root?;
    let returns = callee.exprs.iter().filter(|e| matches!(e.kind, HirKind::Return(_))).count();
    if returns == 0 {
        return None;
    }
    let mut b = callee.clone();
    let HirKind::Block { stmts, tail } = b.expr(root).kind.clone() else {
        return None;
    };
    let mut folded = 0;
    let limit = callee.exprs.len() * 4 + 256;
    let Some(value) = fold_exit(&mut b, &stmts, tail, &mut folded).filter(|_| b.exprs.len() <= limit) else {
        return loop_exit(callee);
    };
    b.exprs[root.0 as usize].kind = HirKind::Block {
        stmts: Vec::new(),
        tail: Some(value),
    };
    b.exprs[root.0 as usize].ty = ret_ty(&b);
    // Every exit folded: none is left where the body still reaches.
    blank_orphans(&mut b, root);
    if b.exprs.iter().any(|e| matches!(e.kind, HirKind::Return(_))) {
        return loop_exit(callee);
    }
    Some(b)
}

/// `callee` with every `return` turned into a `break` out of a loop that
/// runs once around its body ([`HirFlags::ONCE`]), for exits [`fold_exit`]
/// cannot fold: a guard nested in an `if`, a `raise` in a returned `match`
/// arm, a `return` in a loop. `return v` stores `v` in a result temp first;
/// one in a loop of the callee also sets a flag, which each loop around it
/// tests after it ends to `break` on outward. The callee's own `break` /
/// `continue` still name its own loops.
fn loop_exit(callee: &HirBody) -> Option<HirBody> {
    let root = callee.root?;
    if !matches!(callee.expr(root).kind, HirKind::Block { .. }) {
        return None;
    }
    let mut b = callee.clone();
    let span = b.expr(root).span;
    let ret_ty = b.ret.clone().unwrap_or_else(ty::unit);
    let valued = ret_ty != ty::unit() && ret_ty != ty::never();
    // A result temp starts unset, which a scalar may (`let x: int;`).
    if valued && super::classify::primitive(&ret_ty).is_none() {
        return None;
    }
    let ret_layout = b.ret_layout.clone();
    // Returns, and whether each sits in a loop of the callee; the loops that
    // hold one, with the block and position each is a statement of.
    let mut returns = Vec::new();
    let mut todo = vec![(root, false)];
    while let Some((id, in_loop)) = todo.pop() {
        let e = b.expr(id);
        if matches!(e.kind, HirKind::Return(_)) {
            returns.push((id, in_loop));
        }
        let inner = in_loop || matches!(e.kind, HirKind::Loop { .. } | HirKind::ForIn { .. });
        todo.extend(b.children(id).map(|c| (c, inner)));
    }
    if returns.is_empty() {
        return None;
    }
    let looped = returns.iter().any(|&(_, l)| l);
    let result = valued.then(|| b.temp("$ret", Some(ret_ty.clone())));
    let done = looped.then(|| b.temp("$done", Some(ty::boolean())));
    let local = |b: &mut HirBody, l: LocalId, ty: Option<ty::Ty>, layout: Option<crate::layout::Layout>| {
        let id = b.push_new(HirKind::Local(l), ty, span);
        if let Some(layout) = layout {
            b.exprs[id.0 as usize].layout = layout;
        }
        id
    };
    let unit = Some(ty::unit());
    // `return v` -> `{ $ret = v; $done = true; break }`.
    for &(r, in_loop) in &returns {
        // A node two parents share is rewritten once.
        let HirKind::Return(v) = b.expr(r).kind else { continue };
        let mut out = Vec::new();
        match (result, v) {
            (Some(l), Some(v)) => {
                let place = local(&mut b, l, Some(ret_ty.clone()), Some(ret_layout.clone()));
                out.push(b.push_new(HirKind::Assign { place, value: v }, unit.clone(), span));
            }
            (None, Some(v)) => out.push(v),
            (Some(_), None) => return None,
            (None, None) => {}
        }
        if in_loop && let Some(d) = done {
            let place = local(&mut b, d, Some(ty::boolean()), None);
            let value = b.push_new(HirKind::Lit(Lit::Bool(true)), Some(ty::boolean()), span);
            out.push(b.push_new(HirKind::Assign { place, value }, unit.clone(), span));
        }
        let brk = b.push_new(HirKind::Break, Some(ty::never()), span);
        let e = &mut b.exprs[r.0 as usize];
        e.kind = HirKind::Block { stmts: out, tail: Some(brk) };
        e.ty = Some(ty::never());
    }
    // After each loop that held a return: `if $done { break; }`.
    if let Some(d) = done {
        let holders: Vec<HirId> = (0..b.exprs.len() as u32)
            .map(HirId)
            .filter(|&id| matches!(b.expr(id).kind, HirKind::Loop { .. } | HirKind::ForIn { .. }))
            .filter(|&id| returns.iter().any(|&(r, l)| l && b.any(id, &|x| x == r)))
            .collect();
        for l in holders {
            let block = (0..b.exprs.len()).find(|&k| match &b.exprs[k].kind {
                HirKind::Block { stmts, tail } => stmts.contains(&l) || *tail == Some(l),
                _ => false,
            })?;
            let cond = local(&mut b, d, Some(ty::boolean()), None);
            let brk = b.push_new(HirKind::Break, Some(ty::never()), span);
            let then = push_block(&mut b, Vec::new(), Some(brk), Some(ty::never()), span);
            let test = b.push_new(HirKind::If { cond, then, els: None }, unit.clone(), span);
            let HirKind::Block { stmts, tail } = &mut b.exprs[block].kind else { unreachable!() };
            if *tail == Some(l) {
                *tail = None;
                stmts.push(l);
            }
            let at = stmts.iter().position(|&x| x == l).expect("the loop's statement");
            stmts.insert(at + 1, test);
        }
    }
    // The body, then its tail stored, then out: `loop { ..; $ret = tail; break }`.
    // The tests above may have gone into the root block itself.
    let HirKind::Block { stmts: mut inner, tail } = b.expr(root).kind.clone() else {
        unreachable!()
    };
    match (tail, result) {
        (Some(t), Some(l)) if b.expr(t).ty.as_ref() != Some(&ty::never()) => {
            let place = local(&mut b, l, Some(ret_ty.clone()), Some(ret_layout.clone()));
            inner.push(b.push_new(HirKind::Assign { place, value: t }, unit.clone(), span));
        }
        (Some(t), _) => inner.push(t),
        (None, _) => {}
    }
    let brk = b.push_new(HirKind::Break, Some(ty::never()), span);
    let body = push_block(&mut b, inner, Some(brk), Some(ty::never()), span);
    let wrapper = b.push_new(HirKind::Loop { body }, unit.clone(), span);
    b.exprs[wrapper.0 as usize].flags.insert(HirFlags::ONCE);
    let mut outer = Vec::new();
    if let Some(l) = result {
        outer.push(b.push_new(HirKind::Let { local: l, init: None }, unit.clone(), span));
    }
    if let Some(d) = done {
        let init = b.push_new(HirKind::Lit(Lit::Bool(false)), Some(ty::boolean()), span);
        outer.push(b.push_new(HirKind::Let { local: d, init: Some(init) }, unit.clone(), span));
    }
    outer.push(wrapper);
    let value = result.map(|l| local(&mut b, l, Some(ret_ty.clone()), Some(ret_layout.clone())));
    b.exprs[root.0 as usize].kind = HirKind::Block { stmts: outer, tail: value };
    b.exprs[root.0 as usize].ty = Some(if valued { ret_ty } else { ty::unit() });
    blank_orphans(&mut b, root);
    Some(b)
}

/// The value of running `stmts` then `tail` up to the function's exit, as
/// one expression; `folded` counts the `return`s it absorbed.
fn fold_exit(b: &mut HirBody, stmts: &[HirId], tail: Option<HirId>, folded: &mut usize) -> Option<HirId> {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| fold_exit_level(b, stmts, tail, folded))
}

fn fold_exit_level(b: &mut HirBody, stmts: &[HirId], tail: Option<HirId>, folded: &mut usize) -> Option<HirId> {
    let span = b.expr(b.root?).span;
    // A tail `if` folds like a last statement.
    if let Some(t) = tail
        && matches!(b.expr(t).kind, HirKind::If { .. })
        && has_return(b, t)
    {
        let mut all = stmts.to_vec();
        all.push(t);
        return fold_exit(b, &all, None, folded);
    }
    for (i, &s) in stmts.iter().enumerate() {
        // A `return` before the end: the exit; what follows never runs.
        if (i + 1 < stmts.len() || tail.is_some())
            && let HirKind::Return(v) = b.expr(s).kind
        {
            *folded += 1;
            b.exprs[s.0 as usize].kind = HirKind::Lit(Lit::Unit);
            b.exprs[s.0 as usize].ty = Some(ty::unit());
            let ty = ret_ty(b);
            let value = v.unwrap_or_else(|| b.push_new(HirKind::Lit(Lit::Unit), Some(ty::unit()), span));
            return Some(push_block(b, stmts[..i].to_vec(), Some(value), ty, span));
        }
        let HirKind::If { cond, then, els } = b.expr(s).kind.clone() else {
            // A last `return` is the trailing one, below.
            if has_return(b, s) && !matches!(b.expr(s).kind, HirKind::Return(_)) {
                return fold_through(b, stmts, i, tail, folded);
            }
            continue;
        };
        if has_return(b, cond) {
            return None;
        }
        let last = i + 1 == stmts.len() && tail.is_none();
        let then_exits = exits(b, then);
        let else_exits = els.is_some_and(|e| exits(b, e));
        let value = match (then_exits, els) {
            // `if c { ..; return a; }` then the rest of the block.
            (true, None) => {
                let t = fold_branch(b, then, folded)?;
                let rest = fold_exit(b, &stmts[i + 1..], tail, folded)?;
                (t, rest)
            }
            // A last `if` whose branches both return.
            (true, Some(e)) if last && else_exits => (fold_branch(b, then, folded)?, fold_branch(b, e, folded)?),
            _ if !has_return(b, s) => continue,
            _ => return fold_through(b, stmts, i, tail, folded),
        };
        let ty = ret_ty(b);
        b.exprs[s.0 as usize].kind = HirKind::If {
            cond,
            then: value.0,
            els: Some(value.1),
        };
        b.exprs[s.0 as usize].ty = ty.clone();
        return Some(push_block(b, stmts[..i].to_vec(), Some(s), ty, span));
    }
    // No guard: at most a trailing `return`.
    let (stmts, value) = match (tail, stmts.last().map(|&s| b.expr(s).kind.clone())) {
        (Some(t), _) => match b.expr(t).kind.clone() {
            HirKind::Return(v) => {
                *folded += 1;
                b.exprs[t.0 as usize].kind = HirKind::Lit(Lit::Unit);
                b.exprs[t.0 as usize].ty = Some(ty::unit());
                (stmts.to_vec(), v)
            }
            _ if has_return(b, t) => return None,
            _ => (stmts.to_vec(), Some(t)),
        },
        (None, Some(HirKind::Return(v))) => {
            let r = *stmts.last().expect("a last statement");
            *folded += 1;
            b.exprs[r.0 as usize].kind = HirKind::Lit(Lit::Unit);
            b.exprs[r.0 as usize].ty = Some(ty::unit());
            (stmts[..stmts.len() - 1].to_vec(), v)
        }
        (None, _) => (stmts.to_vec(), None),
    };
    let ty = ret_ty(b);
    let value = value.unwrap_or_else(|| b.push_new(HirKind::Lit(Lit::Unit), Some(ty::unit()), span));
    Some(push_block(b, stmts, Some(value), ty, span))
}

/// The type the folded exits produce.
fn ret_ty(b: &HirBody) -> Option<ty::Ty> {
    b.ret.clone().or_else(|| Some(ty::unit()))
}

/// Statement `stmts[i]`, an `if` or `match` with a `return` in some branch
/// that does not always exit, folded with what follows it: that rest goes
/// into each branch that can fall through (a fresh copy after the first),
/// so every branch ends in the function's value. A `let`, `return` or local
/// store whose value is such an `if` or `match` first moves into its
/// branches (`let x = match r { Ok(v) => v, Err(e) => return Err(e) }`).
fn fold_through(b: &mut HirBody, stmts: &[HirId], i: usize, tail: Option<HirId>, folded: &mut usize) -> Option<HirId> {
    let span = b.expr(b.root?).span;
    let s = stmts[i];
    push_into_branches(b, s)?;
    let rest = &stmts[i + 1..];
    // Every branch that falls through after the first takes a copy of
    // `rest` and `tail`. Take the copies now: folding the first branch
    // rewrites the originals in place (a later guard gets the code after
    // it), and a copy of that would run the code twice (#3621).
    let branches: Vec<HirId> = match b.expr(s).kind.clone() {
        HirKind::If { then, els, .. } => std::iter::once(then).chain(els).collect(),
        HirKind::Match { arms, .. } => arms.iter().map(|a| a.body).collect(),
        _ => return None,
    };
    let mut through = branches.iter().filter(|&&br| !exits(b, br)).count();
    if matches!(b.expr(s).kind, HirKind::If { els: None, .. }) {
        through += 1;
    }
    let mut copies: Vec<(Vec<HirId>, Option<HirId>)> = (1..through)
        .map(|_| {
            let r = rest.iter().map(|&x| deep_copy(b, x)).collect();
            (r, tail.map(|t| deep_copy(b, t)))
        })
        .collect();
    let mut used = false;
    let kind = match b.expr(s).kind.clone() {
        HirKind::If { cond, then, els } => {
            if has_return(b, cond) {
                return None;
            }
            let then = fold_rest(b, then, rest, tail, &mut used, &mut copies, folded)?;
            let els = match els {
                Some(e) => fold_rest(b, e, rest, tail, &mut used, &mut copies, folded)?,
                None => {
                    let empty = push_block(b, Vec::new(), None, Some(ty::unit()), span);
                    fold_rest(b, empty, rest, tail, &mut used, &mut copies, folded)?
                }
            };
            HirKind::If { cond, then, els: Some(els) }
        }
        HirKind::Match { scrutinee, mut arms } => {
            if has_return(b, scrutinee) {
                return None;
            }
            for arm in &mut arms {
                arm.body = fold_rest(b, arm.body, rest, tail, &mut used, &mut copies, folded)?;
            }
            HirKind::Match { scrutinee, arms }
        }
        _ => return None,
    };
    let ty = ret_ty(b);
    b.exprs[s.0 as usize].kind = kind;
    b.exprs[s.0 as usize].ty = ty.clone();
    Some(push_block(b, stmts[..i].to_vec(), Some(s), ty, span))
}

/// `branch`, then (unless it always exits) `rest` and `tail`, folded to the
/// function's value. `used`: an earlier branch took the originals, so this
/// one takes one of `copies`, made before any branch folded.
fn fold_rest(
    b: &mut HirBody,
    branch: HirId,
    rest: &[HirId],
    tail: Option<HirId>,
    used: &mut bool,
    copies: &mut Vec<(Vec<HirId>, Option<HirId>)>,
    folded: &mut usize,
) -> Option<HirId> {
    let mut all = match b.expr(branch).kind.clone() {
        HirKind::Block { stmts, tail: t } => stmts.into_iter().chain(t).collect(),
        _ => vec![branch],
    };
    let mut tail = tail;
    if !exits(b, branch) {
        if std::mem::replace(used, true) {
            let (r, t) = copies.pop()?;
            all.extend(r);
            tail = t;
        } else {
            all.extend_from_slice(rest);
        }
    } else {
        tail = None;
    }
    fold_exit(b, &all, tail, folded)
}

/// A fresh copy of the subtree at `id`.
pub(super) fn deep_copy(b: &mut HirBody, id: HirId) -> HirId {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| {
        let mut map = rustc_hash::FxHashMap::default();
        for k in b.children(id).collect::<Vec<_>>() {
            map.insert(k, deep_copy(b, k));
        }
        let mut e = b.expr(id).clone();
        e.kind = map_ids(&e.kind, &|x| map.get(&x).copied().unwrap_or(x), &|l| l);
        let copy = b.push(e);
        // A mono clone writes its key into the copy too.
        if let Some((_, name)) = b.fn_key_sites.iter().find(|(site, _)| *site == id) {
            let name = name.clone();
            b.fn_key_sites.push((copy, name));
        }
        copy
    })
}

/// Statement `s`, a `let`, `return` or local store whose value is an `if`
/// or `match` holding a `return`, becomes that `if` / `match` with the
/// statement moved into each branch that yields a value: `return Ok(match ..)`
/// returns `Ok(v)` from each arm. `None` when `s` is another shape with a
/// `return` deeper in it.
fn push_into_branches(b: &mut HirBody, s: HirId) -> Option<()> {
    let span = b.expr(s).span;
    // The statement, its value, and that value under at most one wrapping
    // `Make` of one operand.
    let (value, wrap) = match b.expr(s).kind.clone() {
        HirKind::If { .. } | HirKind::Match { .. } => return Some(()),
        HirKind::Let { init: Some(v), .. } | HirKind::Return(Some(v)) => (v, None),
        HirKind::Assign { place, value } if matches!(b.expr(place).kind, HirKind::Local(_)) => (value, None),
        _ => return None,
    };
    let (inner, wrap) = match b.expr(value).kind.clone() {
        HirKind::Make { args, .. } if args.len() == 1 && matches!(b.expr(args[0]).kind, HirKind::If { .. } | HirKind::Match { .. }) => {
            (args[0], Some(value))
        }
        _ => (value, wrap),
    };
    if !has_return(b, inner) {
        return None;
    }
    // A value the statement converts (packed into a trait value) converts
    // where it stands, not in each branch.
    let target = match b.expr(s).kind {
        HirKind::Let { local, .. } => b.local(local).ty.clone(),
        HirKind::Assign { place, .. } => b.expr(place).ty.clone(),
        _ => b.ret.clone(),
    };
    if target.is_none() || target != b.expr(value).ty {
        return None;
    }
    let branches: Vec<HirId> = match b.expr(inner).kind.clone() {
        HirKind::If { cond, then, els: Some(e) } if !has_return(b, cond) => vec![then, e],
        HirKind::Match { scrutinee, arms } if !has_return(b, scrutinee) => arms.iter().map(|a| a.body).collect(),
        _ => return None,
    };
    let stmt = b.expr(s).clone();
    let mut new = Vec::new();
    for branch in branches {
        if exits(b, branch) {
            new.push(branch);
            continue;
        }
        let (stmts, t) = match b.expr(branch).kind.clone() {
            HirKind::Block { stmts, tail: Some(t) } => (stmts, t),
            HirKind::Block { .. } => return None,
            _ => (Vec::new(), branch),
        };
        // The branch's value in the statement's place, under its wrapper.
        let v = match wrap {
            Some(w) => {
                let mut m = b.expr(w).clone();
                let HirKind::Make { kind, .. } = m.kind else { unreachable!() };
                m.kind = HirKind::Make { kind, args: vec![t] };
                m.node = None;
                b.push(m)
            }
            None => t,
        };
        let mut st = stmt.clone();
        st.kind = match st.kind {
            HirKind::Let { local, .. } => HirKind::Let { local, init: Some(v) },
            HirKind::Return(_) => HirKind::Return(Some(v)),
            HirKind::Assign { place, .. } => HirKind::Assign { place: deep_copy(b, place), value: v },
            _ => unreachable!(),
        };
        let never = matches!(st.kind, HirKind::Return(_));
        let st = b.push(st);
        let (ty, tail, mut stmts) = if never { (Some(ty::never()), Some(st), stmts) } else { (Some(ty::unit()), None, stmts) };
        if !never {
            stmts.push(st);
        }
        new.push(push_block(b, stmts, tail, ty, span));
    }
    let mut k = 0;
    let kind = match b.expr(inner).kind.clone() {
        HirKind::If { cond, .. } => HirKind::If { cond, then: new[0], els: Some(new[1]) },
        HirKind::Match { scrutinee, mut arms } => {
            for arm in &mut arms {
                arm.body = new[k];
                k += 1;
            }
            HirKind::Match { scrutinee, arms }
        }
        _ => unreachable!(),
    };
    let returns = matches!(b.expr(s).kind, HirKind::Return(_));
    let e = &mut b.exprs[s.0 as usize];
    e.kind = kind;
    e.ty = Some(if returns { ty::never() } else { ty::unit() });
    Some(())
}

/// A branch block that ends in `return`, as a block that ends in its value.
fn fold_branch(b: &mut HirBody, branch: HirId, folded: &mut usize) -> Option<HirId> {
    match b.expr(branch).kind.clone() {
        HirKind::Block { stmts, tail } => fold_exit(b, &stmts, tail, folded),
        // `else if`: the branch is the `if` itself.
        HirKind::If { .. } => fold_exit(b, &[branch], None, folded),
        _ => None,
    }
}

/// `branch` (a block, an `else if`, or a bare `return` arm) ends in a
/// `return` on every path.
fn exits(b: &HirBody, branch: HirId) -> bool {
    let last = match &b.expr(branch).kind {
        HirKind::Block { stmts, tail } => tail.or_else(|| stmts.last().copied()),
        HirKind::If { .. } | HirKind::Return(_) => Some(branch),
        _ => return false,
    };
    last.is_some_and(|l| match &b.expr(l).kind {
        HirKind::Return(_) => true,
        HirKind::If { then, els: Some(e), .. } => exits(b, *then) && exits(b, *e),
        _ => false,
    })
}

/// Some `return` under `e`.
fn has_return(b: &HirBody, e: HirId) -> bool {
    let mut found = false;
    b.visit(e, &mut |x| found |= matches!(x.kind, HirKind::Return(_)));
    found
}

/// A match arm whose body is a bare expression with a call in it gets a
/// block around it, so its calls have a statement to hoist into, as an
/// arm written `{ ... }` does (`Bin(op, l, r) => apply(op, eval(l), eval(r))`).
/// So does an `else if`: its condition's calls hoist ahead of the inner
/// `if`, under the outer one's `else`, as they do in `else { if .. }`.
fn wrap_arms(b: &mut HirBody) {
    let has_call = |b: &HirBody, e: HirId| {
        let mut call = false;
        b.visit(e, &mut |x| call |= matches!(x.kind, HirKind::Call { .. }));
        call
    };
    for i in 0..b.exprs.len() {
        if let HirKind::If { els: Some(els), .. } = b.exprs[i].kind
            && matches!(b.expr(els).kind, HirKind::If { .. })
            && has_call(b, els)
        {
            let e = b.expr(els);
            let block = HirExpr { kind: HirKind::Block { stmts: Vec::new(), tail: Some(els) }, node: None, flags: HirFlags::default(), src: None, ..e.clone() };
            let id = b.push(block);
            let HirKind::If { els, .. } = &mut b.exprs[i].kind else {
                unreachable!()
            };
            *els = Some(id);
            continue;
        }
        let HirKind::Match { arms, .. } = &b.exprs[i].kind else {
            continue;
        };
        let bare: Vec<(usize, HirId)> = arms
            .iter()
            .enumerate()
            .filter(|(_, a)| !matches!(b.expr(a.body).kind, HirKind::Block { .. }))
            .filter(|(_, a)| has_call(b, a.body))
            .map(|(k, a)| (k, a.body))
            .collect();
        for (k, body) in bare {
            let e = b.expr(body);
            let block = HirExpr { kind: HirKind::Block { stmts: Vec::new(), tail: Some(body) }, node: None, flags: HirFlags::default(), src: None, ..e.clone() };
            let id = b.push(block);
            let HirKind::Match { arms, .. } = &mut b.exprs[i].kind else {
                unreachable!()
            };
            arms[k].body = id;
        }
    }
}

fn push_block(b: &mut HirBody, stmts: Vec<HirId>, tail: Option<HirId>, ty: Option<ty::Ty>, span: super::Span) -> HirId {
    b.push_new(HirKind::Block { stmts, tail }, ty, span)
}

/// Rewrite every eligible call site of `caller`. `callee_of(call)` names
/// the callee body and its [`Shape`] for a direct call the planner may
/// inline; `growth` caps how many nodes the rewrite may add. Returns the
/// body and the name and span of the callee at each site it inlined; `None`
/// when nothing was.
pub fn inline_calls<'a>(
    caller: &HirBody,
    callee_of: impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
    growth: usize,
    in_place: bool,
    opaque: impl Fn(HirId) -> bool,
) -> Option<(HirBody, Vec<(String, super::Span)>)> {
    // Defer thunks are planned against the caller's own statements. A
    // `#[realtime]` body's own entry defer (`realtime_exit(token)`, first
    // in its root) reads only its token, which no splice touches (#3186).
    let defers = caller.exprs.iter().filter(|e| matches!(e.kind, HirKind::Defer { .. })).count();
    if defers > usize::from(caller.realtime) {
        return None;
    }
    let mut body = caller.clone();
    wrap_arms(&mut body);
    let original = body.exprs.len();
    let mut b = Inliner {
        body,
        original,
        sites: 0,
        spliced: Vec::new(),
        clear: Vec::new(),
        inert: Vec::new(),
        in_place,
        opaque: &opaque,
    };
    // Only the blocks the body still reaches: a block an earlier round left
    // behind (`single_exit` rebuilds the blocks it folds) can share a
    // statement with a live one, and a temp's `let` hoisted into it would
    // never run.
    let mut live = vec![false; b.original];
    // Nodes in a loop's body: a spliced heap local there is rebound on
    // the next trip, as the loop's own locals are, and is not cleared.
    let mut looped = vec![false; b.original];
    let mut todo: Vec<(HirId, bool)> = b.body.root.into_iter().map(|r| (r, false)).collect();
    while let Some((id, in_loop)) = todo.pop() {
        if !std::mem::replace(&mut live[id.0 as usize], true) {
            looped[id.0 as usize] = in_loop;
            let e = b.body.expr(id);
            let inner = in_loop || matches!(e.kind, HirKind::Loop { .. } | HirKind::ForIn { .. }) && !e.flags.contains(HirFlags::ONCE);
            todo.extend(b.body.children(id).map(|c| (c, inner)));
        }
    }
    for (i, live) in live.into_iter().enumerate() {
        if b.body.exprs.len() - b.original > growth {
            break;
        }
        if !live {
            continue;
        }
        let HirKind::Block { stmts, tail } = b.body.exprs[i].kind.clone() else {
            continue;
        };
        let mut out = Vec::with_capacity(stmts.len());
        let here = looped[i];
        let callee_here = |id: HirId| callee_of(id).filter(|(_, shape)| here || !shape.looping || shape.small_loop() || shape.callback);
        for s in stmts {
            let s = b.statement(s, &callee_here, growth, &mut out);
            if let Some(s) = s {
                out.push(s);
            }
            // The spliced heap locals die with the statement that read them,
            // as they did when the callee returned.
            let mut clear = std::mem::take(&mut b.clear);
            let inert = std::mem::take(&mut b.inert);
            if !looped[i] {
                clear.extend(inert);
            }
            let returns = s.is_some_and(|s| matches!(b.body.expr(s).kind, HirKind::Return(_)));
            if !clear.is_empty() && !returns {
                let span = b.body.exprs[i].span;
                out.push(b.body.push_new(HirKind::Clear(clear), Some(ty::unit()), span));
            }
        }
        // A tail's calls hoist into the statements; the tail itself stays,
        // and its spliced locals live to the end of the frame.
        let tail = tail.and_then(|t| b.statement(t, &callee_here, growth, &mut out));
        b.clear.clear();
        b.inert.clear();
        b.body.exprs[i].kind = HirKind::Block { stmts: out, tail };
    }
    (!b.spliced.is_empty()).then_some((b.body, b.spliced))
}

struct Inliner<'o> {
    body: HirBody,
    /// Nodes before the rewrite; only these call sites are inlined.
    original: usize,
    sites: usize,
    /// Each inlined callee's name and span.
    spliced: Vec<(String, super::Span)>,
    /// Heap locals spliced into the current statement.
    clear: Vec<LocalId>,
    /// Those of [`Shape::loop_inert`] callees: cleared only outside loops.
    inert: Vec<LocalId>,
    /// Splice calls that cannot hoist where they stand, as a block value
    /// (see [`Inliner::in_place_site`]).
    in_place: bool,
    /// A call whose arguments do not run as written (a literal's `len`):
    /// nothing in them moves.
    opaque: &'o dyn Fn(HirId) -> bool,
}

/// Where the inlined call sits in its statement.
#[derive(Clone, Copy, PartialEq)]
enum Site {
    /// The statement is the call.
    Stmt,
    /// `let x = call` / `return call`: the result replaces the call operand.
    Direct,
    /// Deeper: the result goes through a temp.
    Nested,
}

impl Inliner<'_> {
    /// Inline the sites of statement `s`, pushing hoisted statements to
    /// `out`. Returns the statement to keep (`None` when it was the call
    /// and the callee has no result).
    fn statement<'a>(
        &mut self,
        s: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        growth: usize,
        out: &mut Vec<HirId>,
    ) -> Option<HirId> {
        // Walks recurse through here once per level of the tree.
        common::deep_stack(|| self.statement_level(s, callee_of, growth, out))
    }

    fn statement_level<'a>(
        &mut self,
        mut s: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        growth: usize,
        out: &mut Vec<HirId>,
    ) -> Option<HirId> {
        while self.body.exprs.len() - self.original <= growth {
            let Some((call, callee, shape, spills)) = self.site_in(s, callee_of) else {
                match self.in_place.then(|| self.in_place_site(s, callee_of, true)).flatten() {
                    Some((call, callee, shape)) => {
                        self.splice_in_place(call, callee, &shape);
                        continue;
                    }
                    None => break,
                }
            };
            let site = if call == s {
                Site::Stmt
            } else {
                match &self.body.expr(s).kind {
                    HirKind::Let { init: Some(i), .. } if *i == call => Site::Direct,
                    HirKind::Return(Some(v)) if *v == call => Site::Direct,
                    _ => Site::Nested,
                }
            };
            for a in spills {
                out.push(self.spill(a));
            }
            let mut hoisted = Vec::new();
            let result = self.splice(call, callee, &shape, site, &mut hoisted);
            // A parameter's `let` holds the call's argument, whose own calls
            // inline like any statement's.
            for h in hoisted {
                if let Some(h) = self.statement(h, callee_of, growth, out) {
                    out.push(h);
                }
            }
            match site {
                // The statement is gone; its result (if any) is the new one.
                Site::Stmt => s = result?,
                Site::Direct => {
                    let span = self.body.expr(call).span;
                    let value = result.unwrap_or_else(|| self.body.push_new(HirKind::Lit(Lit::Unit), Some(ty::unit()), span));
                    match &mut self.body.exprs[s.0 as usize].kind {
                        HirKind::Let { init: Some(i), .. } => *i = value,
                        HirKind::Return(Some(v)) => *v = value,
                        _ => unreachable!(),
                    }
                    self.tombstone(call);
                }
                Site::Nested => {}
            }
        }
        Some(s)
    }

    /// The first call in statement `s`, in evaluation order, that can be
    /// hoisted: every operand evaluated before it is pure, or may only trap
    /// and goes into a temp first (the returned operands, in order).
    fn site_in<'a>(
        &self,
        s: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
    ) -> Option<(HirId, &'a HirBody, Shape, Vec<HirId>)> {
        let b = &self.body;
        let root = match &b.expr(s).kind {
            HirKind::Let { init: Some(i), .. } => *i,
            HirKind::Return(Some(v)) => *v,
            HirKind::Assign { place, value } => {
                // The place is computed after the value only when it has
                // no effects of its own. `x op= e` is `x = x op e` here: its
                // read of the place is an operand of the value.
                match &b.expr(*place).kind {
                    HirKind::Local(_) => *value,
                    HirKind::Field { base, .. } if matches!(b.expr(*base).kind, HirKind::Local(_)) => *value,
                    // `a[i] = v` stores the value first, then reads the
                    // array and checks the index (`stack_store`,
                    // `heap_store`): with an array and an index that only
                    // read locals and their fields (`self.vals[self.slot]`,
                    // as a spliced method leaves them), nothing in the place
                    // runs ahead of `v`'s calls (#3186, #3682).
                    HirKind::Index { base, index, kind: IndexKind::Array }
                        if local_path(b, *base)
                            && (local_path(b, *index) || matches!(b.expr(*index).kind, HirKind::Lit(_))) =>
                    {
                        *value
                    }
                    _ => return None,
                }
            }
            _ => s,
        };
        // A nested call with a heap result stays a call (its value would
        // need a temp past the statement); a call around it still may
        // splice, its arguments bound ahead of it as they run.
        let mut kept = Vec::new();
        loop {
            let callee_of = |id: HirId| if kept.contains(&id) { None } else { callee_of(id) };
            let mut found = None;
            let mut spills = Vec::new();
            let _ = self.search(root, &callee_of, &mut found, &mut spills);
            match found {
                Some((call, _, shape)) if call != root && shape.heap_result => kept.push(call),
                found => return found.map(|(call, callee, shape)| (call, callee, shape, spills)),
            }
        }
    }

    /// Walk `e` in evaluation order. `Err` stops at an operand that is not
    /// pure, since a later call cannot move ahead of it. An operand that
    /// only may trap (int `+`, ...) goes to `spills`: evaluated into a temp
    /// first, it still traps before the call runs (coil-lang#856).
    fn search<'a>(
        &self,
        e: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        found: &mut Option<(HirId, &'a HirBody, Shape)>,
        spills: &mut Vec<HirId>,
    ) -> Result<(), ()> {
        // Walks recurse through here once per level of the tree.
        common::deep_stack(|| self.search_level(e, callee_of, found, spills))
    }

    fn search_level<'a>(
        &self,
        e: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        found: &mut Option<(HirId, &'a HirBody, Shape)>,
        spills: &mut Vec<HirId>,
    ) -> Result<(), ()> {
        let b = &self.body;
        let seq = |ids: &[HirId], found: &mut Option<_>, spills: &mut Vec<HirId>| -> Result<(), ()> {
            for &a in ids {
                self.search(a, callee_of, found, spills)?;
                if found.is_some() {
                    return Ok(());
                }
                if !self.pure(a) {
                    if !self.spillable(a) {
                        return Err(());
                    }
                    spills.push(a);
                }
            }
            Ok(())
        };
        match &b.expr(e).kind {
            HirKind::Lit(_) | HirKind::Local(_) => Ok(()),
            HirKind::Call { .. } if (self.opaque)(e) => Err(()),
            HirKind::Call { callee, args }
                if matches!(callee, Callee::Named { .. } | Callee::Method { .. } | Callee::Resolved(_))
                    || matches!(callee, Callee::Value(v) if matches!(b.expr(*v).kind, HirKind::Local(_))) =>
            {
                // A call's own arguments are bound in order ahead of the
                // spliced body, so they need not be pure; only a nested
                // call past an impure argument cannot move.
                let mark = spills.len();
                for &a in args {
                    let before = spills.len();
                    let nested = self.search(a, callee_of, found, spills);
                    if found.is_some() {
                        return Ok(());
                    }
                    if nested.is_err() {
                        spills.truncate(before);
                        break;
                    }
                    if !self.pure(a) {
                        if !self.spillable(a) {
                            break;
                        }
                        spills.push(a);
                    }
                }
                // The call's own arguments bind ahead of its body anyway.
                spills.truncate(mark);
                if (e.0 as usize) < self.original
                    && let Some((callee, shape)) = callee_of(e)
                    && callee.params.len() == args.len()
                {
                    *found = Some((e, callee, shape));
                    return Ok(());
                }
                Err(())
            }
            HirKind::Bin { lhs, rhs, .. } => seq(&[*lhs, *rhs], found, spills),
            HirKind::Index { base, index, .. } => seq(&[*base, *index], found, spills),
            HirKind::Make { args, .. } => seq(args, found, spills),
            HirKind::Un { operand: x, .. } | HirKind::Cast { value: x } | HirKind::Field { base: x, .. } => {
                self.search(*x, callee_of, found, spills)
            }
            // A copy-on-write op runs on what its operand left.
            HirKind::Builtin { op: Builtin::Cow { .. }, args } => seq(args, found, spills),
            // The scrutinee or condition runs first; the arms and branches
            // are not pure, which the enclosing operand checks.
            HirKind::Match { scrutinee: x, .. } | HirKind::If { cond: x, .. } => {
                self.search(*x, callee_of, found, spills)
            }
            _ if self.pure(e) => Ok(()),
            _ => Err(()),
        }
    }

    /// The first call evaluated with no operand below it in statement `s`
    /// (an operand the hoisting in [`Inliner::site_in`] cannot move ahead
    /// of: past an effect, under `&&` / `||`, ...), whose callee then runs
    /// in place as a block value: its parameters' `let`s and statements,
    /// then its result. Above live operands (`zero` false) only an
    /// [`Inliner::expression_only`] callee splices, as its result
    /// expression (a rule from the stack IL, whose `let`s needed an empty
    /// operand stack; MIR lowering takes a binding inside any operand).
    fn in_place_site<'a>(
        &self,
        s: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        zero: bool,
    ) -> Option<(HirId, &'a HirBody, Shape)> {
        // Walks recurse through here once per level of the tree.
        common::deep_stack(|| self.in_place_site_level(s, callee_of, zero))
    }

    fn in_place_site_level<'a>(
        &self,
        s: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
        zero: bool,
    ) -> Option<(HirId, &'a HirBody, Shape)> {
        let b = &self.body;
        let scalar = |e: HirId| b.expr(e).ty.as_ref().and_then(super::classify::primitive).is_some();
        let at = |x: HirId, zero: bool| self.in_place_site(x, callee_of, zero);
        match &b.expr(s).kind {
            HirKind::Call { callee, args }
                if (matches!(callee, Callee::Named { .. } | Callee::Method { .. } | Callee::Resolved(_))
                    || matches!(callee, Callee::Value(v) if matches!(b.expr(*v).kind, HirKind::Local(_))))
                    && (s.0 as usize) < self.original
                && let Some((callee, shape)) = callee_of(s)
                && callee.params.len() == args.len()
                && (zero || self.expression_only(callee, &shape, args)) =>
            {
                Some((s, callee, shape))
            }
            HirKind::Let { init: Some(x), .. } | HirKind::Return(Some(x)) => at(*x, zero),
            HirKind::Assign { place, value } if matches!(b.expr(*place).kind, HirKind::Local(_)) => at(*value, zero),
            HirKind::Logic { lhs, rhs, .. } => at(*lhs, zero).or_else(|| at(*rhs, zero)),
            HirKind::Un { operand: x, .. } | HirKind::Cast { value: x } if scalar(s) && scalar(*x) => at(*x, zero),
            HirKind::Bin { op, lhs, rhs }
                if !matches!(op, BinOp::Overloaded(_) | BinOp::StrConcat) && scalar(*lhs) && scalar(*rhs) =>
            {
                at(*lhs, zero).or_else(|| at(*rhs, false))
            }
            HirKind::If { cond: x, .. } | HirKind::Match { scrutinee: x, .. } if zero => {
                at(*x, true).or_else(|| self.operands(s, callee_of))
            }
            // A block spliced in place: its statements run in turn.
            HirKind::Block { stmts, tail } if (s.0 as usize) >= self.original => {
                stmts.iter().chain(tail).find_map(|&x| at(x, zero))
            }
            HirKind::Lambda { .. } | HirKind::Defer { .. } => None,
            // An original block's statements are inlined as its own.
            HirKind::Block { .. } | HirKind::Loop { .. } => None,
            _ => self.operands(s, callee_of),
        }
    }

    /// [`Inliner::in_place_site`] in the operands of `e`, above live ones.
    fn operands<'a>(
        &self,
        e: HirId,
        callee_of: &impl Fn(HirId) -> Option<(&'a HirBody, Shape)>,
    ) -> Option<(HirId, &'a HirBody, Shape)> {
        self.body.children(e)
            .into_iter()
            .find_map(|x| self.in_place_site(x, callee_of, false))
    }

    /// `callee` splices as its result expression alone: no statements, and
    /// every argument stands in for its parameter. That runs above any
    /// operands, as the call did.
    fn expression_only(&self, callee: &HirBody, shape: &Shape, args: &[HirId]) -> bool {
        shape.stmts.is_empty()
            && shape.result.is_some()
            && shape.heap_locals.iter().all(|l| callee.params.contains(l))
            && callee.params.iter().zip(args).all(|(&p, &a)| self.stands_in(callee, p, a))
    }

    /// A literal or local argument `a` stands in for its parameter `p` when
    /// the callee never rebinds `p` and the argument is not packed into a
    /// trait object there: the pack is keyed on the argument's node, which
    /// a substitution drops (#2839).
    fn stands_in(&self, callee: &HirBody, p: LocalId, a: HirId) -> bool {
        let arg = self.body.expr(a);
        let packed = packs(&callee.locals[p.0 as usize].ty, &arg.ty);
        matches!(arg.kind, HirKind::Lit(_) | HirKind::Local(_)) && !packed && !rebinds(callee, p)
    }

    /// Splice `callee` in for `call` as a block value in the call's place:
    /// see [`Inliner::in_place_site`].
    fn splice_in_place(&mut self, call: HirId, callee: &HirBody, shape: &Shape) {
        let span = self.body.expr(call).span;
        let mut stmts = Vec::new();
        let result = self.splice(call, callee, shape, Site::Direct, &mut stmts);
        let tail = result.unwrap_or_else(|| self.body.push_new(HirKind::Lit(Lit::Unit), Some(ty::unit()), span));
        // The call's node becomes the block (or the bare result), so its
        // parent still reads it. A result packed into the call's trait
        // object stays a node of its own: its pack is keyed on it (#1757).
        let packed = packs(&self.body.expr(call).ty, &self.body.expr(tail).ty);
        // A bare result keeps its place in the callee's scope, so a trap in
        // it names the callee's frame (#2887).
        // A bare result that is itself a call stays a node of its own: the
        // call's node would otherwise read as the original site again and
        // splice its old callee a second time, over the new call's
        // arguments (#3085).
        let (kind, place) = if stmts.is_empty() && !packed && !matches!(self.body.expr(tail).kind, HirKind::Call { .. }) {
            let t = self.body.expr(tail);
            let (kind, place) = (t.kind.clone(), (t.src.unwrap_or(t.span), t.scope));
            self.tombstone(tail);
            (kind, Some(place))
        } else {
            (HirKind::Block { stmts, tail: Some(tail) }, None)
        };
        let e = &mut self.body.exprs[call.0 as usize];
        e.kind = kind;
        e.node = None;
        // Its span stays the call's: side tables find the node by it.
        if let Some((src, scope)) = place {
            (e.src, e.scope) = (Some(src), scope);
        }
    }

    /// Reads only locals and literals, with no effect and no trap.
    fn pure(&self, e: HirId) -> bool {
        match &self.body.expr(e).kind {
            HirKind::Lit(_) | HirKind::Local(_) => true,
            HirKind::Bin { op, lhs, rhs } => {
                !super::op_may_trap(&self.body, e) && !matches!(op, BinOp::Overloaded(_)) && self.pure(*lhs) && self.pure(*rhs)
            }
            HirKind::Un { operand, .. } => !super::op_may_trap(&self.body, e) && self.pure(*operand),
            _ => false,
        }
    }

    /// Reads only locals and literals, with no effect, but int arithmetic
    /// that may trap: a call cannot run before it, but it can run first
    /// into a temp ([`Inliner::spill`]).
    fn spillable(&self, e: HirId) -> bool {
        match &self.body.expr(e).kind {
            HirKind::Lit(_) | HirKind::Local(_) => true,
            HirKind::Bin { op, lhs, rhs } => {
                !matches!(op, BinOp::Overloaded(_)) && self.spillable(*lhs) && self.spillable(*rhs)
            }
            HirKind::Un { operand, .. } => self.spillable(*operand),
            // A scalar element of a local array: read into a temp, its
            // bounds check still runs before the call (#3186).
            HirKind::Index { base, index, kind: IndexKind::Array } => {
                matches!(self.body.expr(*base).kind, HirKind::Local(_))
                    && self.body.expr(e).ty.as_ref().and_then(super::classify::primitive).is_some()
                    && self.spillable(*index)
            }
            _ => false,
        }
    }

    /// `let t = e;` for the hoisted statements, with `e`'s node now reading
    /// `t`, so `e` (and its trap) runs before the call that hoists.
    fn spill(&mut self, e: HirId) -> HirId {
        let moved = self.body.expr(e).clone();
        let local = LocalId(self.body.locals.len() as u32);
        self.body.locals.push(HirLocal {
            name: format!("__inl_spill{}", local.0),
            ty: moved.ty.clone(),
            kind: LocalKind::Temp,
            captured: false,
            borrow: false,
        });
        let span = moved.span;
        let init = HirId(self.body.exprs.len() as u32);
        self.body.exprs.push(moved);
        let node = &mut self.body.exprs[e.0 as usize];
        node.kind = HirKind::Local(local);
        node.node = None;
        node.flags = HirFlags::default();
        self.body.push_new(HirKind::Let { local, init: Some(init) }, Some(ty::unit()), span)
    }

    /// Splice `callee` in for `call`: hoisted statements go to `out`. For
    /// [`Site::Stmt`] and [`Site::Direct`] returns the result node, which
    /// the caller puts in place of the statement or the operand.
    fn splice(&mut self, call: HirId, callee: &HirBody, shape: &Shape, site: Site, out: &mut Vec<HirId>) -> Option<HirId> {
        self.sites += 1;
        self.spliced.push((callee.name.clone(), callee.span));
        // Unique across rounds: the caller's locals so far.
        let tag = self.body.locals.len();
        let off = self.body.exprs.len() as u32;
        let loff = self.body.locals.len() as u32;
        let span = self.body.expr(call).span;
        let HirKind::Call { args, .. } = self.body.expr(call).kind.clone() else {
            unreachable!()
        };
        // A literal or local argument stands in for its parameter
        // ([`Inliner::stands_in`]).
        let subst: Vec<Option<HirKind>> = callee
            .params
            .iter()
            .zip(&args)
            .map(|(&p, &a)| self.stands_in(callee, p, a).then(|| self.body.expr(a).kind.clone()))
            .collect();
        for l in &callee.locals {
            self.body.locals.push(HirLocal {
                name: format!("__inl{tag}_{}", l.name),
                ty: l.ty.clone(),
                kind: if l.kind == LocalKind::Param { LocalKind::Let } else { l.kind },
                captured: l.captured,
                borrow: false,
            });
        }
        // The spliced nodes are in a scope of their own, at the call (#2578);
        // the callee's own scopes nest in it.
        let call_scope = self.body.expr(call).scope;
        // A foreign callee's place is known only with its file; a lambda of
        // this module called in such code names this one.
        let file = shape.file;
        let at_call = shape.foreign && file.is_none();
        let ret = match shape.ret.or(shape.result) {
            Some(r) if !at_call => callee.expr(r).src.unwrap_or(callee.expr(r).span),
            _ => span,
        };
        // A call in another module's spliced code is where that code has it.
        let in_file = (call_scope as usize).checked_sub(1).and_then(|k| self.body.inline_scopes.get(k)).is_some_and(|s| s.file.is_some());
        let at = self.body.expr(call).src.filter(|_| in_file).unwrap_or(span);
        self.body.inline_scopes.push(HirInlineScope { callee: shape.frame.clone().unwrap_or_else(|| callee.name.clone()), call: at, call_scope, ret, at_call, file });
        let here = self.body.inline_scopes.len() as u32;
        let soff = here;
        for inner in &callee.inline_scopes {
            let call_scope = if inner.call_scope == 0 { here } else { inner.call_scope + soff };
            // Its call is in the callee's code, so in the callee's file.
            let file = inner.file.or(file);
            self.body.inline_scopes.push(HirInlineScope { call_scope, file, ..inner.clone() });
        }
        let scope_of = |k: u32| if k == 0 { here } else { k + soff };
        let param_of = |l: LocalId| callee.params.iter().position(|&p| p == l);
        for e in &callee.exprs {
            let kind = match &e.kind {
                HirKind::Local(l) => match param_of(*l).and_then(|k| subst[k].clone()) {
                    Some(arg) => arg,
                    None => match shape.outer.iter().find(|(inner, _)| inner == l) {
                        Some(&(_, outer)) => HirKind::Local(outer),
                        None => HirKind::Local(LocalId(l.0 + loff)),
                    },
                },
                k => remap(k, off, loff),
            };
            let (span, node, src) = if shape.foreign { (span, None, Some(e.src.unwrap_or(e.span))) } else { (e.span, e.node, e.src) };
            self.body.exprs.push(HirExpr { kind, span, node, src, scope: scope_of(e.scope), ..e.clone() });
        }
        // A substituted parameter has no slot of its own.
        let substituted = |l: &LocalId| param_of(*l).is_some_and(|k| subst[k].is_some());
        let heap = shape.heap_locals.iter().filter(|l| !substituted(l)).map(|l| LocalId(l.0 + loff));
        if shape.loop_inert {
            self.inert.extend(heap);
        } else {
            self.clear.extend(heap);
        }
        let mut hoisted = Vec::new();
        for (k, (&p, &a)) in callee.params.iter().zip(&args).enumerate() {
            if subst[k].is_some() {
                self.tombstone(a);
            } else {
                let local = LocalId(p.0 + loff);
                // A local argument the callee writes through is the
                // caller's object, as `let m = mut a` borrows it (#3409).
                if matches!(self.body.expr(a).kind, HirKind::Local(_)) && rebinds(callee, p) {
                    self.body.locals[local.0 as usize].borrow = true;
                }
                let bind = self.body.push_new(HirKind::Let { local, init: Some(a) }, Some(ty::unit()), span);
                self.body.exprs[bind.0 as usize].scope = call_scope;
                self.body.exprs[bind.0 as usize].src = (at != span).then_some(at);
                hoisted.push(bind);
            }
        }
        hoisted.extend(shape.stmts.iter().map(|s| HirId(s.0 + off)));
        if let Some(root) = callee.root {
            self.tombstone(HirId(root.0 + off));
        }
        if let Some(r) = shape.ret {
            self.tombstone(HirId(r.0 + off));
        }
        let result = shape.result.map(|r| HirId(r.0 + off));
        out.extend(hoisted);
        match site {
            Site::Stmt => {
                self.tombstone(call);
                result
            }
            Site::Direct => result,
            Site::Nested => {
                match result {
                    Some(r) => {
                        let ty = self.body.expr(call).ty.clone();
                        let local = LocalId(self.body.locals.len() as u32);
                        self.body.locals.push(HirLocal {
                            name: format!("__inl{tag}_ret"),
                            ty,
                            kind: LocalKind::Temp,
                            captured: false,
                            borrow: false,
                        });
                        let bind = self.body.push_new(HirKind::Let { local, init: Some(r) }, Some(ty::unit()), span);
                        self.body.exprs[bind.0 as usize].scope = call_scope;
                        self.body.exprs[bind.0 as usize].src = (at != span).then_some(at);
                        out.push(bind);
                        self.body.exprs[call.0 as usize].kind = HirKind::Local(local);
                    }
                    None => self.body.exprs[call.0 as usize].kind = HirKind::Lit(Lit::Unit),
                }
                None
            }
        }
    }

    /// An orphaned node: whole-arena scans (field-only bases, stack arrays,
    /// assigned locals) must not see what it used to read.
    fn tombstone(&mut self, id: HirId) {
        let e = &mut self.body.exprs[id.0 as usize];
        e.kind = HirKind::Lit(Lit::Unit);
        e.ty = Some(ty::unit());
        e.layout = crate::layout::Layout::Word;
        e.node = None;
    }

}

/// Whether a value of type `from` is packed where type `to` is read: `to`
/// is a bare-class existential (`Sum`, a `[value, dictionary]` pack) and
/// `from` is not that same one. A trait value of another trait (a `Port`
/// read as its supertrait `Sink`) is packed again, its pack the value.
fn packs(to: &Option<ty::Ty>, from: &Option<ty::Ty>) -> bool {
    let class = |t: &Option<ty::Ty>| match t.as_ref().map(ty::strip_readonly) {
        Some(ty::Ty::Existential { class }) => Some(class.clone()),
        _ => None,
    };
    class(to).is_some_and(|to| class(from).is_none_or(|from| from != to))
}

/// Whether `callee` assigns parameter `p` or a place rooted at it by index.
fn value_ty(t: &Option<ty::Ty>) -> bool {
    matches!(t, Some(ty::Ty::Array { .. } | ty::Ty::Tuple(_) | ty::Ty::Record { .. }))
}

/// Whether every use of the value-typed parameter `p` reads a non-value
/// element or field out of it (`xs[i]`, `p.x`), so a copy of the argument
/// behaves like the shared original.
fn reads_only(callee: &HirBody, p: LocalId) -> bool {
    let mut parent = vec![None; callee.exprs.len()];
    for i in 0..callee.exprs.len() {
        for c in callee.children(HirId(i as u32)) {
            parent[c.0 as usize] = Some(HirId(i as u32));
        }
    }
    let written = |id: HirId| {
        parent[id.0 as usize].is_some_and(|q| match &callee.expr(q).kind {
            HirKind::Assign { place, .. } | HirKind::Append { base: place, .. } => *place == id,
            _ => false,
        })
    };
    callee.exprs.iter().enumerate().all(|(i, e)| {
        if e.kind != HirKind::Local(p) {
            return true;
        }
        let mut at = HirId(i as u32);
        loop {
            match parent[at.0 as usize].map(|q| (q, &callee.expr(q).kind)) {
                Some((q, HirKind::Index { base, .. } | HirKind::Field { base, .. })) if *base == at => {
                    if written(q) {
                        return false;
                    }
                    if !value_ty(&callee.expr(q).ty) {
                        return true;
                    }
                    at = q;
                }
                _ => return false,
            }
        }
    })
}

pub fn rebinds(callee: &HirBody, p: LocalId) -> bool {
    let rooted = |mut place: HirId| loop {
        match &callee.expr(place).kind {
            HirKind::Local(l) => return *l == p,
            HirKind::Index { base, .. } => place = *base,
            _ => return false,
        }
    };
    callee.exprs.iter().any(|e| match &e.kind {
        HirKind::Assign { place, .. } | HirKind::Append { base: place, .. } => rooted(*place),
        _ => false,
    })
}

/// `e` reads a local, or a field of a local's object (`self.map.vals`):
/// no effect and no trap.
fn local_path(b: &HirBody, mut e: HirId) -> bool {
    loop {
        match &b.expr(e).kind {
            HirKind::Local(_) => return true,
            HirKind::Field { base, .. } => e = *base,
            _ => return false,
        }
    }
}

/// `kind` with every child id shifted by `off` and local by `loff`.
fn remap(kind: &HirKind, off: u32, loff: u32) -> HirKind {
    map_ids(kind, &|id| HirId(id.0 + off), &|id| LocalId(id.0 + loff))
}

/// `kind` with each expression id passed through `hf` and each local
/// through `lf` (a lambda's body, another body, stays as it is).
pub(crate) fn map_ids(kind: &HirKind, hf: &dyn Fn(HirId) -> HirId, lf: &dyn Fn(LocalId) -> LocalId) -> HirKind {
    let h = |id: &HirId| hf(*id);
    let l = |id: &LocalId| lf(*id);
    let hs = |ids: &[HirId]| ids.iter().map(h).collect::<Vec<_>>();
    match kind {
        HirKind::Lit(_) | HirKind::Global { .. } | HirKind::Break | HirKind::Continue | HirKind::Unsupported(_) => {
            kind.clone()
        }
        HirKind::Local(x) => HirKind::Local(l(x)),
        HirKind::Clear(xs) => HirKind::Clear(xs.iter().map(l).collect()),
        HirKind::Field { base, name } => HirKind::Field {
            base: h(base),
            name: name.clone(),
        },
        HirKind::Index { base, index, kind } => HirKind::Index {
            base: h(base),
            index: h(index),
            kind: *kind,
        },
        HirKind::Bin { op, lhs, rhs } => HirKind::Bin {
            op: *op,
            lhs: h(lhs),
            rhs: h(rhs),
        },
        HirKind::Logic { and, lhs, rhs } => HirKind::Logic {
            and: *and,
            lhs: h(lhs),
            rhs: h(rhs),
        },
        HirKind::Un { op, operand } => HirKind::Un {
            op: *op,
            operand: h(operand),
        },
        HirKind::Cast { value } => HirKind::Cast { value: h(value) },
        HirKind::Call { callee, args } => HirKind::Call {
            callee: match callee {
                Callee::Value(v) => Callee::Value(h(v)),
                c => c.clone(),
            },
            args: hs(args),
        },
        HirKind::Named { name, value } => HirKind::Named {
            name: name.clone(),
            value: h(value),
        },
        HirKind::Spread(v) => HirKind::Spread(h(v)),
        HirKind::Make { kind, args } => HirKind::Make {
            kind: kind.clone(),
            args: hs(args),
        },
        HirKind::Block { stmts, tail } => HirKind::Block {
            stmts: hs(stmts),
            tail: tail.as_ref().map(h),
        },
        HirKind::Let { local, init } => HirKind::Let {
            local: l(local),
            init: init.as_ref().map(h),
        },
        HirKind::LetPat { pat, init } => HirKind::LetPat {
            pat: map_pat(pat, lf),
            init: h(init),
        },
        HirKind::Assign { place, value } => HirKind::Assign {
            place: h(place),
            value: h(value),
        },
        HirKind::Append { base, value } => HirKind::Append {
            base: h(base),
            value: h(value),
        },
        HirKind::If { cond, then, els } => HirKind::If {
            cond: h(cond),
            then: h(then),
            els: els.as_ref().map(h),
        },
        HirKind::Loop { body } => HirKind::Loop { body: h(body) },
        HirKind::ForIn {
            pat,
            iterable,
            body,
            kind,
        } => HirKind::ForIn {
            pat: map_pat(pat, lf),
            iterable: h(iterable),
            body: h(body),
            kind: kind.clone(),
        },
        HirKind::Return(v) => HirKind::Return(v.as_ref().map(h)),
        HirKind::Match { scrutinee, arms } => HirKind::Match {
            scrutinee: h(scrutinee),
            arms: arms
                .iter()
                .map(|a| HirArm {
                    pat: map_pat(&a.pat, lf),
                    body: h(&a.body),
                })
                .collect(),
        },
        HirKind::Lambda { body } => HirKind::Lambda { body: *body },
        HirKind::Yield { value, from, zero } => HirKind::Yield {
            value: h(value),
            from: *from,
            zero: zero.as_ref().map(h),
        },
        HirKind::Resume { handle, value, zero } => HirKind::Resume {
            handle: h(handle),
            value: value.as_ref().map(h),
            zero: zero.as_ref().map(h),
        },
        HirKind::Defer { captures, body } => HirKind::Defer {
            captures: captures.iter().map(|c| c.as_ref().map(l)).collect(),
            body: h(body),
        },
        HirKind::Builtin { op, args } => HirKind::Builtin { op: *op, args: hs(args) },
    }
}

fn map_pat(pat: &HirPat, lf: &dyn Fn(LocalId) -> LocalId) -> HirPat {
    let fields = |fs: &[(String, HirPat)]| fs.iter().map(|(n, p)| (n.clone(), map_pat(p, lf))).collect();
    match pat {
        HirPat::Wild | HirPat::Int(_) => pat.clone(),
        HirPat::Bind(l) => HirPat::Bind(lf(*l)),
        HirPat::Variant {
            enum_name,
            variant,
            tag,
            fields: f,
        } => HirPat::Variant {
            enum_name: enum_name.clone(),
            variant: variant.clone(),
            tag: *tag,
            fields: match f {
                HirPatFields::Unit => HirPatFields::Unit,
                HirPatFields::Tuple(ps) => HirPatFields::Tuple(ps.iter().map(|p| map_pat(p, lf)).collect()),
                HirPatFields::Record(fs) => HirPatFields::Record(fields(fs)),
            },
        },
        HirPat::Tuple(ps) => HirPat::Tuple(ps.iter().map(|p| map_pat(p, lf)).collect()),
        HirPat::Record(fs) => HirPat::Record(fields(fs)),
    }
}

/// Locals of `body` that hold one value for the whole body: parameters, and
/// `let`s outside every loop, that nothing assigns. A pure call whose
/// arguments are these (or literals) computes the same value on every trip
/// of a loop, so LICM hoists it.
pub fn invariant_locals(body: &HirBody) -> rustc_hash::FxHashSet<LocalId> {
    let mut varying = rustc_hash::FxHashSet::default();
    let mut lets = Vec::new();
    let mut todo: Vec<(HirId, bool)> = body.root.into_iter().map(|r| (r, false)).collect();
    while let Some((id, in_loop)) = todo.pop() {
        match &body.expr(id).kind {
            HirKind::Assign { place, .. } | HirKind::Append { base: place, .. } => {
                if let HirKind::Local(l) = body.expr(*place).kind {
                    varying.insert(l);
                }
            }
            HirKind::Let { local, .. } => {
                if in_loop {
                    varying.insert(*local);
                } else {
                    lets.push(*local);
                }
            }
            _ => {}
        }
        let inner = in_loop || matches!(body.expr(id).kind, HirKind::Loop { .. } | HirKind::ForIn { .. });
        todo.extend(body.children(id).map(|c| (c, inner)));
    }
    body.params
        .iter()
        .copied()
        .chain(lets)
        .filter(|l| !varying.contains(l) && !body.local(*l).captured)
        .collect()
}

/// `id` computes one value for the whole body: literals and
/// [`invariant_locals`] under operators.
pub fn invariant_expr(body: &HirBody, id: HirId, invariant: &rustc_hash::FxHashSet<LocalId>) -> bool {
    match &body.expr(id).kind {
        HirKind::Lit(_) => true,
        HirKind::Local(l) => invariant.contains(l),
        HirKind::Bin { lhs, rhs, .. } => invariant_expr(body, *lhs, invariant) && invariant_expr(body, *rhs, invariant),
        HirKind::Un { operand, .. } => invariant_expr(body, *operand, invariant),
        HirKind::Cast { value } => invariant_expr(body, *value, invariant),
        HirKind::Make { kind: super::MakeKind::Range { .. }, args } => args.iter().all(|&a| invariant_expr(body, a, invariant)),
        _ => false,
    }
}

/// Most trips a callee's loop may run for the callee to inline. A longer
/// loop pays for its call many times over, and keeps its own body: its tier,
/// its SIMD form, and invariants hoisted once per call.
pub const SHORT_TRIPS: i64 = 16;

/// Whether every loop of `callee` is short: bounded by a literal of at most
/// [`SHORT_TRIPS`] or by a parameter nothing writes. `Some` lists those
/// parameters; a call inlines only when it passes each one such a literal.
pub fn short_loops(callee: &HirBody) -> Option<Vec<usize>> {
    let mut params = Vec::new();
    let bound = |id: HirId, params: &mut Vec<usize>| -> bool {
        match callee.expr(id).kind {
            HirKind::Lit(Lit::Int(k)) => k <= SHORT_TRIPS,
            HirKind::Local(l) => match callee.params.iter().position(|&p| p == l) {
                Some(k) if !rebinds(callee, l) => {
                    params.push(k);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    };
    for e in &callee.exprs {
        match &e.kind {
            HirKind::Loop { body } => {
                // `while i < K`: the loop opens with `if i < K { .. } else { break }`.
                let HirKind::Block { stmts, .. } = &callee.expr(*body).kind else { return None };
                let HirKind::If { cond, els: Some(els), .. } = callee.expr(*stmts.first()?).kind else { return None };
                if !matches!(callee.expr(els).kind, HirKind::Break) {
                    return None;
                }
                let HirKind::Bin { op, lhs, rhs } = callee.expr(cond).kind else { return None };
                let k = match op {
                    BinOp::Lt | BinOp::Le => rhs,
                    BinOp::Gt | BinOp::Ge => lhs,
                    _ => return None,
                };
                if !bound(k, &mut params) {
                    return None;
                }
            }
            HirKind::ForIn { iterable, .. } => {
                let HirKind::Make { kind: super::MakeKind::Range { .. }, args } = &callee.expr(*iterable).kind else { return None };
                if !bound(*args.last()?, &mut params) {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(params)
}

/// `callee` as a call with constant arguments runs it: each parameter at
/// `consts` that the callee never writes reads as its literal. `None` when
/// none could be bound, or a lambda in the callee might capture one.
pub fn bind_params(callee: &HirBody, consts: &[(usize, Lit)]) -> Option<HirBody> {
    if callee.exprs.iter().any(|e| matches!(e.kind, HirKind::Lambda { .. })) {
        return None;
    }
    let mut out = callee.clone();
    let mut bound = false;
    for (k, lit) in consts {
        let Some(&p) = callee.params.get(*k) else { continue };
        if rebinds(callee, p) {
            continue;
        }
        for e in &mut out.exprs {
            if matches!(e.kind, HirKind::Local(l) if l == p) {
                e.kind = HirKind::Lit(lit.clone());
                bound = true;
            }
        }
    }
    bound.then_some(out)
}

/// Blank the nodes no longer reachable from `body`'s root (an arm or a
/// branch a fold dropped), so [`inlinable`] neither charges nor refuses
/// code that cannot run.
pub fn blank_unreachable(body: &mut HirBody) {
    let Some(root) = body.root else { return };
    // Statements after one that always exits never run: a block cut there
    // (its exiting nested blocks spliced in, so the exit is its own last
    // statement, as a folded `if true { return a; }` leaves it).
    for i in 0..body.exprs.len() {
        let HirKind::Block { stmts, tail } = &body.exprs[i].kind else { continue };
        let all: Vec<HirId> = stmts.iter().chain(tail).copied().collect();
        let mut kept = Vec::new();
        let mut cut = false;
        for s in all {
            flatten_exit(body, s, &mut kept);
            if kept.last().is_some_and(|&k| exits_always(body, k)) {
                cut = true;
                break;
            }
        }
        if cut {
            body.exprs[i].kind = HirKind::Block { stmts: kept, tail: None };
        }
    }
    blank_orphans(body, root);
}

/// Blank the nodes not reachable from `root`: what a query that scans the
/// whole arena reads is then only code that can run.
pub fn blank_orphans(body: &mut HirBody, root: HirId) {
    let live = reachable(body, root);
    for (e, live) in body.exprs.iter_mut().zip(live) {
        if !live {
            e.kind = HirKind::Lit(Lit::Unit);
        }
    }
}

/// Blank the subtree at `id`, which nothing reads any more.
pub(super) fn blank_tree(body: &mut HirBody, id: HirId) {
    let mut dead = Vec::new();
    body.visit_ids(id, &mut |x| dead.push(x));
    for x in dead {
        body.exprs[x.0 as usize].kind = HirKind::Lit(Lit::Unit);
    }
}

/// `body` with its orphans blanked ([`blank_orphans`]), when it has any.
pub fn without_orphans(body: &HirBody, root: HirId) -> Option<HirBody> {
    let live = reachable(body, root);
    let blank = HirKind::Lit(Lit::Unit);
    if body.exprs.iter().zip(&live).all(|(e, &live)| live || e.kind == blank) {
        return None;
    }
    let mut out = body.clone();
    for (e, live) in out.exprs.iter_mut().zip(live) {
        if !live {
            e.kind = blank.clone();
        }
    }
    Some(out)
}

/// Which nodes `root` reaches.
fn reachable(body: &HirBody, root: HirId) -> Vec<bool> {
    let mut live = vec![false; body.exprs.len()];
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if std::mem::replace(&mut live[id.0 as usize], true) {
            continue;
        }
        stack.extend(body.children(id));
    }
    live
}

/// Push `s` onto `out`, a nested block that always exits as its own
/// statements.
fn flatten_exit(body: &HirBody, s: HirId, out: &mut Vec<HirId>) {
    match &body.expr(s).kind {
        HirKind::Block { stmts, tail } if exits_always(body, s) => {
            for &k in stmts.iter().chain(tail) {
                flatten_exit(body, k, out);
            }
        }
        _ => out.push(s),
    }
}

/// `id` never completes normally: a `return`, `break` or `continue`, a
/// block ending in one, or an `if` whose branches both are.
fn exits_always(body: &HirBody, id: HirId) -> bool {
    match &body.expr(id).kind {
        HirKind::Return(_) | HirKind::Break | HirKind::Continue => true,
        HirKind::Block { stmts, tail } => stmts.iter().chain(tail).any(|&k| exits_always(body, k)),
        HirKind::If { then, els: Some(els), .. } => exits_always(body, *then) && exits_always(body, *els),
        _ => false,
    }
}

#[test]
fn lifecycle_methods_require_a_call_even_with_an_unlimited_budget() {
    use crate::typechecking::infer::Checker;

    // Compare equally small methods without executing a callback.
    let ast = parser::Pratt::default().parse(
        "class Item { pub id: int, } impl Item { fn drop() {} pub fn touch() {} }"
    ).expect("parse");
    let mut checker = Checker::new();
    let _ = checker.check_program(&ast);
    let module = super::build_module(&checker, &checker.typed_sidecar(), "", &ast);
    let method = |name: &str| module.bodies.iter().find(|b| b.name == name).expect("method");
    assert!(inlinable(method("Item::touch"), usize::MAX).is_ok());
    assert_eq!(inlinable(method("Item::drop"), usize::MAX).unwrap_err(), "finalizer");
}
