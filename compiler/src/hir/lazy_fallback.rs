//! Lazy fallbacks: `opt.unwrap_or(e)` becomes `match opt { Some(x) => x,
//! _ => e }` (and `res.unwrap_or(e)` the same with `Ok`) when computing `e`
//! has no effect and cannot fail: literals, locals, field reads and the
//! objects, variants, tuples and arrays made of them (a spliced
//! `Item::empty()`). The call evaluated `e` before it looked at the
//! receiver, so `unwrap_or(Item::empty())` made and freed an object on every
//! call that found a value (#3295); in its arm it is made only when it is
//! the result. `??` is this already.
//!
//! An `e` that runs code (a call, an index, arithmetic, a class's invariant
//! check) stays where it is: moving it would skip a panic or an effect on
//! the path that has a value.

use super::{HirArm, HirBody, HirId, HirKind, HirPat, HirPatFields, Callee};
use crate::typechecking::ty::{is_option_ty, option_inner, result_ok_err, strip_readonly, Ty};

/// `body` with each `unwrap_or` of an inert fallback on an `Option` or
/// `Result` turned into a `match`, or `None` when there is none.
/// `tag_of(enum, variant)` is the checker's tag of a variant; `resolve`
/// applies the checker's substitution to a type.
pub fn lazy_fallbacks(
    body: &HirBody,
    tag_of: impl Fn(&str, &str) -> Option<u32>,
    resolve: impl Fn(&Ty) -> Ty,
) -> Option<HirBody> {
    let sites: Vec<HirId> = (0..body.exprs.len() as u32)
        .map(HirId)
        .filter(|&id| site(body, id, &resolve).is_some())
        .collect();
    if sites.is_empty() {
        return None;
    }
    let mut out = body.clone();
    for id in sites {
        let Some((recv, fallback, enum_name, hit, inner)) = site(&out, id, &resolve) else { continue };
        let inner = Some(inner);
        let span = out.expr(id).span;
        let x = out.temp("val", inner.clone());
        let read = out.push_new(HirKind::Local(x), inner, span);
        let pat = HirPat::Variant {
            enum_name: enum_name.to_string(),
            variant: hit.to_string(),
            tag: tag_of(enum_name, hit),
            fields: HirPatFields::Tuple(vec![HirPat::Bind(x)]),
        };
        let arms = vec![HirArm { pat, body: read }, HirArm { pat: HirPat::Wild, body: fallback }];
        out.exprs[id.0 as usize].kind = HirKind::Match { scrutinee: recv, arms };
    }
    Some(out)
}

/// An `unwrap_or` call at `id` this pass rewrites: its receiver, its
/// fallback, the enum and variant that hold a value, and the value's type.
fn site(body: &HirBody, id: HirId, resolve: &impl Fn(&Ty) -> Ty) -> Option<(HirId, HirId, &'static str, &'static str, Ty)> {
    let HirKind::Call { callee: Callee::Method { name }, args } = &body.expr(id).kind else { return None };
    if name != "unwrap_or" || args.len() != 2 {
        return None;
    }
    let (recv, fallback) = (args[0], args[1]);
    let recv_ty = resolve(body.expr(recv).ty.as_ref()?);
    let ty = strip_readonly(&recv_ty);
    let (enum_name, hit, inner) = if is_option_ty(ty) {
        (common::BUILTIN_OPTION_ENUM, "Some", option_inner(ty)?)
    } else if let Some((ok, _)) = result_ok_err(ty) {
        (common::BUILTIN_RESULT_ENUM, "Ok", ok)
    } else {
        return None;
    };
    // The call's own type, when known, is the payload's: no conversion
    // between them. A variable the checker left open says nothing.
    let own = body.expr(id).ty.as_ref().map(resolve);
    if own.as_ref().is_some_and(|t| !matches!(t, Ty::Var(_)) && strip_readonly(t) != strip_readonly(&inner)) {
        return None;
    }
    inert(body, fallback).then_some((recv, fallback, enum_name, hit, inner))
}

/// Whether computing `id` has no effect and cannot fail.
fn inert(body: &HirBody, id: HirId) -> bool {
    match &body.expr(id).kind {
        HirKind::Lit(_) | HirKind::Local(_) => true,
        // `-1`: a literal's negation cannot overflow.
        HirKind::Un { op: super::UnOp::Neg, operand } => matches!(body.expr(*operand).kind, HirKind::Lit(_)),
        HirKind::Field { base, .. } => inert(body, *base),
        HirKind::Make { args, .. } => args.iter().all(|&a| inert(body, a)),
        HirKind::Block { stmts, tail } => {
            stmts.iter().all(|&s| match &body.expr(s).kind {
                HirKind::Let { init: Some(init), .. } => inert(body, *init),
                _ => false,
            }) && tail.is_some_and(|t| inert(body, t))
        }
        _ => false,
    }
}


#[cfg(test)]
#[path = "lazy_fallback.tests.rs"]
mod tests;
