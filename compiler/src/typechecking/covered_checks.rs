//! E0157: a check a contract already decides.
//!
//! Past `requires n >= 1`, a body's `if n < 1 { … }` never holds: where the
//! clause is checked the optimizer drops it (`mir::cond_fold`), and where it
//! is not the clause still says the caller never passes such an `n`. The
//! same goes for `let p = f(…)` past a callee's `ensures result > 0`. The
//! warning names the clause that covers the check.
//!
//! Deliberately narrow, so it never fires on a check that can hold: only
//! `int` parameters and locals bound to a direct call of a function of the
//! same module that returns `int`; only clauses and checks that compare
//! one name with an integer literal (`&&` splits a clause); only `if`
//! conditions among the body's own statements, up to the first statement
//! that may change the name.

use rustc_hash::FxHashMap as HashMap;
use std::ops::Range;

use parser::ast::{Contract, ContractKind, Expression, LetPattern, Output};
use reporting::{ErrorCode, Label, Message};

/// `name op k`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl Cmp {
    /// `k op name` as `name op' k`.
    fn swap(self) -> Cmp {
        match self {
            Cmp::Lt => Cmp::Gt,
            Cmp::Le => Cmp::Ge,
            Cmp::Gt => Cmp::Lt,
            Cmp::Ge => Cmp::Le,
            other => other,
        }
    }
}

/// What one clause bounds a name to.
#[derive(Clone, Debug)]
pub struct Bound {
    op: Cmp,
    k: i64,
    /// The clause as the warning names it (`requires n >= 1`).
    clause: String,
    /// Where the label goes: the clause, or the call a callee's clause
    /// covers.
    at: Range<usize>,
}

/// What each function of a module ensures about its `int` result: one
/// entry per name the module declares once, with a `-> int` return and at
/// least one `ensures result op k`.
pub fn result_bounds(items: &[Output<'_>]) -> HashMap<String, Vec<Bound>> {
    let mut seen: HashMap<&str, usize> = HashMap::default();
    let mut found: HashMap<String, Vec<Bound>> = HashMap::default();
    for item in items {
        let Expression::Function { name, is_coro, returns, contracts, body: Some(_), .. } = peel_stmt(item).1.as_ref() else {
            continue;
        };
        *seen.entry(name).or_default() += 1;
        let returns_int = returns.as_ref().is_some_and(|r| matches!(r.1.as_ref(), Expression::Type(t) if *t == crate::typechecking::ty::INT));
        if *is_coro || !returns_int {
            continue;
        }
        let mut bounds = Vec::new();
        for c in contracts.iter().filter(|c| c.kind == ContractKind::Ensures) {
            for (who, op, k) in compares(&c.expr) {
                if who == "result" {
                    let clause = format!("{name} ensures {}", c.text);
                    bounds.push(Bound { op, k, clause, at: c.span.into_range() });
                }
            }
        }
        if !bounds.is_empty() {
            found.insert((*name).to_string(), bounds);
        }
    }
    found.retain(|name, _| seen.get(name.as_str()) == Some(&1));
    found
}

/// E0157 for the checks in `body` that `contracts` (on the `int`
/// parameters `int_params`) or a callee's `ensures` in `results` decide.
pub fn covered_checks(
    contracts: &[Contract<'_>],
    int_params: &[&str],
    body: &Output<'_>,
    results: &HashMap<String, Vec<Bound>>,
) -> Vec<Message> {
    let mut facts: HashMap<String, Vec<Bound>> = HashMap::default();
    for c in contracts.iter().filter(|c| c.kind == ContractKind::Requires) {
        for (who, op, k) in compares(&c.expr) {
            if int_params.contains(&who) {
                let clause = format!("requires {}", c.text);
                facts.entry(who.to_string()).or_default().push(Bound { op, k, clause, at: c.span.into_range() });
            }
        }
    }
    let mut out = Vec::new();
    let Expression::Block(stmts) = peel(body).1.as_ref() else { return out };
    for stmt in stmts {
        if facts.is_empty() && results.is_empty() {
            break;
        }
        let stmt = peel_stmt(stmt);
        if let Expression::If(branches) = stmt.1.as_ref() {
            for branch in branches {
                if let Expression::Branch(Some(cond), _) = branch.1.as_ref() {
                    check(cond, &facts, &mut out);
                }
            }
        }
        // What the statement may change goes; a `let` of a call to a
        // function that bounds its result gets that bound.
        facts.retain(|name, _| !changes(stmt, name));
        // `let x = v` parses as `[Variable(x, type), v]`.
        if let Expression::Fragment(items) = stmt.1.as_ref()
            && let [decl, init] = items.as_slice()
            && let Expression::Variable(name, _) = decl.1.as_ref()
            && let Expression::Call { name: callee, .. } = peel(init).1.as_ref()
            && let Expression::Identifier(callee) = callee.1.as_ref()
            && let Some(bounds) = results.get(*callee)
        {
            let at = init.0.into_range();
            let bounds = bounds.iter().map(|b| Bound { at: at.clone(), ..b.clone() }).collect();
            facts.insert((*name).to_string(), bounds);
        }
    }
    out
}

/// Warn when `facts` decide `cond`.
fn check(cond: &Output<'_>, facts: &HashMap<String, Vec<Bound>>, out: &mut Vec<Message>) {
    let Some((name, op, k)) = compare(cond) else { return };
    let Some(bounds) = facts.get(name) else { return };
    let (mut lo, mut hi) = (i64::MIN, i64::MAX);
    let mut not_eq = Vec::new();
    let mut used: Vec<&Bound> = Vec::new();
    for b in bounds {
        let (l, h) = match b.op {
            Cmp::Ne => {
                not_eq.push(b.k);
                used.push(b);
                continue;
            }
            op => match interval(op, b.k) {
                Some(r) => r,
                None => continue,
            },
        };
        if l > lo || h < hi {
            used.push(b);
        }
        lo = lo.max(l);
        hi = hi.min(h);
    }
    if lo > hi {
        return;
    }
    let holds = match op {
        Cmp::Eq | Cmp::Ne => {
            let eq = if k < lo || k > hi || not_eq.contains(&k) {
                Some(false)
            } else if lo == k && hi == k {
                Some(true)
            } else {
                None
            };
            if op == Cmp::Eq { eq } else { eq.map(|v| !v) }
        }
        _ => {
            let Some((l, h)) = interval(op, k) else { return };
            if l <= lo && hi <= h {
                Some(true)
            } else if h < lo || hi < l {
                Some(false)
            } else {
                None
            }
        }
    };
    let Some(holds) = holds else { return };
    let text = if holds { "this check always holds" } else { "this check never holds" };
    let mut msg = Message::warn(ErrorCode::CoveredCheck, text.to_string(), cond.0.into_range());
    let value = if holds { "always true" } else { "never true" };
    msg.push(Label::new(value.to_string(), cond.0.into_range()));
    msg.with_help("remove the check, or the clause if the check should stay".to_string());
    for b in used {
        msg.push(Label::new(format!("`{}` covers it", b.clause), b.at.clone()));
    }
    out.push(msg);
}

/// The `int`s `x` with `x op k`, as `[lo, hi]`; `None` for `!=` and at
/// the edge of the type.
fn interval(op: Cmp, k: i64) -> Option<(i64, i64)> {
    Some(match op {
        Cmp::Lt => (i64::MIN, k.checked_sub(1)?),
        Cmp::Le => (i64::MIN, k),
        Cmp::Gt => (k.checked_add(1)?, i64::MAX),
        Cmp::Ge => (k, i64::MAX),
        Cmp::Eq => (k, k),
        Cmp::Ne => return None,
    })
}

/// Each `name op k` conjunct of `e`.
fn compares<'a>(e: &'a Output<'a>) -> Vec<(&'a str, Cmp, i64)> {
    match peel(e).1.as_ref() {
        Expression::And(l, r) => {
            let mut v = compares(l);
            v.extend(compares(r));
            v
        }
        _ => compare(e).into_iter().collect(),
    }
}

/// `name op k` or `k op name`.
fn compare<'a>(e: &'a Output<'a>) -> Option<(&'a str, Cmp, i64)> {
    let (op, l, r) = match peel(e).1.as_ref() {
        Expression::Le(l, r) => (Cmp::Lt, l, r),
        Expression::Leq(l, r) => (Cmp::Le, l, r),
        Expression::Gt(l, r) => (Cmp::Gt, l, r),
        Expression::Geq(l, r) => (Cmp::Ge, l, r),
        Expression::Eq(l, r) => (Cmp::Eq, l, r),
        Expression::Neq(l, r) => (Cmp::Ne, l, r),
        _ => return None,
    };
    match (name(l), literal(r), literal(l), name(r)) {
        (Some(n), Some(k), _, _) => Some((n, op, k)),
        (_, _, Some(k), Some(n)) => Some((n, op.swap(), k)),
        _ => None,
    }
}

fn name<'a>(e: &'a Output<'a>) -> Option<&'a str> {
    match peel(e).1.as_ref() {
        Expression::Identifier(n) if !n.contains("::") => Some(n),
        _ => None,
    }
}

fn literal(e: &Output<'_>) -> Option<i64> {
    match peel(e).1.as_ref() {
        Expression::Integer(k) => Some(*k),
        Expression::Negate(inner) => match peel(inner).1.as_ref() {
            Expression::Integer(k) => k.checked_neg(),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `e` may give `name` another value, or bind another `name`:
/// an assignment to it, a borrow of it in a closure, a binding of the name
/// anywhere (a `let`, a pattern, a loop variable, a parameter), or a
/// nested function.
fn changes(e: &Output<'_>, name: &str) -> bool {
    let is = |t: &Output<'_>| matches!(peel(t).1.as_ref(), Expression::Identifier(n) if *n == name);
    let hit = match e.1.as_ref() {
        Expression::Assignment(target, _) | Expression::CompoundAssign(target, _, _) => is(target),
        Expression::Adjust { target, .. } => is(target),
        Expression::Variable(n, _) => *n == name,
        Expression::Lambda { borrows, .. } => borrows.contains(&name),
        Expression::Argument { .. } => true,
        Expression::LetDestructure { pattern, .. } => binds(pattern, name),
        Expression::Loop { identifier, pattern, .. } => {
            identifier.as_ref().is_some_and(is) || pattern.as_ref().is_some_and(|p| binds(p, name))
        }
        // A match arm, `if let`, `while let`: their patterns may bind it.
        Expression::Match { .. } | Expression::IfLet { .. } | Expression::WhileLet { .. } => true,
        Expression::Function { .. } => true,
        _ => false,
    };
    if hit {
        return true;
    }
    let mut any = false;
    e.1.for_each_child(&mut |c| any = any || changes(c, name));
    any
}

fn binds(p: &LetPattern<'_>, name: &str) -> bool {
    match p {
        LetPattern::Wildcard => false,
        LetPattern::Binding { name: n } => *n == name,
        LetPattern::Tuple(items) => items.iter().any(|p| binds(p, name)),
        LetPattern::Record(fields) => fields.iter().any(|f| binds(&f.pattern, name)),
    }
}

fn peel<'a>(e: &'a Output<'a>) -> &'a Output<'a> {
    match e.1.as_ref() {
        Expression::Group(inner) | Expression::Expr(inner) => peel(inner),
        _ => e,
    }
}

fn peel_stmt<'a>(e: &'a Output<'a>) -> &'a Output<'a> {
    match e.1.as_ref() {
        Expression::Statement(inner) | Expression::ExprStatement(inner) | Expression::Expr(inner) => peel_stmt(inner),
        _ => e,
    }
}

#[cfg(test)]
#[path = "covered_checks.tests.rs"]
mod tests;
