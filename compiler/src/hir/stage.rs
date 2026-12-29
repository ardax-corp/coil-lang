//! Staging: move an operand the lowering cannot emit where it sits into a
//! temp bound just before its statement.
//!
//! An assignment or `x++` used as a value lowers as statements ahead of
//! its own, and so does an index with an effect in a compound assignment's
//! place. Staging rewrites `s(.. e ..)` to `let t = e; s(.. t ..)`, which
//! keeps the evaluation order as long as every operand evaluated before
//! `e` is a pure read, the same condition typed inlining hoists a call
//! under.

use super::{BinOp, Callee, HirBody, HirExpr, HirFlags, HirId, HirKind, HirLocal, LocalId, LocalKind};
use crate::typechecking::ty;

/// `body` with `target` evaluated into a new temp just before the block
/// statement that holds it. `None` when `target` sits in a branch, a loop
/// or after an operand with an effect, where moving it would change what
/// runs first.
pub fn stage(body: &HirBody, target: HirId) -> Option<HirBody> {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| stage_level(body, target))
}

fn stage_level(body: &HirBody, target: HirId) -> Option<HirBody> {
    if let Some(staged) = stage_place_indices(body, target) {
        return Some(staged);
    }
    if body.expr(target).flags.contains(HirFlags::ADJUST) {
        return split_adjust(body, target);
    }
    if matches!(body.expr(target).kind, HirKind::Assign { .. }) {
        return split_assign(body, target);
    }
    let (block, at) = match statement_of(body, target) {
        Ok(found) => found,
        // An operand with an effect runs first: staging it, in place, keeps
        // the order and leaves only a pure read ahead of `target`.
        Err(Some(first)) => return stage(&stage(body, first)?, target),
        Err(None) => return None,
    };
    let mut b = body.clone();
    let moved = b.expr(target).clone();
    let temp = LocalId(b.locals.len() as u32);
    b.locals.push(HirLocal {
        name: format!("__stage{}", temp.0),
        ty: moved.ty.clone(),
        kind: LocalKind::Temp,
        captured: false,
        borrow: false,
    });
    let init = HirId(b.exprs.len() as u32);
    b.exprs.push(moved.clone());
    let span = moved.span;
    let bind = HirId(b.exprs.len() as u32);
    b.exprs.push(HirExpr {
        kind: HirKind::Let {
            local: temp,
            init: Some(init),
        },
        ty: Some(ty::unit()),
        layout: crate::layout::Layout::Word,
        span,
        node: None,
        flags: HirFlags::default(),
        scope: moved.scope,
        src: moved.src,
    });
    let e = &mut b.exprs[target.0 as usize];
    e.kind = HirKind::Local(temp);
    e.node = None;
    e.flags = HirFlags::default();
    let HirKind::Block { stmts, .. } = &mut b.exprs[block].kind else {
        unreachable!()
    };
    stmts.insert(at, bind);
    Some(b)
}

/// The first operand with an effect that always runs before `target` in
/// its statement: a pass that moves `target` ahead of the statement moves
/// such an operand ahead of it first, or `target` would run before it.
pub(crate) fn effect_before(body: &HirBody, target: HirId) -> Option<HirId> {
    statement_of(body, target).err().flatten()
}

/// The block (by node index) and the position in it of the statement whose
/// evaluation reaches `target` with only pure reads before it.
/// `Err(Some(op))` when `target` is reached only past `op`, an operand
/// with an effect that always runs first.
fn statement_of(body: &HirBody, target: HirId) -> Result<(usize, usize), Option<HirId>> {
    let mut first = None;
    for (i, e) in body.exprs.iter().enumerate() {
        let HirKind::Block { stmts, tail } = &e.kind else {
            continue;
        };
        for (at, &s) in stmts.iter().chain(tail).enumerate() {
            if s == target {
                return Ok((i, at));
            }
            match root_of(body, s).map(|r| reaches(body, r, target)) {
                Some(Ok(true)) => return Ok((i, at)),
                Some(Err(Some(op))) => first = first.or(Some(op)),
                _ => {}
            }
        }
    }
    Err(first)
}

/// A `x++` / `--x` value on a place other than a local, as statements
/// ahead of its own: postfix `let t = p; p = t ± 1;`, prefix
/// `p = p ± 1; let t = p;`, then `t` where the adjust was. The place's
/// operands are read again, so they must be pure.
fn split_adjust(body: &HirBody, target: HirId) -> Option<HirBody> {
    let HirKind::Assign { place, value } = body.expr(target).kind else {
        return None;
    };
    // A `float32` place rounds the sum: `(p + 1.0) as float32`.
    let (sum, rounded) = match body.expr(value).kind {
        HirKind::Cast { value: sum } => (sum, true),
        _ => (value, false),
    };
    let HirKind::Bin { op, lhs, rhs: one } = body.expr(sum).kind else {
        return None;
    };
    if !repeatable(body, place) {
        // An index with an effect or a trap (`++xs[i + 1]`) runs once into
        // a temp first, in its own order, then the place repeats (#1100).
        // The value's read of the place is its own subtree: its index
        // reads the same temp.
        let index = impure_index(body, place)?;
        let twin = counterpart(body, place, lhs, index)?;
        let mut staged = stage(body, index)?;
        staged.exprs[twin.0 as usize].kind = staged.expr(index).kind.clone();
        return split_adjust(&staged, target);
    }
    let (block, at) = statement_of(body, target).ok()?;
    let prefix = body.expr(target).flags.contains(HirFlags::PREFIX);
    let mut b = body.clone();
    let node = b.expr(target).clone();
    let temp = LocalId(b.locals.len() as u32);
    b.locals.push(HirLocal {
        name: format!("__adjust{}", temp.0),
        ty: node.ty.clone(),
        kind: LocalKind::Temp,
        captured: false,
        borrow: false,
    });
    let mut stmts = Vec::new();
    if prefix {
        // The adjust itself as a statement, then the new value.
        let store = b.push(node.clone());
        stmts.push(store);
        let read = copy_tree(&mut b, place);
        stmts.push(push_let(&mut b, temp, read, node.span));
    } else {
        let read = copy_tree(&mut b, place);
        stmts.push(push_let(&mut b, temp, read, node.span));
        let old = HirExpr {
            kind: HirKind::Local(temp),
            flags: HirFlags::default(),
            node: None,
            ..b.expr(read).clone()
        };
        let old = b.push(old);
        let one = copy_tree(&mut b, one);
        let bin = HirExpr {
            kind: HirKind::Bin { op, lhs: old, rhs: one },
            node: None,
            ..b.expr(sum).clone()
        };
        let mut bin = b.push(bin);
        if rounded {
            let cast = HirExpr {
                kind: HirKind::Cast { value: bin },
                node: None,
                ..b.expr(value).clone()
            };
            bin = b.push(cast);
        }
        let dst = copy_tree(&mut b, place);
        let mut store = node.clone();
        store.kind = HirKind::Assign { place: dst, value: bin };
        store.flags = HirFlags::default();
        store.node = None;
        stmts.push(b.push(store));
    }
    let e = &mut b.exprs[target.0 as usize];
    e.kind = HirKind::Local(temp);
    e.node = None;
    e.flags = HirFlags::default();
    let HirKind::Block { stmts: block_stmts, .. } = &mut b.exprs[block].kind else {
        unreachable!()
    };
    block_stmts.splice(at..at, stmts);
    Some(b)
}

/// An assignment value `p = e` (or `p op= e`, built as `p = p op e`) as
/// statements ahead of its own: `let t = e; p = t;`, then `t` where the
/// assignment was. A plain assignment runs its value before its place
/// anyway; a compound one reads the place in `e` too, so its operands must
/// be pure.
fn split_assign(body: &HirBody, target: HirId) -> Option<HirBody> {
    let HirKind::Assign { place, value } = body.expr(target).kind else {
        return None;
    };
    if body.expr(target).flags.contains(HirFlags::COMPOUND) && !repeatable(body, place) {
        return None;
    }
    let (block, at) = match statement_of(body, target) {
        Ok(found) => found,
        Err(Some(first)) => return split_assign(&stage(body, first)?, target),
        Err(None) => return None,
    };
    let mut b = body.clone();
    let node = b.expr(target).clone();
    let ty = b.expr(value).ty.clone().or_else(|| node.ty.clone());
    let temp = LocalId(b.locals.len() as u32);
    b.locals.push(HirLocal {
        name: format!("__assign{}", temp.0),
        ty: ty.clone(),
        kind: LocalKind::Temp,
        captured: false,
        borrow: false,
    });
    let bind = push_let(&mut b, temp, value, node.span);
    let read = HirExpr {
        kind: HirKind::Local(temp),
        flags: HirFlags::default(),
        node: None,
        ..b.expr(value).clone()
    };
    let read = b.push(read);
    let mut store = node.clone();
    store.kind = HirKind::Assign { place, value: read };
    store.flags = HirFlags::default();
    store.node = None;
    let store = b.push(store);
    let e = &mut b.exprs[target.0 as usize];
    e.kind = HirKind::Local(temp);
    e.ty = ty;
    e.node = None;
    e.flags = HirFlags::default();
    let HirKind::Block { stmts, .. } = &mut b.exprs[block].kind else {
        unreachable!()
    };
    stmts.splice(at..at, [bind, store]);
    Some(b)
}

/// A place whose operands can be read twice: a global, a local, or a
/// field or element of one, at a local or literal index.
fn repeatable(body: &HirBody, place: HirId) -> bool {
    match &body.expr(place).kind {
        HirKind::Local(_) | HirKind::Global { .. } | HirKind::Lit(_) => true,
        HirKind::Field { base, .. } => repeatable(body, *base),
        HirKind::Index { base, index, .. } => repeatable(body, *base) && pure(body, *index),
        _ => false,
    }
}

/// A compound assignment or adjust statement on an element at an index
/// with an effect or a trap (`xs[f()]--;`, `xs[f()] += 1;`): each such
/// index runs once, in evaluation order, into a temp bound just before the
/// statement, and both the place and the value's read of it take the temp
/// (#1266). `None` unless `target` is such a statement of a block.
fn stage_place_indices(body: &HirBody, target: HirId) -> Option<HirBody> {
    let e = body.expr(target);
    if !e.flags.contains(HirFlags::COMPOUND) {
        return None;
    }
    let HirKind::Assign { place, value } = e.kind else {
        return None;
    };
    let HirKind::Bin { lhs, .. } = body.expr(value).kind else {
        return None;
    };
    if repeatable(body, place) {
        return None;
    }
    // The block's tail too (a body's last statement, #3630): the temps go
    // after its statements.
    let (block, mut at) = body.exprs.iter().enumerate().find_map(|(i, b)| match &b.kind {
        HirKind::Block { stmts, tail } => stmts.iter().chain(tail).position(|&s| s == target).map(|at| (i, at)),
        _ => None,
    })?;
    let mut b = body.clone();
    while let Some(index) = first_impure_index(&b, place) {
        // Everything the place evaluates ahead of the index is a pure read.
        if !place_reads_before(&b, place, index) {
            return None;
        }
        let twin = counterpart(&b, place, lhs, index)?;
        let moved = b.expr(index).clone();
        let temp = LocalId(b.locals.len() as u32);
        b.locals.push(HirLocal {
            name: format!("__stage{}", temp.0),
            ty: moved.ty.clone(),
            kind: LocalKind::Temp,
            captured: false,
            borrow: false,
        });
        let init = b.push(moved.clone());
        let bind = push_let(&mut b, temp, init, moved.span);
        for id in [index, twin] {
            let e = &mut b.exprs[id.0 as usize];
            e.kind = HirKind::Local(temp);
            e.node = None;
            e.flags = HirFlags::default();
        }
        let HirKind::Block { stmts, .. } = &mut b.exprs[block].kind else {
            unreachable!()
        };
        stmts.insert(at, bind);
        at += 1;
    }
    repeatable(&b, place).then_some(b)
}

/// The first index of `place`, in evaluation order, that is not a pure read.
fn first_impure_index(body: &HirBody, place: HirId) -> Option<HirId> {
    match &body.expr(place).kind {
        HirKind::Field { base, .. } => first_impure_index(body, *base),
        HirKind::Index { base, index, .. } => {
            first_impure_index(body, *base).or_else(|| (!pure(body, *index)).then_some(*index))
        }
        _ => None,
    }
}

/// Whether the operands `place` evaluates before `index` are pure reads.
fn place_reads_before(body: &HirBody, place: HirId, index: HirId) -> bool {
    match &body.expr(place).kind {
        HirKind::Field { base, .. } => place_reads_before(body, *base, index),
        HirKind::Index { base, index: i, .. } if *i == index => repeatable(body, *base),
        HirKind::Index { base, .. } => place_reads_before(body, *base, index),
        HirKind::Local(_) | HirKind::Global { .. } => true,
        _ => false,
    }
}

/// The outermost index of `place` that is not a pure read.
fn impure_index(body: &HirBody, place: HirId) -> Option<HirId> {
    match &body.expr(place).kind {
        HirKind::Field { base, .. } => impure_index(body, *base),
        HirKind::Index { base, index, .. } if !pure(body, *index) => Some(*index),
        HirKind::Index { base, .. } => impure_index(body, *base),
        _ => None,
    }
}

/// The node of `other`, a copy of `place`'s tree, at `at`'s position in
/// `place`.
fn counterpart(body: &HirBody, place: HirId, other: HirId, at: HirId) -> Option<HirId> {
    if place == at {
        return Some(other);
    }
    match (&body.expr(place).kind, &body.expr(other).kind) {
        (HirKind::Field { base: a, .. }, HirKind::Field { base: b, .. }) => counterpart(body, *a, *b, at),
        (HirKind::Index { base: a, index: i, .. }, HirKind::Index { base: b, index: j, .. }) => {
            counterpart(body, *i, *j, at).or_else(|| counterpart(body, *a, *b, at))
        }
        _ => None,
    }
}

/// A fresh copy of the subtree at `id`.
fn copy_tree(b: &mut HirBody, id: HirId) -> HirId {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| copy_tree_level(b, id))
}

fn copy_tree_level(b: &mut HirBody, id: HirId) -> HirId {
    let mut e = b.expr(id).clone();
    e.kind = match e.kind {
        HirKind::Field { base, name } => HirKind::Field { base: copy_tree(b, base), name },
        HirKind::Index { base, index, kind } => HirKind::Index {
            base: copy_tree(b, base),
            index: copy_tree(b, index),
            kind,
        },
        HirKind::Bin { op, lhs, rhs } => HirKind::Bin {
            op,
            lhs: copy_tree(b, lhs),
            rhs: copy_tree(b, rhs),
        },
        HirKind::Un { op, operand } => HirKind::Un { op, operand: copy_tree(b, operand) },
        kind => kind,
    };
    b.push(e)
}

fn push_let(b: &mut HirBody, local: LocalId, init: HirId, span: super::Span) -> HirId {
    b.push_new(HirKind::Let { local, init: Some(init) }, Some(ty::unit()), span)
}

/// Where statement `s` starts evaluating operands: a `let` or `return`
/// value, an assignment's value when its place has no effects, else `s`.
fn root_of(body: &HirBody, s: HirId) -> Option<HirId> {
    Some(match &body.expr(s).kind {
        HirKind::Let { init: Some(i), .. } => *i,
        HirKind::Return(Some(v)) => *v,
        HirKind::Assign { place, value } => match &body.expr(*place).kind {
            HirKind::Local(_) => *value,
            HirKind::Field { base, .. } if matches!(body.expr(*base).kind, HirKind::Local(_)) => *value,
            // A computed base (`f(x).n = v`): the whole store, in its order.
            HirKind::Field { .. } if !body.expr(s).flags.contains(HirFlags::COMPOUND) => s,
            _ => return None,
        },
        _ => s,
    })
}

/// Walk `e` in evaluation order: `Ok(true)` at `target`, `Ok(false)` when
/// `e` holds no `target` and has no effect, `Err` at an effect or a node
/// whose operands do not all run, unconditionally, first; `Err(Some(op))`
/// when `target` is an operand after `op`, an earlier one with an effect.
fn reaches(body: &HirBody, e: HirId, target: HirId) -> Result<bool, Option<HirId>> {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| reaches_level(body, e, target))
}

fn reaches_level(body: &HirBody, e: HirId, target: HirId) -> Result<bool, Option<HirId>> {
    if e == target {
        return Ok(true);
    }
    let seq = |ids: &[HirId]| -> Result<bool, Option<HirId>> {
        let mut effect = None;
        for &a in ids {
            match reaches(body, a, target) {
                Ok(true) => return effect.map_or(Ok(true), |op| Err(Some(op))),
                Ok(false) if pure(body, a) => {}
                Ok(false) | Err(None) => effect = effect.or(Some(a)),
                Err(Some(op)) => return Err(Some(effect.unwrap_or(op))),
            }
        }
        match effect {
            Some(_) => Err(None),
            None => Ok(false),
        }
    };
    match &body.expr(e).kind {
        HirKind::Lit(_) | HirKind::Local(_) => Ok(false),
        HirKind::Call {
            callee: Callee::Named { .. } | Callee::Method { .. } | Callee::Resolved(_),
            args,
        } => match seq(args)? {
            true => Ok(true),
            false => Err(None),
        },
        HirKind::Bin { lhs, rhs, .. } => seq(&[*lhs, *rhs]),
        HirKind::Index { base, index, .. } => seq(&[*base, *index]),
        HirKind::Make { args, .. } => seq(args),
        HirKind::Un { operand: x, .. } | HirKind::Cast { value: x } | HirKind::Field { base: x, .. } => reaches(body, *x, target),
        // `x++` on a place: the place's operands run first, then the store.
        HirKind::Assign { place, .. } if body.expr(e).flags.contains(HirFlags::ADJUST) => match reaches(body, *place, target)? {
            true => Ok(true),
            false => Err(None),
        },
        // `base.f = v`: the value runs first, then the base (#3247).
        HirKind::Assign { place, value } if !body.expr(e).flags.contains(HirFlags::COMPOUND) => match &body.expr(*place).kind {
            HirKind::Field { .. } => seq(&[*value, *place]),
            _ => Err(None),
        },
        HirKind::Match { scrutinee: x, .. } | HirKind::If { cond: x, .. } => match reaches(body, *x, target)? {
            true => Ok(true),
            false => Err(None),
        },
        _ if pure(body, e) => Ok(false),
        _ => Err(None),
    }
}

/// Reads only locals and literals, with no trap and no effect.
fn pure(body: &HirBody, e: HirId) -> bool {
    match &body.expr(e).kind {
        HirKind::Lit(_) | HirKind::Local(_) => true,
        HirKind::Bin { op, lhs, rhs } => {
            !super::op_may_trap(body, e) && !matches!(op, BinOp::Overloaded(_)) && pure(body, *lhs) && pure(body, *rhs)
        }
        HirKind::Un { operand, .. } => !super::op_may_trap(body, e) && pure(body, *operand),
        _ => false,
    }
}

#[cfg(test)]
#[path = "stage.tests.rs"]
mod tests;
