//! Scalar replacement of string slices that are only read (string-slices
//! plan, step 3).
//!
//! `let f = match slice_bytes(s, a, e) { Ok(x) => x, Err(_) => "lit" }`
//! (what `cut`-style helpers inline to) makes a string object per piece:
//! a view of `s`, or an inline copy of a short piece. When every later use
//! of `f` only reads it (`f.len()`, `f[i]`, `f == "lit"`), the piece need
//! not exist: `f` becomes three locals, its source string, the offset of
//! its first byte and its length, and each read reads the source at that
//! offset. The source local keeps the bytes alive for as long as the reads
//! run, as any local does.
//!
//! The rewritten `let` does what `slice_bytes` does: the offsets clamp to
//! `[0, s.len()]` (and the end to at least the start), and an offset inside
//! a UTF-8 sequence takes the `Err` arm, whose string literal becomes the
//! source instead. `f[i]` out of `[0, f.len())` traps as it did, at the same
//! place: the index becomes `-1`. Any other use of `f` (a call, a store, a
//! return, a comparison with something that is not a short literal) keeps
//! it a string.

use super::tuple_sroa::{fresh, set, set_block};
use super::{BinOp, Callee, HirBody, HirId, HirKind, HirPat, HirPatFields, IndexKind, Lit, LocalId, LocalKind, Span, UnOp};
use crate::typechecking::ty::{self, Ty};

/// The longest string literal a comparison with a slice is unrolled for.
const MAX_LIT: usize = 16;

/// `body` with every read-only slice local split, or `None` when there is
/// none.
pub fn scalarize(body: &HirBody) -> Option<HirBody> {
    let parent = body.parents();
    let mut out: Option<HirBody> = None;
    for (k, l) in body.locals.iter().enumerate() {
        let local = LocalId(k as u32);
        if l.captured || !matches!(l.kind, LocalKind::Let | LocalKind::Temp) || !l.ty.as_ref().is_some_and(is_string) {
            continue;
        }
        let Some((slice, group)) = candidate(body, &parent, local) else {
            continue;
        };
        let target = out.get_or_insert_with(|| body.clone());
        rewrite(target, &group, &slice);
    }
    out
}

fn is_string(t: &Ty) -> bool {
    *ty::strip_readonly(t) == ty::string()
}

/// A slice `let`: its id, the `slice_bytes` arguments, the `Ok` binder and
/// the `Err` arm's literal.
struct Slice {
    at: HirId,
    args: [HirId; 3],
    binder: LocalId,
    err: String,
}

/// The arguments of `id` when it is a call of the `string` builtin
/// `slice_bytes`: by name, or resolved in another module's context (a
/// spliced callee's call of it, [`super::ResolvedCall::host`]).
fn slice_bytes_args(body: &HirBody, id: HirId) -> Option<&[HirId]> {
    let HirKind::Call { callee, args } = &body.expr(id).kind else {
        return None;
    };
    let named = match callee {
        Callee::Named { name, .. } => name == "slice_bytes",
        Callee::Resolved(r) => r.host.is_some() && r.host == common::host_native_id("string_slice_bytes"),
        _ => false,
    };
    // The builtin's result (a user function of the same name returns
    // something else).
    let ret = body.expr(id).ty.as_ref()?;
    (named && args.len() == 3 && format!("{ret}").starts_with("Result<string, StringError>")).then_some(args.as_slice())
}

/// `v` as `match slice_bytes(s, a, e) { Ok(x) => x, Err(_) => "lit" }`.
fn slice_init(body: &HirBody, v: HirId) -> Option<([HirId; 3], LocalId, String)> {
    let HirKind::Match { scrutinee, arms } = &body.expr(v).kind else {
        return None;
    };
    let args = slice_bytes_args(body, *scrutinee)?;
    let [ok, err] = arms.as_slice() else { return None };
    let variant = |p: &HirPat, want: &str| match p {
        HirPat::Variant {
            variant,
            fields: HirPatFields::Tuple(fs),
            ..
        } if variant == want && fs.len() == 1 => Some(fs[0].clone()),
        _ => None,
    };
    let HirPat::Bind(x) = variant(&ok.pat, "Ok")? else { return None };
    if body.expr(ok.body).kind != HirKind::Local(x) || variant(&err.pat, "Err")? != HirPat::Wild {
        return None;
    }
    let HirKind::Lit(Lit::Str(lit)) = &body.expr(err.body).kind else {
        return None;
    };
    Some(([args[0], args[1], args[2]], x, lit.clone()))
}

/// The slice `local` is and the locals that copy it, when it is made by
/// one slice `let` and every other mention reads it or starts a copy
/// (`let p = f`, as an inlined callee binds its parameter) that is itself
/// only read.
fn candidate(body: &HirBody, parent: &[Option<HirId>], local: LocalId) -> Option<(Slice, Vec<LocalId>)> {
    let mut slice: Option<Slice> = None;
    let mut group = vec![local];
    let mut reads = 0;
    let mut k = 0;
    while k < group.len() {
        let me = group[k];
        let mut lets = 0;
        for (i, e) in body.exprs.iter().enumerate() {
            let id = HirId(i as u32);
            match &e.kind {
                HirKind::Let { local: l, init } if *l == me => {
                    lets += 1;
                    if k == 0 {
                        let (args, binder, err) = slice_init(body, (*init)?)?;
                        slice = Some(Slice { at: id, args, binder, err });
                    }
                }
                HirKind::Local(l) if *l == me => {
                    let p = parent[i]?;
                    if let Some(copy) = copy_of(body, p, id) {
                        if group.contains(&copy) {
                            return None;
                        }
                        group.push(copy);
                    } else if read(body, p, id) || sub_slice(body, parent, p, id, local) {
                        reads += 1;
                    } else {
                        return None;
                    }
                }
                HirKind::Defer { captures, .. } if captures.contains(&Some(me)) => return None,
                HirKind::LetPat { pat, .. } | HirKind::ForIn { pat, .. } if pat.binds(me) => return None,
                HirKind::Match { arms, .. } if arms.iter().any(|a| a.pat.binds(me)) => return None,
                _ => {}
            }
        }
        if lets != 1 {
            return None;
        }
        k += 1;
    }
    (reads > 0).then_some(())?;
    Some((slice?, group))
}

/// The local a mention `id` of the slice starts a copy into, when its
/// parent `p` is `let c = f` of a plain string local `c`.
fn copy_of(body: &HirBody, p: HirId, id: HirId) -> Option<LocalId> {
    let HirKind::Let { local: c, init: Some(v) } = body.expr(p).kind else {
        return None;
    };
    let l = body.local(c);
    (v == id && !l.captured && matches!(l.kind, LocalKind::Let | LocalKind::Temp) && l.ty.as_ref().is_some_and(is_string)).then_some(c)
}

/// Whether `p` is `slice_bytes(f, a, e)` of the mention `id` with plain
/// offsets (locals or integer literals), the call a later slice `let`
/// (of a local after `local`) cuts: a slice of a split slice slices its
/// source, at the slice's offset, its offsets clamped to its length.
fn sub_slice(body: &HirBody, parent: &[Option<HirId>], p: HirId, id: HirId, local: LocalId) -> bool {
    let Some(args) = slice_bytes_args(body, p) else {
        return false;
    };
    let plain = |a: HirId| match &body.expr(a).kind {
        HirKind::Lit(Lit::Int(_)) => true,
        HirKind::Local(l) => *l != local && body.local(*l).ty.as_ref().is_some_and(|t| *t == ty::int()),
        _ => false,
    };
    if args[0] != id || !plain(args[1]) || !plain(args[2]) {
        return false;
    }
    // The match on it, as a slice `let` of a later local.
    let Some(m) = parent[p.0 as usize] else { return false };
    let Some(l) = parent[m.0 as usize] else { return false };
    let scrutinee = matches!(body.expr(m).kind, HirKind::Match { scrutinee, .. } if scrutinee == p);
    scrutinee && matches!(body.expr(l).kind, HirKind::Let { local: g, init: Some(v) } if v == m && g.0 > local.0 && slice_init(body, m).is_some())
}

/// Whether `p`, the parent of a mention `id` of the local, only reads it.
fn read(body: &HirBody, p: HirId, id: HirId) -> bool {
    match &body.expr(p).kind {
        HirKind::Call {
            callee: Callee::Method { name },
            args,
        } => name == "len" && args.as_slice() == [id],
        HirKind::Index {
            base,
            kind: IndexKind::String,
            ..
        } => *base == id,
        HirKind::Bin {
            op: BinOp::Eq | BinOp::Ne,
            lhs,
            rhs,
        } => {
            let other = if *lhs == id { *rhs } else { *lhs };
            other != id && matches!(&body.expr(other).kind, HirKind::Lit(Lit::Str(s)) if s.len() <= MAX_LIT)
        }
        HirKind::Clear(_) => true,
        _ => false,
    }
}

/// The three locals a split slice is.
struct Parts {
    src: LocalId,
    at: LocalId,
    len: LocalId,
}

/// Rewrite the slice `group[0]` and its copies `group[1..]` as `parts`.
fn rewrite(body: &mut HirBody, group: &[LocalId], slice: &Slice) {
    let local = group[0];
    let name = body.local(local).name.clone();
    let parts = Parts {
        src: fresh(body, &format!("__{name}_src"), ty::string()),
        at: fresh(body, &format!("__{name}_at"), ty::int()),
        len: fresh(body, &format!("__{name}_len"), ty::int()),
    };
    // Only the nodes there before the rewrite are walked.
    let parent = body.parents();
    for (i, &up) in parent.iter().enumerate() {
        let id = HirId(i as u32);
        match body.exprs[i].kind.clone() {
            HirKind::Let { local: l, init: Some(v) } if l == local && id == slice.at => {
                let stmts = build(body, slice, &parts);
                set_block(body, id, stmts);
                // The `match` and what it alone reached.
                if let HirKind::Match { scrutinee, arms } = body.expr(v).kind.clone() {
                    for a in arms {
                        retire(body, a.body);
                    }
                    retire(body, scrutinee);
                }
                retire(body, v);
            }
            HirKind::Local(l) if group.contains(&l) => {
                let Some(p) = up else { continue };
                match body.expr(p).kind.clone() {
                    // `let c = f`: `c` is the same three locals.
                    HirKind::Let { .. } => set_block(body, p, Vec::new()),
                    // `slice_bytes(f, a, e)`: `slice_bytes(src, at + a', at + e')`
                    // with `a'` and `e'` clamped as `slice_bytes` clamps them
                    // to `f`, the nodes kept for the later slice that cuts it.
                    HirKind::Call { args, .. } if slice_bytes_args(body, p).is_some_and(|a| a[0] == id) => {
                        let span = body.expr(p).span;
                        let a = body.expr(args[1]).kind.clone();
                        let e = body.expr(args[2]).kind.clone();
                        let a1 = body.push_new(a.clone(), Some(ty::int()), span);
                        let a2 = clamp_expr(body, a1, None, parts.len, span);
                        let e1 = body.push_new(e, Some(ty::int()), span);
                        let a_again = body.push_new(a, Some(ty::int()), span);
                        let a3 = clamp_expr(body, a_again, None, parts.len, span);
                        let e2 = clamp_expr(body, e1, Some(a3), parts.len, span);
                        let at1 = local_ref(body, parts.at, ty::int(), span);
                        let at2 = local_ref(body, parts.at, ty::int(), span);
                        let start = bin(body, BinOp::IntAdd, at1, a2, ty::int(), span);
                        let end = bin(body, BinOp::IntAdd, at2, e2, ty::int(), span);
                        replace_with(body, args[1], start);
                        replace_with(body, args[2], end);
                        replace(body, id, HirKind::Local(parts.src));
                        continue;
                    }
                    HirKind::Call { .. } => {
                        // `f.len()`.
                        replace(body, p, HirKind::Local(parts.len));
                    }
                    HirKind::Clear(_) => continue,
                    HirKind::Index { index, .. } => {
                        let span = body.expr(p).span;
                        let k = checked_offset(body, &parts, index, span);
                        let src = local_ref(body, parts.src, ty::string(), span);
                        let e = &mut body.exprs[p.0 as usize];
                        e.kind = HirKind::Index { base: src, index: k, kind: IndexKind::String };
                        e.node = None;
                    }
                    HirKind::Bin { op, lhs, rhs } => {
                        let other = if lhs == id { rhs } else { lhs };
                        let HirKind::Lit(Lit::Str(lit)) = body.expr(other).kind.clone() else {
                            unreachable!("checked comparison")
                        };
                        let span = body.expr(p).span;
                        retire(body, other);
                        let eq = equals(body, &parts, &lit, span);
                        if op == BinOp::Eq {
                            replace_with(body, p, eq);
                        } else {
                            replace(body, p, HirKind::Un { op: UnOp::Not, operand: eq });
                        }
                    }
                    _ => continue,
                }
                retire(body, id);
            }
            // A clear of the slice or a copy clears nothing: a copy's
            // clear (an inlined callee's parameter) may come before the
            // slice's last read, and the source local is released as any
            // local is. The `Ok` binder is never bound now.
            HirKind::Clear(xs) if xs.iter().any(|x| group.contains(x) || *x == slice.binder) => {
                let out: Vec<LocalId> = xs.iter().copied().filter(|x| !group.contains(x) && *x != slice.binder).collect();
                body.exprs[i].kind = HirKind::Clear(out);
            }
            _ => {}
        }
    }
}

/// Node `id`, no longer reached, as a unit literal: passes that scan every
/// node do not see what it named.
fn retire(body: &mut HirBody, id: HirId) {
    let e = &mut body.exprs[id.0 as usize];
    e.kind = HirKind::Lit(Lit::Unit);
    e.ty = Some(ty::unit());
    e.node = None;
}

/// `e` at `p`, its node replaced (its type stays).
fn replace(body: &mut HirBody, p: HirId, kind: HirKind) {
    let e = &mut body.exprs[p.0 as usize];
    e.kind = kind;
    e.node = None;
}

/// `p` takes over node `v`'s expression; `v` retires.
fn replace_with(body: &mut HirBody, p: HirId, v: HirId) {
    let kind = body.expr(v).kind.clone();
    replace(body, p, kind);
    retire(body, v);
}

fn local_ref(body: &mut HirBody, l: LocalId, t: Ty, span: Span) -> HirId {
    body.push_new(HirKind::Local(l), Some(t), span)
}

fn int_lit(body: &mut HirBody, v: i64, span: Span) -> HirId {
    body.push_new(HirKind::Lit(Lit::Int(v)), Some(ty::int()), span)
}

fn bin(body: &mut HirBody, op: BinOp, lhs: HirId, rhs: HirId, t: Ty, span: Span) -> HirId {
    body.push_new(HirKind::Bin { op, lhs, rhs }, Some(t), span)
}

fn and(body: &mut HirBody, lhs: HirId, rhs: HirId, span: Span) -> HirId {
    body.push_new(HirKind::Logic { and: true, lhs, rhs }, Some(ty::boolean()), span)
}

fn if_int(body: &mut HirBody, cond: HirId, then: HirId, els: HirId, span: Span) -> HirId {
    body.push_new(HirKind::If { cond, then, els: Some(els) }, Some(ty::int()), span)
}

/// `{ let t = i; if t >= 0 && t < len { at + t } else { -1 } }`: the byte
/// offset in the source of `f[i]`, or one that traps.
fn checked_offset(body: &mut HirBody, parts: &Parts, index: HirId, span: Span) -> HirId {
    let t = fresh(body, "__slice_i", ty::int());
    let let_t = set(body, t, index, true, span);
    let t1 = local_ref(body, t, ty::int(), span);
    let zero = int_lit(body, 0, span);
    let ge = bin(body, BinOp::Ge, t1, zero, ty::boolean(), span);
    let t2 = local_ref(body, t, ty::int(), span);
    let len = local_ref(body, parts.len, ty::int(), span);
    let lt = bin(body, BinOp::Lt, t2, len, ty::boolean(), span);
    let inside = and(body, ge, lt, span);
    let at = local_ref(body, parts.at, ty::int(), span);
    let t3 = local_ref(body, t, ty::int(), span);
    let off = bin(body, BinOp::IntAdd, at, t3, ty::int(), span);
    let trap = int_lit(body, -1, span);
    let pick = if_int(body, inside, off, trap, span);
    body.push_new(HirKind::Block { stmts: vec![let_t], tail: Some(pick) }, Some(ty::int()), span)
}

/// `len == lit.len() && src[at] == lit[0] && ...`.
fn equals(body: &mut HirBody, parts: &Parts, lit: &str, span: Span) -> HirId {
    let len = local_ref(body, parts.len, ty::int(), span);
    let want = int_lit(body, lit.len() as i64, span);
    let mut cond = bin(body, BinOp::Eq, len, want, ty::boolean(), span);
    for (k, &b) in lit.as_bytes().iter().enumerate() {
        let got = byte_int(body, parts, k as i64, span);
        let want = int_lit(body, i64::from(b), span);
        let eq = bin(body, BinOp::Eq, got, want, ty::boolean(), span);
        cond = and(body, cond, eq, span);
    }
    cond
}

/// `src[at + k] as int`, for `k` in range.
fn byte_int(body: &mut HirBody, parts: &Parts, k: i64, span: Span) -> HirId {
    let src = local_ref(body, parts.src, ty::string(), span);
    let at = local_ref(body, parts.at, ty::int(), span);
    let index = if k == 0 {
        at
    } else {
        let off = int_lit(body, k, span);
        bin(body, BinOp::IntAdd, at, off, ty::int(), span)
    };
    let b = body.push_new(HirKind::Index { base: src, index, kind: IndexKind::String }, Some(ty::byte()), span);
    body.push_new(HirKind::Cast { value: b }, Some(ty::int()), span)
}

/// The statements that set the three locals as `slice_bytes` would cut.
fn build(body: &mut HirBody, slice: &Slice, parts: &Parts) -> Vec<HirId> {
    let span = body.expr(slice.at).span;
    let [s, a, e] = slice.args;
    let end = fresh(body, "__slice_end", ty::int());
    let n = fresh(body, "__slice_n", ty::int());
    let mut stmts = vec![set(body, parts.src, s, true, span), set(body, parts.at, a, true, span), set(body, end, e, true, span)];
    // n = src.len()
    let src = local_ref(body, parts.src, ty::string(), span);
    let len_call = body.push_new(
        HirKind::Call {
            callee: Callee::Method { name: "len".to_string() },
            args: vec![src],
        },
        Some(ty::int()),
        span,
    );
    stmts.push(set(body, n, len_call, true, span));
    // at = clamp(at, 0, n); end = clamp(end, at, n)
    let at_c = clamp(body, parts.at, Bound::Zero, n, span);
    stmts.push(set(body, parts.at, at_c, false, span));
    let end_c = clamp(body, end, Bound::Local(parts.at), n, span);
    stmts.push(set(body, end, end_c, false, span));
    // len = end - at
    let e1 = local_ref(body, end, ty::int(), span);
    let a1 = local_ref(body, parts.at, ty::int(), span);
    let diff = bin(body, BinOp::IntSub, e1, a1, ty::int(), span);
    stmts.push(set(body, parts.len, diff, true, span));
    // if !(boundary(at) && boundary(end)) { the `Err` arm's literal }
    let ba = boundary(body, parts.src, parts.at, n, span);
    let be = boundary(body, parts.src, end, n, span);
    let both = and(body, ba, be, span);
    let bad = body.push_new(HirKind::Un { op: UnOp::Not, operand: both }, Some(ty::boolean()), span);
    let lit = body.push_new(HirKind::Lit(Lit::Str(slice.err.clone())), Some(ty::string()), span);
    let zero = int_lit(body, 0, span);
    let lit_len = int_lit(body, slice.err.len() as i64, span);
    let fix = vec![set(body, parts.src, lit, false, span), set(body, parts.at, zero, false, span), set(body, parts.len, lit_len, false, span)];
    let fix = body.push_new(HirKind::Block { stmts: fix, tail: None }, Some(ty::unit()), span);
    stmts.push(body.push_new(HirKind::If { cond: bad, then: fix, els: None }, Some(ty::unit()), span));
    stmts
}

enum Bound {
    Zero,
    Local(LocalId),
}

/// `clamp` of a pure expression `v` (a local or a literal, copied for
/// each use) to `[lo, n]`, `lo` an expression of the same kind or 0.
fn clamp_expr(body: &mut HirBody, v: HirId, lo: Option<HirId>, n: LocalId, span: Span) -> HirId {
    let copy = |body: &mut HirBody, x: HirId| {
        let k = body.expr(x).kind.clone();
        body.push_new(k, Some(ty::int()), span)
    };
    let lo_ref = |body: &mut HirBody| match lo {
        None => int_lit(body, 0, span),
        Some(l) => copy_tree(body, l),
    };
    let v1 = copy(body, v);
    let lo1 = lo_ref(body);
    let below = bin(body, BinOp::Lt, v1, lo1, ty::boolean(), span);
    let v2 = copy(body, v);
    let n1 = local_ref(body, n, ty::int(), span);
    let above = bin(body, BinOp::Gt, v2, n1, ty::boolean(), span);
    let n2 = local_ref(body, n, ty::int(), span);
    let inner = if_int(body, above, n2, v, span);
    let lo2 = lo_ref(body);
    if_int(body, below, lo2, inner, span)
}

/// A fresh copy of the pure int expression tree at `x`.
fn copy_tree(body: &mut HirBody, x: HirId) -> HirId {
    let e = body.expr(x).clone();
    let kind = match e.kind {
        HirKind::If { cond, then, els } => HirKind::If {
            cond: copy_tree(body, cond),
            then: copy_tree(body, then),
            els: els.map(|x| copy_tree(body, x)),
        },
        HirKind::Bin { op, lhs, rhs } => HirKind::Bin {
            op,
            lhs: copy_tree(body, lhs),
            rhs: copy_tree(body, rhs),
        },
        k => k,
    };
    body.push_new(kind, e.ty, e.span)
}

/// `if v < lo { lo } else { if v > n { n } else { v } }`.
fn clamp(body: &mut HirBody, v: LocalId, lo: Bound, n: LocalId, span: Span) -> HirId {
    let lo_ref = |body: &mut HirBody| match lo {
        Bound::Zero => int_lit(body, 0, span),
        Bound::Local(l) => local_ref(body, l, ty::int(), span),
    };
    let v1 = local_ref(body, v, ty::int(), span);
    let lo1 = lo_ref(body);
    let below = bin(body, BinOp::Lt, v1, lo1, ty::boolean(), span);
    let v2 = local_ref(body, v, ty::int(), span);
    let n1 = local_ref(body, n, ty::int(), span);
    let above = bin(body, BinOp::Gt, v2, n1, ty::boolean(), span);
    let n2 = local_ref(body, n, ty::int(), span);
    let v3 = local_ref(body, v, ty::int(), span);
    let inner = if_int(body, above, n2, v3, span);
    let lo2 = lo_ref(body);
    if_int(body, below, lo2, inner, span)
}

/// `i == n || !(src[i] as int >= 128 && src[i] as int < 192)`: offset `i`
/// is on a character boundary.
fn boundary(body: &mut HirBody, src: LocalId, i: LocalId, n: LocalId, span: Span) -> HirId {
    let i1 = local_ref(body, i, ty::int(), span);
    let n1 = local_ref(body, n, ty::int(), span);
    let at_end = bin(body, BinOp::Eq, i1, n1, ty::boolean(), span);
    let byte = |body: &mut HirBody| {
        let s = local_ref(body, src, ty::string(), span);
        let i = local_ref(body, i, ty::int(), span);
        let b = body.push_new(HirKind::Index { base: s, index: i, kind: IndexKind::String }, Some(ty::byte()), span);
        body.push_new(HirKind::Cast { value: b }, Some(ty::int()), span)
    };
    let b1 = byte(body);
    let k128 = int_lit(body, 128, span);
    let ge = bin(body, BinOp::Ge, b1, k128, ty::boolean(), span);
    let b2 = byte(body);
    let k192 = int_lit(body, 192, span);
    let lt = bin(body, BinOp::Lt, b2, k192, ty::boolean(), span);
    let cont = and(body, ge, lt, span);
    let ok = body.push_new(HirKind::Un { op: UnOp::Not, operand: cont }, Some(ty::boolean()), span);
    body.push_new(HirKind::Logic { and: false, lhs: at_end, rhs: ok }, Some(ty::boolean()), span)
}

/// Whether the argument `a` is a slice: the slice `match` itself, or a
/// local bound once to one. A call passing it is worth inlining when the
/// callee only reads that parameter, since the parameter's spliced `let`
/// then splits with it.
pub fn is_slice_arg(body: &HirBody, a: HirId) -> bool {
    match body.expr(a).kind {
        HirKind::Local(l) => is_slice_local(body, l),
        _ => slice_init(body, a).is_some(),
    }
}

fn is_slice_local(body: &HirBody, local: LocalId) -> bool {
    slice_local_at(body, local, 4)
}

// `local` is bound once, to a slice or (up to `depth` links) to another
// such local: `let p = f`, as a spliced callee binds its parameter.
fn slice_local_at(body: &HirBody, local: LocalId, depth: u32) -> bool {
    let mut lets = body.exprs.iter().filter_map(|e| match &e.kind {
        HirKind::Let { local: l, init } if *l == local => Some(*init),
        _ => None,
    });
    let (Some(Some(init)), None) = (lets.next(), lets.next()) else { return false };
    slice_init(body, init).is_some()
        || (depth > 0 && matches!(body.expr(init).kind, HirKind::Local(q) if q != local && slice_local_at(body, q, depth - 1)))
}

/// Whether every mention of the parameter `local` in `body` only reads it
/// (`.len()`, `[i]`, `== "lit"`), so a slice passed for it can stay split
/// once the body is spliced in.
pub fn reads_only(body: &HirBody, local: LocalId) -> bool {
    reads_only_at(body, local, 4, 0)
}

// As [`reads_only`], for a local bound by `lets` `let`s of its own (one
// for a copy, none for a parameter).
fn reads_only_at(body: &HirBody, local: LocalId, depth: u32, lets: usize) -> bool {
    let parent = body.parents();
    let mut any = false;
    let mut bound = 0;
    for (i, e) in body.exprs.iter().enumerate() {
        match &e.kind {
            HirKind::Local(l) if *l == local => {
                let Some(p) = parent[i] else { return false };
                // `let b = s` with `b` read the same way: a copy, which
                // splits with the slice.
                let copy = matches!(body.expr(p).kind, HirKind::Let { local: b, init: Some(v) } if v.0 as usize == i && b != local && depth > 0 && reads_only_at(body, b, depth - 1, 1));
                if !copy && !read(body, p, HirId(i as u32)) {
                    return false;
                }
                any = true;
            }
            HirKind::Let { local: l, .. } if *l == local => {
                bound += 1;
                if bound > lets {
                    return false;
                }
            }
            HirKind::Defer { captures, .. } if captures.contains(&Some(local)) => return false,
            _ => {}
        }
    }
    any && !body.local(local).captured
}
