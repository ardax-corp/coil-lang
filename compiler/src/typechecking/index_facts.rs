//! Length / in-bounds sidecar facts for `IndexUnchecked` / `ArrayPin`.
//!
//! Fail-closed: facts are `0 <= i < arr.len()` plus length stability. Yield,
//! `ArrayPush`, and calls that may change a length refuse (see
//! [`crate::effects::LengthStability`]; impure calls that only
//! write fields, elements or output keep the facts). Callers may transfer
//! a proven `(arr, i)` pair into a helper when every site agrees.
//!
//! A loop body starts from what holds on every trip, not only the first
//! ([`loop_invariant`]): `i < a.len()` alone does not make `i` non-negative,
//! and a fact the body (or a `continue`) breaks is gone at its top. After
//! the loop, only what held at every test and every `break` holds.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use parser::ast::{AdjustOp, AssignOp, EnumConstructPayload, Expression, Output};

use super::id::NodeId;
use super::infer::{Checker, ForInKind};
use super::ty::{Ty, strip_readonly, vec_element_ty};

const MAX_FACT_ARRAY_ARITY: usize = 32;

type ParamSlot = (String, bool);
type FnParamShape = (String, Vec<ParamSlot>);

#[derive(Clone, Default)]
struct Env {
    /// Names proven `>= 0`: bound to a non-negative constant or to such a
    /// name; `++` / `+= k` (`k > 0`) keep it, `--` drops it.
    nonneg: HashSet<String>,
    /// `(index, array)` pairs with `index < array.len()` in this region.
    lt_len: HashSet<(String, String)>,
    /// Length of this array (or all arrays, if `*`) is no longer stable.
    len_poison: HashSet<String>,
    all_len_poison: bool,
    yielded: bool,
    /// A probe of a loop body ([`loop_invariant`]): facts change as usual,
    /// but nothing is recorded on the checker.
    dry: bool,
    /// The innermost loop's `continue` / `break` facts (see [`Jumps`]).
    jumps: Option<std::rc::Rc<std::cell::RefCell<Jumps>>>,
    /// Names the enclosing function binds (parameters, `let`s, patterns):
    /// a call of one is a call of a function value, whatever function
    /// shares its name.
    bound: std::rc::Rc<HashSet<String>>,
}

/// What holds where a loop body jumps: at every `continue` (another trip
/// starts there) and every `break` (the loop ends there). `None` until the
/// first such jump.
#[derive(Default)]
struct Jumps {
    cont: Option<Facts>,
    brk: Option<Facts>,
}

/// The facts a jump carries.
#[derive(Clone, PartialEq)]
struct Facts {
    nonneg: HashSet<String>,
    lt_len: HashSet<(String, String)>,
}

impl Facts {
    fn of(env: &Env) -> Self {
        Self { nonneg: env.nonneg.clone(), lt_len: env.lt_len.clone() }
    }

    /// What holds on both ways.
    fn meet(self, other: Option<Self>) -> Self {
        match other {
            None => self,
            Some(o) => Self {
                nonneg: self.nonneg.intersection(&o.nonneg).cloned().collect(),
                lt_len: self.lt_len.intersection(&o.lt_len).cloned().collect(),
            },
        }
    }

    fn forget(&mut self, name: &str) {
        self.nonneg.remove(name);
        self.lt_len.retain(|(i, a)| i != name && a != name);
    }

    fn put(self, env: &mut Env) {
        env.nonneg = self.nonneg;
        env.lt_len = self.lt_len;
    }
}

impl Env {
    fn poison_all(&mut self) {
        self.all_len_poison = true;
        self.lt_len.clear();
    }

    fn poison_arr(&mut self, name: &str) {
        self.len_poison.insert(name.to_string());
        self.lt_len.retain(|(_, a)| a != name);
    }

    fn kill_index(&mut self, name: &str) {
        self.lt_len.retain(|(i, _)| i != name);
    }

    /// `name` is another variable from here on.
    fn forget(&mut self, name: &str) {
        self.nonneg.remove(name);
        self.lt_len.retain(|(i, a)| i != name && a != name);
    }

    fn arr_ok(&self, arr: &str) -> bool {
        !self.all_len_poison && !self.len_poison.contains(arr) && !self.yielded
    }

    fn in_bounds(&self, idx: &str, arr: &str) -> bool {
        self.arr_ok(arr)
            && self.nonneg.contains(idx)
            && self.lt_len.contains(&(idx.to_string(), arr.to_string()))
    }

    /// After a finished loop/if: drop stale `i < len` facts, but do not keep
    /// length poison (a completed fill loop leaves a stable length).
    fn finish_nested_region(&mut self, inner: &Env) {
        if inner.yielded {
            self.yielded = true;
            self.lt_len.clear();
            return;
        }
        if inner.all_len_poison {
            self.lt_len.clear();
            return;
        }
        for a in &inner.len_poison {
            self.lt_len.retain(|(_, arr)| arr != a);
        }
    }
}

struct CallSite {
    callee: String,
    args: Vec<Option<String>>,
    lt_len: HashSet<(String, String)>,
    nonneg: HashSet<String>,
    arr_ok: HashSet<String>,
}

/// Fill length / in-bounds sets on [`Checker`] after inference.
pub fn analyze_index_facts(checker: &mut Checker, ast: &Output<'_>) {
    checker.in_bounds_index.clear();
    checker.nonneg_expr.clear();
    checker.pin_params.clear();
    checker.for_in_pin.clear();
    checker.for_in_pin_spans.clear();
    checker.nonneg_result_fns = nonneg_result_fns(checker, ast);

    // A call only poisons lengths when it can change one; pure is too strict.
    let pure = checker.length_stability.fns.clone();
    let mut calls: Vec<CallSite> = Vec::new();
    let mut used_as_value: HashSet<String> = HashSet::default();
    collect_value_uses(ast, &mut used_as_value);

    let mut shapes: Vec<FnShape> = Vec::new();
    collect_fn_shapes(checker, ast, &mut shapes);

    walk_tree(checker, ast, &pure, &mut Env::default(), &mut calls);

    // Looking each function's body and calls up by a walk of the whole
    // program made this quadratic in the number of functions (#1857).
    let mut bodies = HashMap::default();
    fn_bodies(ast, &mut bodies);
    apply_interproc(checker, &bodies, &shapes, &calls, &used_as_value);
    pin_callee_proven_params(checker, &bodies, &shapes);
}

type FnShape = (String, Vec<ParamSlot>);

fn collect_fn_shapes(
    checker: &Checker,
    ast: &Output<'_>,
    out: &mut Vec<FnShape>,
) {
    match ast.1.as_ref() {
        Expression::Program(items) | Expression::Block(items) | Expression::Fragment(items) => {
            for item in items {
                collect_fn_shapes(checker, item, out);
            }
        }
        Expression::Module(_, body) => collect_fn_shapes(checker, body, out),
        Expression::Function {
            name,
            args,
            body: Some(body),
            ..
        } => {
            out.push(((*name).to_string(), param_list(checker, args)));
            collect_fn_shapes(checker, body, out);
        }
        Expression::Implementation { methods, .. } => {
            for m in methods {
                collect_fn_shapes(checker, m, out);
            }
        }
        Expression::Method(_, inner) | Expression::Member(inner) => {
            collect_fn_shapes(checker, inner, out)
        }
        _ => walk_children(ast, &mut |c| collect_fn_shapes(checker, c, out)),
    }
}

fn param_list(checker: &Checker, args: &Output<'_>) -> Vec<ParamSlot> {
    let mut out = Vec::new();
    let kids: &[Output<'_>] = match args.1.as_ref() {
        Expression::Fragment(xs) => xs,
        Expression::Argument { .. } => {
            if let Some(p) = one_param(checker, args) {
                out.push(p);
            }
            return out;
        }
        _ => return out,
    };
    for a in kids {
        if let Some(p) = one_param(checker, a) {
            out.push(p);
        }
    }
    out
}

fn one_param(checker: &Checker, a: &Output<'_>) -> Option<ParamSlot> {
    let Expression::Argument { name, ty, .. } = a.1.as_ref() else {
        return None;
    };
    let id = nid(checker, a)?;
    let arrayish = checker.lookup_at(id).as_ref().is_some_and(is_arrayish)
        || ty.as_ref().is_some_and(ann_is_vec)
        || name_ty(checker, a).is_some_and(|t| is_arrayish(&t));
    Some(((*name).to_string(), arrayish))
}

fn ann_is_vec(ty: &Output<'_>) -> bool {
    match peel(ty).1.as_ref() {
        Expression::TypeApp { name, .. } => *name == "Vec" || *name == common::BUILTIN_VEC_TYPE,
        Expression::Type(n) | Expression::Identifier(n) => {
            *n == "Vec" || *n == common::BUILTIN_VEC_TYPE
        }
        _ => false,
    }
}

fn name_ty(checker: &Checker, node: &Output<'_>) -> Option<Ty> {
    nid(checker, node).and_then(|id| checker.lookup_at(id))
}

fn is_arrayish(ty: &Ty) -> bool {
    let ty = strip_readonly(ty);
    vec_element_ty(ty).is_some() || matches!(ty, Ty::Array { .. })
}

fn nid(checker: &Checker, node: &Output<'_>) -> Option<NodeId> {
    checker.id_table().id_of_output(node)
}

fn mark_nonneg_node(checker: &mut Checker, node: &Output<'_>) {
    if let Some(id) = nid(checker, node) {
        checker.nonneg_expr.insert(id);
    }
}

fn peel<'a>(expr: &'a Output<'a>) -> &'a Output<'a> {
    match expr.1.as_ref() {
        Expression::Expr(inner)
        | Expression::Group(inner)
        | Expression::Statement(inner)
        | Expression::ExprStatement(inner) => peel(inner),
        Expression::Fragment(items) if items.len() == 1 => peel(&items[0]),
        _ => expr,
    }
}

fn ident_name(expr: &Output<'_>) -> Option<String> {
    match peel(expr).1.as_ref() {
        Expression::Identifier(n) => Some((*n).to_string()),
        Expression::NamedArg(_, v) => ident_name(v),
        _ => None,
    }
}

/// `a.len()`.
fn len_of_array(expr: &Output<'_>) -> Option<String> {
    match peel(expr).1.as_ref() {
        Expression::Call { name, .. } => match peel(name).1.as_ref() {
            Expression::Access(recv, field) if *field == "len" => ident_name(recv),
            _ => None,
        },
        Expression::Access(recv, field) if *field == "len" => ident_name(recv),
        _ => None,
    }
}

fn proves_nonneg(expr: &Output<'_>) -> Option<String> {
    match peel(expr).1.as_ref() {
        Expression::Geq(l, r) => match (ident_name(l), peel(r).1.as_ref()) {
            (Some(i), Expression::Integer(n)) if *n >= 0 => Some(i),
            _ => None,
        },
        Expression::Gt(l, r) => match (ident_name(l), peel(r).1.as_ref()) {
            (Some(i), Expression::Integer(n)) if *n >= -1 => Some(i),
            _ => None,
        },
        Expression::Leq(l, r) => match (peel(l).1.as_ref(), ident_name(r)) {
            (Expression::Integer(n), Some(i)) if *n >= 0 => Some(i),
            _ => None,
        },
        Expression::And(l, r) | Expression::BitAnd(l, r) => {
            proves_nonneg(l).or_else(|| proves_nonneg(r))
        }
        _ => None,
    }
}
fn strict_lt_len(expr: &Output<'_>) -> Option<(String, String)> {
    match peel(expr).1.as_ref() {
        Expression::Le(l, r) => {
            let i = ident_name(l)?;
            let a = len_of_array(r)?;
            Some((i, a))
        }
        Expression::Gt(l, r) => {
            let a = len_of_array(l)?;
            let i = ident_name(r)?;
            Some((i, a))
        }
        Expression::And(l, r) | Expression::BitAnd(l, r) => {
            strict_lt_len(l).or_else(|| strict_lt_len(r))
        }
        _ => None,
    }
}

/// `init` calls a free function of this module whose `ensures` bounds its
/// result `>= 0` ([`nonneg_result_fns`]), by its own name (not a function
/// value the caller binds under it).
fn nonneg_call(checker: &Checker, env: &Env, init: &Output<'_>) -> bool {
    match peel(init).1.as_ref() {
        Expression::Call { name, .. } => match peel(name).1.as_ref() {
            Expression::Identifier(f) => !env.bound.contains(*f) && checker.nonneg_result_fns.contains(*f),
            _ => false,
        },
        _ => false,
    }
}

/// The free functions of `ast` whose `ensures` bounds the result `>= 0`,
/// when that clause holds at run time: checked (`--contracts all`), or
/// proved by a complete `coil verify` proof of the entry module while
/// `requires` (which the proof assumes) are checked. A name defined more
/// than once in the module (a nested module's function, a method) is left
/// out: a bare call of it may mean another.
fn nonneg_result_fns(checker: &Checker, ast: &Output<'_>) -> HashSet<String> {
    let level = crate::hir::contract_level();
    if !level.checks_requires() {
        return HashSet::default();
    }
    let entry = checker.current_module().is_empty();
    let mut seen: HashMap<String, usize> = HashMap::default();
    let mut found: HashSet<String> = HashSet::default();
    fn walk<'a>(
        ast: &'a Output<'a>,
        top: bool,
        seen: &mut HashMap<String, usize>,
        hit: &mut dyn FnMut(&str, &[parser::ast::Contract<'a>]) -> bool,
        found: &mut HashSet<String>,
    ) {
        match ast.1.as_ref() {
            Expression::Program(items) | Expression::Block(items) | Expression::Fragment(items) => {
                for item in items {
                    walk(item, top, seen, hit, found);
                }
            }
            Expression::Module(_, body) => walk(body, false, seen, hit, found),
            Expression::Function { name, is_coro, contracts, body, .. } => {
                *seen.entry((*name).to_string()).or_default() += 1;
                if top && !*is_coro && body.is_some() && hit(name, contracts) {
                    found.insert((*name).to_string());
                }
                if let Some(body) = body {
                    walk(body, false, seen, hit, found);
                }
            }
            Expression::Implementation { methods, .. } => {
                for m in methods {
                    walk(m, false, seen, hit, found);
                }
            }
            Expression::Method(_, inner) | Expression::Member(inner) => walk(inner, false, seen, hit, found),
            _ => {}
        }
    }
    let mut hit = |name: &str, contracts: &[parser::ast::Contract<'_>]| {
        contracts.iter().any(|c| {
            c.kind == parser::ast::ContractKind::Ensures
                && super::class_facts::bounds_result_nonneg(&c.expr)
                && (level.checks_ensures() || super::class_facts::is_result_floor(&c.expr) || entry && proved(name, c))
        })
    };
    walk(ast, true, &mut seen, &mut hit, &mut found);
    found.retain(|f| seen.get(f) == Some(&1));
    found
}

/// A complete `coil verify` proof of the entry module covers `c`.
fn proved(name: &str, c: &parser::ast::Contract<'_>) -> bool {
    crate::verify::proof::with_proof(|proof| {
        proof.is_some_and(|p| {
            p.complete && p.checks.iter().any(|(f, start, end, _)| f == name && *start == c.span.start && *end == c.span.end)
        })
    })
}

fn is_nonneg_const(expr: &Output<'_>) -> bool {
    matches!(peel(expr).1.as_ref(), Expression::Integer(n) if *n >= 0)
}

fn positive_int_const(expr: &Output<'_>) -> Option<i64> {
    match peel(expr).1.as_ref() {
        Expression::Integer(n) if *n > 0 => Some(*n),
        _ => None,
    }
}

fn is_immediate(expr: &Output<'_>) -> bool {
    matches!(
        peel(expr).1.as_ref(),
        Expression::Integer(_) | Expression::Float(_) | Expression::Bool(_) | Expression::String(_)
    )
}

fn array_lit_refuses_fact(items: &[Output<'_>]) -> bool {
    items.len() > MAX_FACT_ARRAY_ARITY || items.iter().any(|e| !is_immediate(e))
}

fn walk_tree(
    checker: &mut Checker,
    ast: &Output<'_>,
    pure: &HashSet<String>,
    env: &mut Env,
    calls: &mut Vec<CallSite>,
) {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| walk_tree_level(checker, ast, pure, env, calls))
}

fn walk_tree_level(
    checker: &mut Checker,
    ast: &Output<'_>,
    pure: &HashSet<String>,
    env: &mut Env,
    calls: &mut Vec<CallSite>,
) {
    // A pattern's names are new variables: what is known of outer ones of
    // the same names does not hold for them. (A `for`'s are `walk_loop`'s.)
    if matches!(ast.1.as_ref(), Expression::Match { .. } | Expression::IfLet { .. } | Expression::WhileLet { .. } | Expression::LetDestructure { .. }) {
        let mut names = HashSet::default();
        super::purity::own_binders(ast, checker.bare_cases(), &mut names);
        for name in &names {
            env.forget(name);
        }
    }
    match ast.1.as_ref() {
        // `let x = v` parses as `[Variable(x, type), v]`: `x` takes `v`.
        Expression::Fragment(items)
            if let [decl, value] = items.as_slice()
                && let Expression::Variable(name, _) = decl.1.as_ref() =>
        {
            walk_tree(checker, value, pure, env, calls);
            bind_name(checker, env, name, value);
        }
        Expression::Program(items)
        | Expression::Block(items)
        | Expression::Fragment(items) => {
            for item in items {
                walk_tree(checker, item, pure, env, calls);
            }
        }
        Expression::Module(_, body) => walk_tree(checker, body, pure, env, calls),
        Expression::Function {
            args,
            body: Some(body),
            ..
        }
        | Expression::Lambda { args, body, .. } => {
            let mut inner = Env::default();
            // A lambda also sees what its function binds.
            let mut bound = if matches!(ast.1.as_ref(), Expression::Lambda { .. }) { (*env.bound).clone() } else { HashSet::default() };
            super::purity::collect_binders(args, checker.bare_cases(), &mut bound);
            super::purity::collect_binders(body, checker.bare_cases(), &mut bound);
            inner.bound = std::rc::Rc::new(bound);
            // Params start nonneg only for ints we cannot prove; indices are
            // proven via caller transfer or a local `i < len` header.
            walk_tree(checker, body, pure, &mut inner, calls);
        }
        Expression::TestCase { body, .. } => {
            let mut inner = Env::default();
            let mut bound = HashSet::default();
            super::purity::collect_binders(body, checker.bare_cases(), &mut bound);
            inner.bound = std::rc::Rc::new(bound);
            walk_tree(checker, body, pure, &mut inner, calls);
        }
        Expression::Implementation { methods, .. } => {
            for m in methods {
                walk_tree(checker, m, pure, env, calls);
            }
        }
        Expression::Method(_, inner) | Expression::Member(inner) => {
            walk_tree(checker, inner, pure, env, calls)
        }
        Expression::Statement(inner)
        | Expression::Expr(inner)
        | Expression::ExprStatement(inner)
        | Expression::Group(inner)
        | Expression::Return(inner)
        | Expression::ImplicitReturn(inner)
        | Expression::Raise(inner)
        | Expression::Try(inner)
        | Expression::LogicalNot(inner)
        | Expression::Cast(inner, _)
        | Expression::TypeOf(inner)
        | Expression::Readonly(inner)
        | Expression::Panic(inner)
        | Expression::Access(inner, _)
        | Expression::OptionalAccess(inner, _)
        | Expression::NamedArg(_, inner)
        | Expression::Spread(inner)
        | Expression::Defer { body: inner, .. } => {
            walk_tree(checker, inner, pure, env, calls);
        }
        Expression::Yield(inner) | Expression::YieldFrom(inner) => {
            env.yielded = true;
            env.lt_len.clear();
            walk_tree(checker, inner, pure, env, calls);
        }
        // An operator on a class, an enum or a type parameter runs the
        // type's trait impl: user code that may resize, as a call may
        // (#2438).
        Expression::Negate(inner) | Expression::Not(inner) | Expression::Positive(inner) => {
            walk_tree(checker, inner, pure, env, calls);
            if operand_runs_user_code(checker, inner) {
                env.poison_all();
            }
        }
        Expression::And(a, b)
        | Expression::Or(a, b)
        | Expression::Coalesce(a, b)
        | Expression::Range {
            start: a, end: b, ..
        } => {
            walk_tree(checker, a, pure, env, calls);
            walk_tree(checker, b, pure, env, calls);
        }
        Expression::Add(a, b)
        | Expression::Sub(a, b)
        | Expression::Mul(a, b)
        | Expression::Div(a, b)
        | Expression::Mod(a, b)
        | Expression::Pow(a, b)
        | Expression::Shl(a, b)
        | Expression::Shr(a, b)
        | Expression::Xor(a, b)
        | Expression::BitAnd(a, b)
        | Expression::BitOr(a, b)
        | Expression::Eq(a, b)
        | Expression::Neq(a, b)
        | Expression::Le(a, b)
        | Expression::Gt(a, b)
        | Expression::Leq(a, b)
        | Expression::Geq(a, b) => {
            walk_tree(checker, a, pure, env, calls);
            walk_tree(checker, b, pure, env, calls);
            if operand_runs_user_code(checker, a) || operand_runs_user_code(checker, b) {
                env.poison_all();
            }
        }
        // `let x` (its type, if any, is the second field): a new `x`
        // that holds nothing known yet.
        Expression::Variable(name, _) => {
            env.nonneg.remove(*name);
            env.kill_index(name);
        }
        Expression::Constant(name_n, Some(init), ..) => {
            walk_tree(checker, init, pure, env, calls);
            if let Expression::Identifier(name) = name_n.1.as_ref() {
                bind_name(checker, env, name, init);
            }
        }
        Expression::Assignment(lhs, rhs) => {
            walk_tree(checker, rhs, pure, env, calls);
            walk_tree(checker, lhs, pure, env, calls);
            apply_assign(checker, env, lhs, rhs, None);
        }
        Expression::CompoundAssign(lhs, op, rhs) => {
            walk_tree(checker, rhs, pure, env, calls);
            walk_tree(checker, lhs, pure, env, calls);
            if operand_runs_user_code(checker, lhs) || operand_runs_user_code(checker, rhs) {
                env.poison_all();
            }
            apply_assign(checker, env, lhs, rhs, Some(*op));
        }
        Expression::Adjust { op, target, .. } => {
            walk_tree(checker, target, pure, env, calls);
            // `++` keeps a non-negative value non-negative; it does not make
            // a negative one so. `--` may take it below zero.
            if let Some(n) = ident_name(target) {
                if matches!(op, AdjustOp::Dec) {
                    env.nonneg.remove(&n);
                }
                env.kill_index(&n);
            }
        }
        Expression::Continue | Expression::Break => {
            if let Some(j) = &env.jumps {
                let mut j = j.borrow_mut();
                let at = Facts::of(env);
                if matches!(ast.1.as_ref(), Expression::Continue) {
                    j.cont = Some(at.meet(j.cont.take()));
                } else {
                    j.brk = Some(at.meet(j.brk.take()));
                }
            }
        }
        Expression::If(branches) => walk_if(checker, branches, pure, env, calls),
        Expression::Branch(cond, body) => {
            if let Some(c) = cond {
                walk_tree(checker, c, pure, env, calls);
                if let Some((i, a)) = strict_lt_len(c) {
                    env.lt_len.insert((i, a));
                }
            }
            walk_tree(checker, body, pure, env, calls);
        }
        Expression::Loop {
            contracts: _,
            identifier,
            pattern: _,
            iterable,
            body,
        } => walk_loop(WalkLoopArgs {
            checker,
            loop_node: ast,
            identifier: identifier.as_ref(),
            iterable,
            body,
            pure,
            env,
            calls,
        }),
        Expression::Call { name, args } => {
            walk_tree(checker, name, pure, env, calls);
            if let Some(args) = args {
                for a in args {
                    walk_tree(checker, a, pure, env, calls);
                }
            }
            note_call(checker, env, calls, name, args.as_deref(), pure);
            if !env.dry && nonneg_call(checker, env, ast) {
                mark_nonneg_node(checker, ast);
            }
        }
        Expression::Identifier(name) => {
            if env.nonneg.contains(*name) && !env.dry {
                mark_nonneg_node(checker, ast);
            }
        }
        Expression::Integer(n) if *n >= 0 && !env.dry => mark_nonneg_node(checker, ast),
        Expression::Index(base, Some(idx)) => {
            walk_tree(checker, base, pure, env, calls);
            walk_tree(checker, idx, pure, env, calls);
            if let (Some(arr), Some(i)) = (ident_name(base), ident_name(idx))
                && env.in_bounds(&i, &arr)
                && !env.dry
                && let Some(id) = nid(checker, ast)
            {
                checker.in_bounds_index.insert(id);
            }
        }
        Expression::Index(base, None) => walk_tree(checker, base, pure, env, calls),
        Expression::Array(items) => {
            for it in items {
                walk_tree(checker, it, pure, env, calls);
            }
        }
        Expression::Tuple(items) => {
            for it in items {
                walk_tree(checker, it, pure, env, calls);
            }
        }
        Expression::Match { scrutinee, arms } => {
            walk_tree(checker, scrutinee, pure, env, calls);
            for arm in arms {
                walk_tree(checker, &arm.body, pure, env, calls);
            }
        }
        Expression::Construct { enum_name, variant_name, fields } => match fields {
            // `Owner::name()` is a call when `name` is a static method, and
            // its bare value counts as one (#2746).
            EnumConstructPayload::Unit | EnumConstructPayload::Empty => {
                if static_method_call(checker, enum_name, variant_name) && !pure.contains(&format!("{enum_name}::{variant_name}")) {
                    env.poison_all();
                }
            }
            EnumConstructPayload::Tuple(args) => {
                for a in args {
                    walk_tree(checker, a, pure, env, calls);
                }
                // `Owner::name(..)` that is no enum constructor is a call
                // of a static method (the parser reads both the same).
                let builds = checker.tag_for(enum_name, variant_name).is_some()
                    || (*enum_name == "Vec" && matches!(*variant_name, "new" | "with_capacity" | "from"));
                if !builds && !pure.contains(&format!("{enum_name}::{variant_name}")) {
                    env.poison_all();
                }
            }
            EnumConstructPayload::Record(parts) => {
                for p in parts {
                    walk_tree(checker, &p.value, pure, env, calls);
                }
            }
        },
        Expression::Instantiate(class, args) => {
            walk_tree(checker, class, pure, env, calls);
            if let Some(args) = args {
                for a in args {
                    walk_tree(checker, a, pure, env, calls);
                }
            }
        }
        Expression::LetDestructure { rhs, .. } => walk_tree(checker, rhs, pure, env, calls),
        Expression::Resume(t, arg) => {
            walk_tree(checker, t, pure, env, calls);
            if let Some(a) = arg {
                walk_tree(checker, a, pure, env, calls);
            }
            env.poison_all();
        }
        Expression::Dict(fields) => {
            for f in fields {
                walk_tree(checker, &f.value, pure, env, calls);
            }
        }
        _ => walk_children(ast, &mut |c| walk_tree(checker, c, pure, env, calls)),
    }
}

fn bind_name(checker: &Checker, env: &mut Env, name: &str, init: &Output<'_>) {
    // `name` now holds another value: no fact about the old one holds, as
    // an index or as an array.
    env.kill_index(name);
    env.lt_len.retain(|(_, a)| a != name);
    if is_nonneg_const(init) || nonneg_call(checker, env, init) {
        env.nonneg.insert(name.to_string());
    } else if let Some(src) = ident_name(init) {
        if env.nonneg.contains(&src) {
            env.nonneg.insert(name.to_string());
        } else {
            env.nonneg.remove(name);
        }
    } else {
        env.nonneg.remove(name);
    }
    if let Expression::Array(items) = peel(init).1.as_ref()
        && array_lit_refuses_fact(items)
    {
        env.poison_arr(name);
    }
    let _ = checker;
}

fn apply_assign(
    checker: &Checker,
    env: &mut Env,
    lhs: &Output<'_>,
    rhs: &Output<'_>,
    compound: Option<AssignOp>,
) {
    match peel(lhs).1.as_ref() {
        Expression::Identifier(n) => {
            // `i += k` / `i = i + k` (`k > 0`) keeps a non-negative `i` so;
            // it does not make a negative one non-negative.
            if matches!(compound, Some(AssignOp::Add)) && positive_int_const(rhs).is_some() {
                env.kill_index(n);
                return;
            }
            if compound.is_none() {
                if let Expression::Add(l, r) = peel(rhs).1.as_ref()
                    && ident_name(l).as_deref() == Some(*n)
                    && positive_int_const(r).is_some()
                {
                    env.kill_index(n);
                    return;
                }
                bind_name(checker, env, n, rhs);
            } else {
                env.kill_index(n);
                env.nonneg.remove(*n);
            }
        }
        Expression::Index(base, _) => {
            // Element store does not change length.
            let _ = base;
        }
        Expression::Access(_, _) => env.poison_all(),
        _ => {}
    }
}

fn walk_if(
    checker: &mut Checker,
    branches: &[Output<'_>],
    pure: &HashSet<String>,
    env: &mut Env,
    calls: &mut Vec<CallSite>,
) {
    if branches.is_empty() {
        return;
    }
    let start = env.clone();
    for br in branches {
        let (cond, body) = match br.1.as_ref() {
            Expression::Branch(c, b) => (c.as_ref(), b),
            _ => {
                walk_tree(checker, br, pure, env, calls);
                continue;
            }
        };
        let mut branch_env = start.clone();
        if let Some(c) = cond {
            walk_tree(checker, c, pure, &mut branch_env, calls);
            if let Some(i) = proves_nonneg(c) {
                branch_env.nonneg.insert(i);
            }
            if let Some((i, a)) = strict_lt_len(c)
                && branch_env.nonneg.contains(&i)
                && branch_env.arr_ok(&a)
            {
                branch_env.lt_len.insert((i, a));
            }
        }
        walk_tree(checker, body, pure, &mut branch_env, calls);
        env.finish_nested_region(&branch_env);
        env.nonneg = env
            .nonneg
            .intersection(&branch_env.nonneg)
            .cloned()
            .collect();
    }
}

struct WalkLoopArgs<'a> {
    checker: &'a mut Checker,
    loop_node: &'a Output<'a>,
    identifier: Option<&'a Output<'a>>,
    iterable: &'a Output<'a>,
    body: &'a Output<'a>,
    pure: &'a HashSet<String>,
    env: &'a mut Env,
    calls: &'a mut Vec<CallSite>,
}

fn walk_loop(args: WalkLoopArgs<'_>) {
    let WalkLoopArgs {
        checker,
        loop_node,
        identifier,
        iterable,
        body,
        pure,
        env,
        calls,
    } = args;
    if let Some(binding) = identifier {
        // for-in
        walk_tree(checker, iterable, pure, env, calls);
        // Anything but an array, a tuple or a range runs an iterator's
        // `next` or resumes a generator before each trip: user code that
        // may resize (#2438).
        let builtin = matches!(
            checker.for_in_info_for_span(loop_node.0.start, loop_node.0.end).map(|i| &i.kind),
            Some(ForInKind::Array | ForInKind::Tuple { .. } | ForInKind::Range { .. })
        );
        if !builtin {
            env.poison_all();
        }
        // The binding is a variable of its own, set anew at every trip's top:
        // a fact of an outer one of its name is not its, and a range that
        // starts at no less than zero gives it no less.
        let mut entry = env.clone();
        let mut names = HashSet::default();
        super::purity::own_binders(loop_node, checker.bare_cases(), &mut names);
        for name in &names {
            entry.forget(name);
        }
        if let (Some(name), Expression::Range { start, .. }) = (ident_name(binding), peel(iterable).1.as_ref())
            && (is_nonneg_const(start) || len_of_array(start).is_some() || ident_name(start).is_some_and(|s| env.nonneg.contains(&s)))
        {
            entry.nonneg.insert(name);
        }
        let (mut body_env, mut at_top) = loop_invariant(checker, body, pure, &entry, None);
        for name in &names {
            at_top.forget(name);
        }
        let jumps = std::rc::Rc::new(std::cell::RefCell::new(Jumps::default()));
        body_env.jumps = Some(jumps.clone());
        let arr_name = ident_name(iterable);
        let kind_array = nid(checker, loop_node)
            .and_then(|id| checker.for_in_info_at(id))
            .is_some_and(|i| matches!(i.kind, ForInKind::Array))
            || checker
                .for_in_info_for_span(loop_node.0.start, loop_node.0.end)
                .is_some_and(|i| matches!(i.kind, ForInKind::Array))
            || nid(checker, iterable)
                .and_then(|id| checker.lookup_at(id))
                .as_ref()
                .is_some_and(is_arrayish);
        walk_tree(checker, body, pure, &mut body_env, calls);
        let stable = !body_env.yielded
            && !body_env.all_len_poison
            && arr_name
                .as_ref()
                .is_none_or(|a| !body_env.len_poison.contains(a));
        if kind_array && stable && !env.yielded && !env.dry {
            if let Some(id) = nid(checker, loop_node) {
                checker.for_in_pin.insert(id);
            }
            checker
                .for_in_pin_spans
                .insert((loop_node.0.start, loop_node.0.end));
        }
        // The loop ends at a trip's top (no element left) or at a `break`.
        let left = jumps.borrow_mut().brk.take();
        at_top.meet(left).put(env);
        env.finish_nested_region(&body_env);
        return;
    }

    // while cond { body }
    walk_tree(checker, iterable, pure, env, calls);
    let header = strict_lt_len(iterable);
    let (mut body_env, at_top) = loop_invariant(checker, body, pure, env, header.as_ref());
    let jumps = std::rc::Rc::new(std::cell::RefCell::new(Jumps::default()));
    body_env.jumps = Some(jumps.clone());
    walk_tree(checker, body, pure, &mut body_env, calls);
    // The loop ends at its test (on a trip's top) or at a `break`.
    at_top.meet(jumps.borrow_mut().brk.take()).put(env);
    env.finish_nested_region(&body_env);
    if let Some((i, _)) = header {
        env.kill_index(&i);
    }
}

/// The facts at the top of every trip through a loop `body` entered with
/// `entry`. The body is walked once per facts tried (dry: nothing is
/// recorded), keeping what holds at its end as well as its top: a fact the
/// body keeps holds on every trip, one it may break (`j = j - 1`, `i += 1`
/// after `i < a.len()`, a push) only on the first. `header` is the loop
/// test's `i < a.len()`: true at each top, so in bounds while `i` stays
/// non-negative. Fail-closed: no fixpoint within a few rounds keeps
/// nothing.
fn loop_invariant(
    checker: &mut Checker,
    body: &Output<'_>,
    pure: &HashSet<String>,
    entry: &Env,
    header: Option<&(String, String)>,
) -> (Env, Facts) {
    let with_header = |env: &Env| {
        let mut env = env.clone();
        if let Some((i, a)) = header
            && env.nonneg.contains(i)
            && env.arr_ok(a)
        {
            env.lt_len.insert((i.clone(), a.clone()));
        }
        env
    };
    let mut top = entry.clone();
    for _ in 0..4 {
        let mut probe = with_header(&top);
        probe.dry = true;
        let jumps = std::rc::Rc::new(std::cell::RefCell::new(Jumps::default()));
        probe.jumps = Some(jumps.clone());
        walk_tree(checker, body, pure, &mut probe, &mut Vec::new());
        // The next trip starts from the body's end or from a `continue`.
        let back = Facts::of(&probe).meet(jumps.borrow_mut().cont.take());
        let kept = Facts::of(&top).meet(Some(back));
        if kept == Facts::of(&top) {
            return (with_header(&top), kept);
        }
        kept.put(&mut top);
    }
    let none = Facts { nonneg: HashSet::default(), lt_len: HashSet::default() };
    none.clone().put(&mut top);
    (top, none)
}

fn note_call(
    checker: &Checker,
    env: &mut Env,
    calls: &mut Vec<CallSite>,
    name: &Output<'_>,
    args: Option<&[Output<'_>]>,
    pure: &HashSet<String>,
) {
    let callee = match peel(name).1.as_ref() {
        Expression::Identifier(n) => Some((*n).to_string()),
        Expression::Access(recv, field) => {
            // Only the built-in `len` and `push` are known: a user type's
            // method of either name is a call like any other (#2438).
            let recv_ty = checker.ty_at_span((recv.0.start, recv.0.end));
            let recv_ty = recv_ty.as_ref().map(strip_readonly);
            match *field {
                "len" if recv_ty.is_some_and(Checker::is_structural_len_ty_for_codegen) => {}
                "push" if recv_ty.is_some_and(|t| vec_element_ty(t).is_some()) => match ident_name(recv) {
                    Some(arr) => env.poison_arr(&arr),
                    None => env.poison_all(),
                },
                _ => env.poison_all(),
            }
            None
        }
        // `module::f(..)`, and a static method the parser did not read as
        // a construction: length-stable when the walk says so.
        Expression::QualifiedAccess { owner, member } => {
            if !pure.contains(&format!("{owner}::{member}")) {
                env.poison_all();
            }
            None
        }
        _ => {
            env.poison_all();
            None
        }
    };
    let Some(callee) = callee else {
        return;
    };
    let arg_names: Vec<Option<String>> = args.unwrap_or(&[]).iter().map(ident_name).collect();
    let mut arr_ok = HashSet::default();
    for a in arg_names.iter().flatten() {
        if env.arr_ok(a) {
            arr_ok.insert(a.clone());
        }
    }
    if env.dry {
        // A name the function binds is a function value: anything may be
        // behind it.
        if env.bound.contains(&callee) || !pure.contains(&callee) {
            env.poison_all();
        }
        return;
    }
    calls.push(CallSite {
        callee: callee.clone(),
        args: arg_names,
        lt_len: env.lt_len.clone(),
        nonneg: env.nonneg.clone(),
        arr_ok,
    });
    if env.bound.contains(&callee) || !pure.contains(&callee) {
        env.poison_all();
    }
}

/// Whether `Owner::name` written with no arguments (`Owner::name()`, which
/// the parser reads as the unit construction `Owner::name`) calls a static
/// method: an inherent one of `Owner`, or a trait's (`K::default()`,
/// `T::make()`), and no enum constructor. Otherwise it reads a class static.
pub(super) fn static_method_call(checker: &Checker, owner: &str, name: &str) -> bool {
    if checker.tag_for(owner, name).is_some() || (owner == "Vec" && matches!(name, "new" | "with_capacity")) {
        return false;
    }
    checker.is_static_method(owner, name) || checker.generics().typeclasses.values().any(|t| t.methods.iter().any(|m| m.name == name))
}

/// Whether an operator with this operand runs a user's trait impl
/// ([`crate::effects::operator_runs_user_code`]), by the operand's type.
fn operand_runs_user_code(checker: &Checker, operand: &Output<'_>) -> bool {
    crate::effects::operator_runs_user_code(checker.ty_at_span((operand.0.start, operand.0.end)).as_ref())
}

fn collect_value_uses(ast: &Output<'_>, used: &mut HashSet<String>) {
    match ast.1.as_ref() {
        Expression::Call { name, args } => {
            // Callee position is not a value use of the function ident.
            if !matches!(peel(name).1.as_ref(), Expression::Identifier(_)) {
                collect_value_uses(name, used);
            } else {
                walk_children(name, &mut |c| collect_value_uses(c, used));
            }
            if let Some(args) = args {
                for a in args {
                    collect_value_uses(a, used);
                }
            }
        }
        Expression::Identifier(n) => {
            used.insert((*n).to_string());
        }
        _ => walk_children(ast, &mut |c| collect_value_uses(c, used)),
    }
}

fn apply_interproc(
    checker: &mut Checker,
    bodies: &HashMap<&str, &Output<'_>>,
    shapes: &[FnParamShape],
    calls: &[CallSite],
    used_as_value: &HashSet<String>,
) {
    let mut by_callee: HashMap<&str, Vec<&CallSite>> = HashMap::default();
    for c in calls {
        by_callee.entry(c.callee.as_str()).or_default().push(c);
    }
    for (fname, params) in shapes {
        if used_as_value.contains(fname) {
            continue;
        }
        let Some(&body) = bodies.get(fname.as_str()) else {
            continue;
        };
        if contains_yield(body) {
            continue;
        }
        let Some(sites) = by_callee.get(fname.as_str()) else {
            continue;
        };
        let arrs: Vec<(usize, String)> = params
            .iter()
            .enumerate()
            .filter_map(|(i, (n, is_a))| is_a.then_some((i, n.clone())))
            .collect();
        let idxs: Vec<(usize, String)> = params
            .iter()
            .enumerate()
            .filter(|(_, (_, is_a))| !*is_a)
            .map(|(i, (n, _))| (i, n.clone()))
            .collect();

        for (ai, aname) in &arrs {
            let mut pin = false;
            for (ii, iname) in &idxs {
                let proven = sites.iter().all(|s| {
                    let Some(aarg) = s.args.get(*ai).and_then(|x| x.as_ref()) else {
                        return false;
                    };
                    let Some(iarg) = s.args.get(*ii).and_then(|x| x.as_ref()) else {
                        return false;
                    };
                    s.arr_ok.contains(aarg)
                        && s.nonneg.contains(iarg)
                        && s.lt_len.contains(&(iarg.clone(), aarg.clone()))
                });
                if !proven {
                    continue;
                }
                mark_callee_indices(checker, body, aname, iname);
                pin = true;
            }
            if pin {
                checker.pin_params.insert((fname.clone(), aname.clone()));
            }
        }
    }
}

/// Pin array params that the callee itself proves (`i < a.len()` in-body).
fn pin_callee_proven_params(
    checker: &mut Checker,
    bodies: &HashMap<&str, &Output<'_>>,
    shapes: &[FnParamShape],
) {
    for (fname, params) in shapes {
        let Some(&body) = bodies.get(fname.as_str()) else {
            continue;
        };
        if contains_yield(body) {
            continue;
        }
        for (aname, is_a) in params {
            if !*is_a {
                continue;
            }
            if body_has_in_bounds_index_of(checker, body, aname) {
                checker.pin_params.insert((fname.clone(), aname.clone()));
            }
        }
    }
}

fn body_has_in_bounds_index_of(checker: &Checker, body: &Output<'_>, arr: &str) -> bool {
    match body.1.as_ref() {
        Expression::Index(base, Some(_)) => {
            ident_name(base).as_deref() == Some(arr)
                && nid(checker, body).is_some_and(|id| checker.in_bounds_index.contains(&id))
                || {
                    let mut hit = false;
                    walk_children(body, &mut |c| {
                        if body_has_in_bounds_index_of(checker, c, arr) {
                            hit = true;
                        }
                    });
                    hit
                }
        }
        Expression::Yield(_) | Expression::YieldFrom(_) => false,
        _ => {
            let mut hit = false;
            walk_children(body, &mut |c| {
                if body_has_in_bounds_index_of(checker, c, arr) {
                    hit = true;
                }
            });
            hit
        }
    }
}

/// Each function's body by name, the first in program order where names
/// repeat.
fn fn_bodies<'a>(ast: &'a Output<'a>, out: &mut HashMap<&'a str, &'a Output<'a>>) {
    match ast.1.as_ref() {
        Expression::Program(items) | Expression::Block(items) | Expression::Fragment(items) => {
            items.iter().for_each(|i| fn_bodies(i, out))
        }
        Expression::Module(_, body) => fn_bodies(body, out),
        Expression::Function {
            name: n,
            body: Some(body),
            ..
        } => {
            out.entry(n).or_insert(body);
            fn_bodies(body, out);
        }
        Expression::Implementation { methods, .. } => methods.iter().for_each(|m| fn_bodies(m, out)),
        Expression::Method(_, inner) | Expression::Member(inner) => fn_bodies(inner, out),
        _ => {}
    }
}

fn contains_yield(ast: &Output<'_>) -> bool {
    match ast.1.as_ref() {
        Expression::Yield(_) | Expression::YieldFrom(_) => true,
        _ => {
            let mut hit = false;
            walk_children(ast, &mut |c| {
                if contains_yield(c) {
                    hit = true;
                }
            });
            hit
        }
    }
}

fn mark_callee_indices(checker: &mut Checker, body: &Output<'_>, arr: &str, idx: &str) {
    match body.1.as_ref() {
        Expression::Index(base, Some(i)) => {
            if ident_name(base).as_deref() == Some(arr)
                && ident_name(i).as_deref() == Some(idx)
                && let Some(id) = nid(checker, body)
            {
                checker.in_bounds_index.insert(id);
            }
            walk_children(body, &mut |c| mark_callee_indices(checker, c, arr, idx));
        }
        Expression::Yield(_) | Expression::YieldFrom(_) => {}
        _ => walk_children(body, &mut |c| mark_callee_indices(checker, c, arr, idx)),
    }
}

fn walk_children(ast: &Output<'_>, f: &mut dyn FnMut(&Output<'_>)) {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| visit_children(ast, f));
}

fn visit_children(ast: &Output<'_>, f: &mut dyn FnMut(&Output<'_>)) {
    match ast.1.as_ref() {
        Expression::Program(items)
        | Expression::Block(items)
        | Expression::Fragment(items)
        | Expression::Array(items)
        | Expression::Tuple(items)
        | Expression::If(items) => {
            for item in items {
                f(item);
            }
        }
        Expression::Module(_, inner)
        | Expression::Statement(inner)
        | Expression::Expr(inner)
        | Expression::ExprStatement(inner)
        | Expression::Group(inner)
        | Expression::Return(inner)
        | Expression::ImplicitReturn(inner)
        | Expression::Raise(inner)
        | Expression::Try(inner)
        | Expression::Negate(inner)
        | Expression::Not(inner)
        | Expression::LogicalNot(inner)
        | Expression::Positive(inner)
        | Expression::Cast(inner, _)
        | Expression::TypeOf(inner)
        | Expression::Readonly(inner)
        | Expression::Yield(inner)
        | Expression::YieldFrom(inner)
        | Expression::Panic(inner)
        | Expression::Access(inner, _)
        | Expression::OptionalAccess(inner, _)
        | Expression::Member(inner)
        | Expression::Method(_, inner)
        | Expression::NamedArg(_, inner)
        | Expression::Defer { body: inner, .. }
        | Expression::Spread(inner) => f(inner),
        Expression::Add(a, b)
        | Expression::Sub(a, b)
        | Expression::Mul(a, b)
        | Expression::Div(a, b)
        | Expression::Mod(a, b)
        | Expression::Pow(a, b)
        | Expression::Shl(a, b)
        | Expression::Shr(a, b)
        | Expression::Xor(a, b)
        | Expression::And(a, b)
        | Expression::BitAnd(a, b)
        | Expression::Or(a, b)
        | Expression::BitOr(a, b)
        | Expression::Eq(a, b)
        | Expression::Neq(a, b)
        | Expression::Le(a, b)
        | Expression::Gt(a, b)
        | Expression::Leq(a, b)
        | Expression::Geq(a, b)
        | Expression::Coalesce(a, b)
        | Expression::Assignment(a, b)
        | Expression::CompoundAssign(a, _, b)
        | Expression::Range {
            start: a, end: b, ..
        } => {
            f(a);
            f(b);
        }
        Expression::Call { name, args } => {
            f(name);
            if let Some(args) = args {
                for a in args {
                    f(a);
                }
            }
        }
        Expression::Match { scrutinee, arms } => {
            f(scrutinee);
            for arm in arms {
                f(&arm.body);
            }
        }
        Expression::Branch(cond, body) => {
            if let Some(c) = cond {
                f(c);
            }
            f(body);
        }
        Expression::Loop {
            contracts: _,
            identifier,
            pattern: _,
            iterable,
            body,
        } => {
            if let Some(id) = identifier {
                f(id);
            }
            f(iterable);
            f(body);
        }
        Expression::Index(base, idx) => {
            f(base);
            if let Some(idx) = idx {
                f(idx);
            }
        }
        Expression::Function {
            args,
            body: Some(body),
            ..
        } => {
            f(args);
            f(body);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use parser::Pratt;

    use crate::typechecking::infer::Checker;

    fn sidecar(src: &str) -> crate::typechecking::TypedSidecar {
        let owned = Box::leak(src.to_string().into_boxed_str());
        let ast = Pratt::default().parse(owned).expect("parse");
        let mut c = Checker::new();
        let _ = c.check_program(&ast);
        c.typed_sidecar()
    }

    #[test]
    fn counted_loop_marks_index() {
        let src = r#"
fn main() -> int {
    let b: Vec<int> = Vec::new();
    let n = 4;
    let i = 0;
    while i < n {
        b.push(i);
        i = i + 1;
    }
    let acc = 0;
    let j = 0;
    while j < b.len() {
        acc = acc + b[j];
        j = j + 1;
    }
    return acc;
}
"#;
        let s = sidecar(src);
        assert!(
            !s.in_bounds_index_ids().is_empty(),
            "b[j] under j < b.len() should be in-bounds"
        );
    }

    /// How many of `src`'s reads of `i` are known to be non-negative.
    fn nonneg_reads(body: &str) -> usize {
        let count = |body: &str| sidecar(&format!("fn f(Vec<int> xs, Option<int> o, int n) -> int {{ let t = 0; {body} return t; }}")).nonneg_expr_ids().len();
        count(body) - count(&body.replace("+ i", "+ n"))
    }

    #[test]
    fn a_range_from_zero_gives_no_negative() {
        assert_eq!(nonneg_reads("for i in 0..n { t = t + i; }"), 1);
        assert_eq!(nonneg_reads("for i in 3..=n { t = t + i; }"), 1);
        assert_eq!(nonneg_reads("for i in n..9 { t = t + i; }"), 0);
        assert_eq!(nonneg_reads("for i in 0..n { i = i - 5; t = t + i; }"), 0);
    }

    // The inner `i` is another variable than the one known to be 3.
    #[test]
    fn a_fact_does_not_pass_to_a_variable_of_the_same_name() {
        for body in [
            "let i = 3; for i in xs { t = t + i; }",
            "let i = 3; match o { Some(i) => { t = t + i; }, None => {} }",
            "let i = 3; if let Some(i) = o { t = t + i; }",
            "let i = 3; let (i, k) = (n, n); t = t + i;",
        ] {
            assert_eq!(nonneg_reads(body), 0, "{body}");
        }
    }

    #[test]
    fn yield_loop_refuses_index_fact() {
        let src = r#"
gen fn scan(Vec<int> b) {
    let j = 0;
    while j < b.len() {
        yield b[j];
        j = j + 1;
    }
}
fn main() {
    let b: Vec<int> = Vec::new();
    b.push(1);
    let h = scan(b);
    resume h;
}
"#;
        let s = sidecar(src);
        assert!(
            s.in_bounds_index_ids().is_empty(),
            "yield must refuse in-bounds facts"
        );
    }

    #[test]
    fn helper_caller_records_pin_param() {
        let src = r#"
fn at(Vec<int> a, int i) -> int {
    let t = 0;
    let k = 0;
    while k < 4 {
        t = t + 1;
        k = k + 1;
    }
    return a[i] + t - 4;
}
fn main() -> int {
    let b: Vec<int> = Vec::new();
    let n = 8;
    let i = 0;
    while i < n {
        b.push(i);
        i = i + 1;
    }
    let acc = 0;
    let j = 0;
    while j < b.len() {
        acc = acc + at(b, j);
        j = j + 1;
    }
    return acc;
}
"#;
        let s = sidecar(src);
        assert!(
            !s.in_bounds_index_ids().is_empty(),
            "caller-proven a[i] should be in-bounds"
        );
        assert!(
            s.is_pin_param("at", "a"),
            "helper param a should be pin_params"
        );
    }

    #[test]
    fn counted_loop_marks_nonneg_dividend() {
        let src = r#"
fn pack(int n) -> int {
    let i = 0;
    let s = 0;
    let xs = [0, 0, 0];
    while i < n {
        s = s + xs[i % 3];
        i = i + 1;
    }
    return s;
}
fn main() {
    pack(4);
}
"#;
        let s = sidecar(src);
        assert!(
            !s.nonneg_expr_ids().is_empty(),
            "counted-loop i should be proven nonneg"
        );
    }

    /// For each `index` node in `f`, in order: whether the checker's facts
    /// flag it (HIR build, no HIR proof pass).
    fn proven(src: &str) -> Vec<bool> {
        let owned = Box::leak(src.to_string().into_boxed_str());
        let ast = parser::Pratt::default().parse(owned).expect("parse");
        let mut checker = Checker::new();
        let _ = checker.check_program(&ast);
        let sidecar = checker.typed_sidecar();
        let module = crate::hir::build_module(&checker, &sidecar, "", &ast);
        let body = module.bodies.into_iter().find(|b| b.name == "f").expect("body");
        body.exprs
            .iter()
            .filter(|e| matches!(e.kind, crate::hir::HirKind::Index { .. }))
            .map(|e| e.flags.contains(crate::hir::HirFlags::IN_BOUNDS))
            .collect()
    }

    #[test]
    fn a_counted_loop_from_a_let_is_proven() {
        for step in ["i = i + 1;", "i++;", "i += 2;"] {
            let src = format!("fn f(Vec<int> a) -> int {{ let s = 0; let i = 0; while i < a.len() {{ s = s + a[i]; {step} }} return s; }}");
            assert_eq!(proven(&src), vec![true], "{step}");
        }
    }

    #[test]
    fn a_start_from_a_parameter_stays_checked() {
        let src = "fn f(Vec<int> a, int k) -> int { let s = 0; let i = k; while i < a.len() { s = s + a[i]; i = i + 1; } return s; }";
        assert_eq!(proven(src), vec![false]);
    }

    #[test]
    fn a_step_up_from_a_negative_value_stays_checked() {
        for step in ["i += 1;", "i++;", "i = i + 1;"] {
            let src = format!("fn f(Vec<int> a) -> int {{ let i = 0 - 3; {step} if i < a.len() {{ return a[i]; }} return 0; }}");
            assert_eq!(proven(&src), vec![false], "{step}");
        }
    }

    #[test]
    fn a_step_down_stays_checked() {
        let src = "fn f(Vec<int> a) -> int { let i = 0; i--; if i < a.len() { return a[i]; } return 0; }";
        assert_eq!(proven(src), vec![false]);
    }

    #[test]
    fn a_fact_the_loop_breaks_holds_only_on_the_first_trip() {
        // `j` goes below zero on a later trip.
        let src = "fn f(Vec<int> a) -> int { let t = 0; let j = 1; let k = 0; while k < 4 { if j < a.len() { t = t + a[j]; } j = j - 1; k = k + 1; } return t; }";
        assert_eq!(proven(src), vec![false]);
        // `i < a.len()` from before the loop; the loop grows `i`.
        let src = "fn f(Vec<int> a, int n) -> int { let t = 0; let i = 0; if i < a.len() { let k = 0; while k < n { t = t + a[i]; i = i + 1; k = k + 1; } } return t; }";
        assert_eq!(proven(src), vec![false]);
    }

    #[test]
    fn a_fact_the_loop_keeps_holds_on_every_trip() {
        let src = "fn f(Vec<int> a, int n) -> int { let t = 0; let i = 0; if i < a.len() { let k = 0; while k < n { t = t + a[i]; k = k + 1; } } return t; }";
        assert_eq!(proven(src), vec![true]);
    }

    #[test]
    fn after_a_loop_only_what_held_on_every_trip_holds() {
        let src = "fn f(Vec<int> a, int n) -> int { let j = 0; let k = 0; while k < n { j = j - 1; k = k + 1; } if j < a.len() { return a[j]; } return 0; }";
        assert_eq!(proven(src), vec![false]);
        let src = "fn f(Vec<int> a, int n) -> int { let j = 0; for k in 0..n { j = j - 1; } if j < a.len() { return a[j]; } return 0; }";
        assert_eq!(proven(src), vec![false]);
        let src = "fn f(Vec<int> a, int n) -> int { let j = 0; let k = 0; while k < n { k = k + 1; } if j < a.len() { return a[j]; } return 0; }";
        assert_eq!(proven(src), vec![true]);
    }

    #[test]
    fn a_continue_or_break_carries_its_own_facts() {
        // The next trip starts from the `continue`, where `j` is negative.
        let src = "fn f(Vec<int> a, int n) -> int { let t = 0; let j = 0; let k = 0; while k < n { if j < a.len() { t = t + a[j]; } k = k + 1; if k > 2 { j = 0 - 1; continue; } j = 0; } return t; }";
        assert_eq!(proven(src), vec![false]);
        // The loop ends at the `break`, where `j` is negative.
        let src = "fn f(Vec<int> a, int n) -> int { let j = 0; let k = 0; while k < n { if k > 2 { j = 0 - 1; break; } j = 0; k = k + 1; } if j < a.len() { return a[j]; } return 0; }";
        assert_eq!(proven(src), vec![false]);
    }

    #[test]
    fn a_rebound_array_drops_its_facts() {
        let src = "fn f(Vec<int> a, Vec<int> b) -> int { let i = 0; if i < a.len() { a = b; return a[i]; } return 0; }";
        assert_eq!(proven(src), vec![false]);
    }
}
