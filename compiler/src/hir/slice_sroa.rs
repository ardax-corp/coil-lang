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
        let Some(slice) = candidate(body, &parent, local) else {
            continue;
        };
        let target = out.get_or_insert_with(|| body.clone());
        rewrite(target, local, &slice);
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

/// `v` as `match slice_bytes(s, a, e) { Ok(x) => x, Err(_) => "lit" }`.
fn slice_init(body: &HirBody, v: HirId) -> Option<([HirId; 3], LocalId, String)> {
    let HirKind::Match { scrutinee, arms } = &body.expr(v).kind else {
        return None;
    };
    let HirKind::Call {
        callee: Callee::Named { name, .. },
        args,
    } = &body.expr(*scrutinee).kind
    else {
        return None;
    };
    // The `string` builtin (a user function of the same name returns
    // something else).
    let ret = body.expr(*scrutinee).ty.as_ref()?;
    if name != "slice_bytes" || args.len() != 3 || !format!("{ret}").starts_with("Result<string, StringError>") {
        return None;
    }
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

/// The slice `local` is, when it is made by one slice `let` and every
/// other mention reads it.
fn candidate(body: &HirBody, parent: &[Option<HirId>], local: LocalId) -> Option<Slice> {
    let mut slice: Option<Slice> = None;
    let mut reads = 0;
    for (i, e) in body.exprs.iter().enumerate() {
        let id = HirId(i as u32);
        match &e.kind {
            HirKind::Let { local: l, init } if *l == local => {
                let (args, binder, err) = slice_init(body, (*init)?)?;
                if slice.is_some() {
                    return None;
                }
                slice = Some(Slice { at: id, args, binder, err });
            }
            HirKind::Local(l) if *l == local => {
                if !read(body, parent[i]?, id) {
                    return None;
                }
                reads += 1;
            }
            HirKind::Defer { captures, .. } if captures.contains(&Some(local)) => return None,
            HirKind::LetPat { pat, .. } | HirKind::ForIn { pat, .. } if pat.binds(local) => return None,
            HirKind::Match { arms, .. } if arms.iter().any(|a| a.pat.binds(local)) => return None,
            _ => {}
        }
    }
    (reads > 0).then_some(())?;
    slice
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

fn rewrite(body: &mut HirBody, local: LocalId, slice: &Slice) {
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
            HirKind::Local(l) if l == local => {
                let Some(p) = up else { continue };
                match body.expr(p).kind.clone() {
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
            // A clear of the slice clears its source; its `Ok` binder is
            // never bound now.
            HirKind::Clear(xs) if xs.contains(&local) || xs.contains(&slice.binder) => {
                let mut out: Vec<LocalId> = xs.iter().copied().filter(|&x| x != local && x != slice.binder).collect();
                if xs.contains(&local) && !out.contains(&parts.src) {
                    out.push(parts.src);
                }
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
