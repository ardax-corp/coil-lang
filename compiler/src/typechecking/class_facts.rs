//! The `invariant` clauses of a `readonly class`, in a form every module
//! checks and the optimizer may read ([contracts.md](../../../docs/internals/contracts.md),
//! "Facts").
//!
//! An instance of a readonly class never changes, so a clause that held
//! when the object was built holds at every later read. HIR build checks a
//! readonly class's clauses after every `new C(…)`, in any module and at
//! every contract level but `off`, and flags a read of a field a clause
//! bounds below by zero as non-negative ([`ClassFacts::nonneg`]).
//!
//! Only a clause the checker can rebuild in any module is kept: compares
//! and `&&` / `||` / `!` over the object's `int` fields and integer
//! literals ([`InvExpr`]). A clause that names anything else (a call, a
//! constant, another object) leaves the class with no facts, and its
//! clauses are checked as before, only in the defining module and only
//! where the contract level checks invariants.

use rustc_hash::FxHashSet as HashSet;

use parser::ast::{Contract, Expression, Output};

/// A compare in an [`InvExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvCmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

/// A clause over the object's `int` fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvExpr {
    /// `self.name`, an `int` field.
    Field(String),
    Int(i64),
    Cmp(InvCmp, Box<InvExpr>, Box<InvExpr>),
    And(Box<InvExpr>, Box<InvExpr>),
    Or(Box<InvExpr>, Box<InvExpr>),
    Not(Box<InvExpr>),
}

/// One clause: what to check and how its failure reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvClause {
    pub expr: InvExpr,
    /// The clause as written (the default failure message).
    pub text: String,
    pub message: Option<String>,
}

/// A readonly class whose every clause is an [`InvExpr`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassFacts {
    pub clauses: Vec<InvClause>,
    /// Fields every instance holds `>= 0`: a top-level conjunct
    /// `self.f >= k` (`k >= 0`), `self.f > k` (`k >= -1`) or a mirror.
    pub nonneg: HashSet<String>,
}

/// The facts of a class with `invariants`, or `None` when a clause is not
/// an [`InvExpr`]. `int_field(name)` says the class has an `int` field
/// `name`.
pub fn class_facts(invariants: &[Contract<'_>], int_field: impl Fn(&str) -> bool) -> Option<ClassFacts> {
    let mut facts = ClassFacts::default();
    for c in invariants {
        let expr = inv_expr(&c.expr, &int_field)?;
        nonneg_conjuncts(&expr, &mut facts.nonneg);
        facts.clauses.push(InvClause {
            expr,
            text: c.text.to_string(),
            message: c.message.map(str::to_string),
        });
    }
    Some(facts)
}

fn inv_expr(node: &Output<'_>, int_field: &impl Fn(&str) -> bool) -> Option<InvExpr> {
    use Expression as E;
    let two = |l: &Output<'_>, r: &Output<'_>| Some((Box::new(inv_expr(l, int_field)?), Box::new(inv_expr(r, int_field)?)));
    let cmp = |op: InvCmp, l: &Output<'_>, r: &Output<'_>| {
        let (l, r) = two(l, r)?;
        // Both sides `int`: a field or a literal, nothing else compares.
        let int = |e: &InvExpr| matches!(e, InvExpr::Field(_) | InvExpr::Int(_));
        (int(&l) && int(&r)).then_some(InvExpr::Cmp(op, l, r))
    };
    let logic = |e: &InvExpr| !matches!(e, InvExpr::Field(_) | InvExpr::Int(_));
    Some(match node.1.as_ref() {
        E::Group(inner) | E::Expr(inner) => return inv_expr(inner, int_field),
        E::Integer(k) => InvExpr::Int(*k),
        E::Negate(inner) => match inv_expr(inner, int_field)? {
            InvExpr::Int(k) => InvExpr::Int(k.checked_neg()?),
            _ => return None,
        },
        E::Access(base, field) => {
            if !matches!(base.1.as_ref(), E::Identifier("self")) || !int_field(field) {
                return None;
            }
            InvExpr::Field(field.to_string())
        }
        E::Le(l, r) => cmp(InvCmp::Lt, l, r)?,
        E::Leq(l, r) => cmp(InvCmp::Le, l, r)?,
        E::Gt(l, r) => cmp(InvCmp::Gt, l, r)?,
        E::Geq(l, r) => cmp(InvCmp::Ge, l, r)?,
        E::Eq(l, r) => cmp(InvCmp::Eq, l, r)?,
        E::Neq(l, r) => cmp(InvCmp::Ne, l, r)?,
        E::And(l, r) | E::Or(l, r) => {
            let (a, b) = two(l, r)?;
            if !logic(&a) || !logic(&b) {
                return None;
            }
            if matches!(node.1.as_ref(), E::And(..)) {
                InvExpr::And(a, b)
            } else {
                InvExpr::Or(a, b)
            }
        }
        // `!` on a `bool` (the parser's `Not` when the operand is a
        // compare): logical either way, as the operand is never an `int`.
        E::LogicalNot(inner) | E::Not(inner) => {
            let e = inv_expr(inner, int_field)?;
            if !logic(&e) {
                return None;
            }
            InvExpr::Not(Box::new(e))
        }
        _ => return None,
    })
}

/// The fields `e` bounds below by zero in a conjunct that always holds.
fn nonneg_conjuncts(e: &InvExpr, out: &mut HashSet<String>) {
    match e {
        InvExpr::And(a, b) => {
            nonneg_conjuncts(a, out);
            nonneg_conjuncts(b, out);
        }
        InvExpr::Cmp(op, l, r) => {
            // `field op k`, the field on the left.
            let (op, f, k) = match (l.as_ref(), r.as_ref()) {
                (InvExpr::Field(f), InvExpr::Int(k)) => (*op, f, *k),
                (InvExpr::Int(k), InvExpr::Field(f)) => {
                    let mirrored = match op {
                        InvCmp::Lt => InvCmp::Gt,
                        InvCmp::Le => InvCmp::Ge,
                        InvCmp::Gt => InvCmp::Lt,
                        InvCmp::Ge => InvCmp::Le,
                        o => *o,
                    };
                    (mirrored, f, *k)
                }
                _ => return,
            };
            let below = match op {
                InvCmp::Ge | InvCmp::Eq => k >= 0,
                InvCmp::Gt => k >= -1,
                _ => false,
            };
            if below {
                out.insert(f.clone());
            }
        }
        _ => {}
    }
}

/// An `ensures` clause one of whose top-level conjuncts bounds `result`
/// below by a non-negative int (`result >= 0`, `result > -1`, `0 <= result`,
/// `result == 3`).
pub fn bounds_result_nonneg(clause: &Output<'_>) -> bool {
    use Expression as E;
    let result = |e: &Output<'_>| matches!(peel(e), E::Identifier("result"));
    let int = |e: &Output<'_>| match peel(e) {
        E::Integer(k) => Some(*k),
        E::Negate(inner) => match peel(inner) {
            E::Integer(k) => k.checked_neg(),
            _ => None,
        },
        _ => None,
    };
    // `result op k`, the result on the left.
    let bound = |op: InvCmp, l: &Output<'_>, r: &Output<'_>| {
        let (op, k) = if result(l) {
            (op, int(r))
        } else if result(r) {
            let mirrored = match op {
                InvCmp::Lt => InvCmp::Gt,
                InvCmp::Le => InvCmp::Ge,
                InvCmp::Gt => InvCmp::Lt,
                InvCmp::Ge => InvCmp::Le,
                o => o,
            };
            (mirrored, int(l))
        } else {
            return false;
        };
        match (op, k) {
            (InvCmp::Ge | InvCmp::Eq, Some(k)) => k >= 0,
            (InvCmp::Gt, Some(k)) => k >= -1,
            _ => false,
        }
    };
    match peel(clause) {
        E::And(l, r) => bounds_result_nonneg(l) || bounds_result_nonneg(r),
        E::Leq(l, r) => bound(InvCmp::Le, l, r),
        E::Le(l, r) => bound(InvCmp::Lt, l, r),
        E::Gt(l, r) => bound(InvCmp::Gt, l, r),
        E::Geq(l, r) => bound(InvCmp::Ge, l, r),
        E::Eq(l, r) => bound(InvCmp::Eq, l, r),
        _ => false,
    }
}

/// An `ensures` clause that is one lower bound on `result` by a literal
/// `>= 0` and nothing else (`result >= 0`, `result > -1`, `0 <= result`).
/// Such a clause is checked at every contract level but `off`, so the
/// optimizer can build on it at `-O2` as well.
pub fn is_result_floor(clause: &Output<'_>) -> bool {
    !matches!(peel(clause), Expression::And(..) | Expression::Eq(..)) && bounds_result_nonneg(clause)
}

fn peel<'a>(e: &'a Output<'a>) -> &'a Expression<'a> {
    match e.1.as_ref() {
        Expression::Group(inner) | Expression::Expr(inner) => peel(inner),
        other => other,
    }
}

#[cfg(test)]
#[path = "class_facts.tests.rs"]
mod tests;
