//! Compile-time scalar constant evaluation for codegen optimizations.

use rustc_hash::FxHashMap as HashMap;

use common::int_arith;

use parser::{
    ast::{Expression, Output},
    SimpleSpan,
};

/// A scalar value known at compile time.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

/// Evaluate a pure expression using `env` for const identifiers.
pub fn eval_expr<'a>(
    ast: &(SimpleSpan, Box<Expression<'a>>),
    env: &HashMap<String, ConstValue>,
) -> Option<ConstValue> {
    // Walks recurse through here once per level of the tree.
    common::deep_stack(|| eval_expr_level(ast, env))
}

fn eval_expr_level<'a>(
    ast: &(SimpleSpan, Box<Expression<'a>>),
    env: &HashMap<String, ConstValue>,
) -> Option<ConstValue> {
    match ast.1.as_ref() {
        Expression::Integer(n) => Some(ConstValue::Int(*n)),
        Expression::Float(n) => Some(ConstValue::Float(*n)),
        Expression::Bool(b) => Some(ConstValue::Bool(*b)),
        Expression::String(s) => Some(ConstValue::Str(crate::codegen::unescape_coil_string(s))),
        Expression::Identifier(name) => env.get(*name).cloned(),
        Expression::Group(inner) | Expression::Expr(inner) | Expression::Statement(inner) => {
            eval_expr(inner, env)
        }
        // A group's inner expression is a one-part fragment (#3419).
        Expression::Fragment(parts) if parts.len() == 1 => eval_expr(&parts[0], env),
        Expression::Positive(inner) => eval_expr(inner, env),
        Expression::Negate(inner) => {
            let v = eval_expr(inner, env)?;
            match v {
                ConstValue::Int(n) => int_arith::neg(n).ok().map(ConstValue::Int),
                ConstValue::Float(n) => Some(ConstValue::Float(-n)),
                _ => None,
            }
        }
        Expression::Not(inner) | Expression::LogicalNot(inner) => {
            let v = eval_expr(inner, env)?;
            match v {
                ConstValue::Int(n) => Some(ConstValue::Bool(n == 0)),
                ConstValue::Bool(b) => Some(ConstValue::Bool(!b)),
                _ => None,
            }
        }
        // Each operand is evaluated once: trying string concat and then the
        // numeric op re-evaluated both sides, doubling the work per level of
        // a left-nested `a + b + c + …` chain.
        Expression::Add(lhs, rhs) => {
            let a = eval_expr(lhs, env)?;
            let b = eval_expr(rhs, env)?;
            match (a, b) {
                (ConstValue::Str(x), ConstValue::Str(y)) => Some(ConstValue::Str(format!("{x}{y}"))),
                (ConstValue::Int(x), ConstValue::Int(y)) => int_arith::add(x, y).ok().map(ConstValue::Int),
                (ConstValue::Float(x), ConstValue::Float(y)) => Some(ConstValue::Float(x + y)),
                _ => None,
            }
        }
        Expression::Sub(lhs, rhs) => eval_binop(lhs, rhs, env, int_arith::sub, |a, b| a - b),
        Expression::Mul(lhs, rhs) => eval_binop(lhs, rhs, env, int_arith::mul, |a, b| a * b),
        Expression::Div(lhs, rhs) => {
            let a = eval_expr(lhs, env)?;
            let b = eval_expr(rhs, env)?;
            match (a, b) {
                (ConstValue::Int(x), ConstValue::Int(y)) => int_arith::div(x, y).ok().map(ConstValue::Int),
                (ConstValue::Float(x), ConstValue::Float(y)) if y != 0.0 && y.is_finite() => {
                    Some(ConstValue::Float(x / y))
                }
                _ => None,
            }
        }
        Expression::Mod(lhs, rhs) => {
            let a = eval_expr(lhs, env)?;
            let b = eval_expr(rhs, env)?;
            match (a, b) {
                (ConstValue::Int(x), ConstValue::Int(y)) => int_arith::rem(x, y).ok().map(ConstValue::Int),
                _ => None,
            }
        }
        Expression::Le(lhs, rhs) => eval_cmp(lhs, rhs, env, |a, b| a < b),
        Expression::Gt(lhs, rhs) => eval_cmp(lhs, rhs, env, |a, b| a > b),
        Expression::Leq(lhs, rhs) => eval_cmp(lhs, rhs, env, |a, b| a <= b),
        Expression::Geq(lhs, rhs) => eval_cmp(lhs, rhs, env, |a, b| a >= b),
        Expression::Eq(lhs, rhs) => eval_eq(lhs, rhs, env),
        Expression::Neq(lhs, rhs) => {
            eval_eq(lhs, rhs, env).map(|b| ConstValue::Bool(!matches!(b, ConstValue::Bool(true))))
        }
        Expression::BitAnd(lhs, rhs) => eval_int_bit(lhs, rhs, env, |a, b| a & b),
        Expression::BitOr(lhs, rhs) => eval_int_bit(lhs, rhs, env, |a, b| a | b),
        Expression::Xor(lhs, rhs) => eval_int_bit(lhs, rhs, env, |a, b| a ^ b),
        Expression::Shl(lhs, rhs) => eval_int_shift(lhs, rhs, env, true),
        Expression::Shr(lhs, rhs) => eval_int_shift(lhs, rhs, env, false),
        Expression::Call { name, args } => eval_len_call(name, args.as_deref(), env),
        Expression::TypeOf(_) => None,
        _ => None,
    }
}

/// Fold `x.len()` when the operand's length is known from a literal shape or
/// a const string binding.
fn eval_len_call<'a>(
    name: &Output<'a>,
    args: Option<&[Output<'a>]>,
    env: &HashMap<String, ConstValue>,
) -> Option<ConstValue> {
    match (name.1.as_ref(), args.unwrap_or(&[])) {
        (Expression::Access(recv, "len"), []) => eval_len_operand(recv, env),
        _ => None,
    }
}

fn eval_len_operand<'a>(ast: &Output<'a>, env: &HashMap<String, ConstValue>) -> Option<ConstValue> {
    match ast.1.as_ref() {
        // Every escape decoded, as the runtime string holds it (#1174).
        Expression::String(s) => Some(ConstValue::Int(crate::codegen::unescape_coil_string(s).len() as i64)),
        Expression::Array(items) | Expression::Tuple(items) => {
            Some(ConstValue::Int(items.len() as i64))
        }
        Expression::Dict(fields) => Some(ConstValue::Int(fields.len() as i64)),
        Expression::Group(inner) | Expression::Expr(inner) | Expression::Statement(inner) => {
            eval_len_operand(inner, env)
        }
        Expression::Identifier(name) => match env.get(*name)? {
            ConstValue::Str(s) => Some(ConstValue::Int(s.len() as i64)),
            _ => None,
        },
        _ => None,
    }
}

fn eval_binop<'a>(
    lhs: &Output<'a>,
    rhs: &Output<'a>,
    env: &HashMap<String, ConstValue>,
    int_op: fn(i64, i64) -> int_arith::IntResult,
    float_op: fn(f64, f64) -> f64,
) -> Option<ConstValue> {
    let a = eval_expr(lhs, env)?;
    let b = eval_expr(rhs, env)?;
    match (a, b) {
        (ConstValue::Int(x), ConstValue::Int(y)) => int_op(x, y).ok().map(ConstValue::Int),
        (ConstValue::Float(x), ConstValue::Float(y)) => Some(ConstValue::Float(float_op(x, y))),
        _ => None,
    }
}

fn eval_int_bit<'a>(
    lhs: &Output<'a>,
    rhs: &Output<'a>,
    env: &HashMap<String, ConstValue>,
    op: fn(i64, i64) -> i64,
) -> Option<ConstValue> {
    let ConstValue::Int(a) = eval_expr(lhs, env)? else {
        return None;
    };
    let ConstValue::Int(b) = eval_expr(rhs, env)? else {
        return None;
    };
    Some(ConstValue::Int(op(a, b)))
}

/// Fold `<<` / `>>` with the runtime's 64-bit semantics (`int_arith::shl` /
/// `shr`); a count outside `0..=63` traps there, so it is left unfolded.
fn eval_int_shift<'a>(
    lhs: &Output<'a>,
    rhs: &Output<'a>,
    env: &HashMap<String, ConstValue>,
    left: bool,
) -> Option<ConstValue> {
    let ConstValue::Int(a) = eval_expr(lhs, env)? else {
        return None;
    };
    let ConstValue::Int(b) = eval_expr(rhs, env)? else {
        return None;
    };
    let r = if left {
        int_arith::shl(a, b)
    } else {
        int_arith::shr(a, b)
    };
    r.ok().map(ConstValue::Int)
}

fn eval_cmp<'a>(
    lhs: &Output<'a>,
    rhs: &Output<'a>,
    env: &HashMap<String, ConstValue>,
    cmp: fn(i64, i64) -> bool,
) -> Option<ConstValue> {
    let a = eval_expr(lhs, env)?;
    let b = eval_expr(rhs, env)?;
    match (a, b) {
        (ConstValue::Int(x), ConstValue::Int(y)) => Some(ConstValue::Bool(cmp(x, y))),
        _ => None,
    }
}

fn eval_eq<'a>(
    lhs: &Output<'a>,
    rhs: &Output<'a>,
    env: &HashMap<String, ConstValue>,
) -> Option<ConstValue> {
    let a = eval_expr(lhs, env)?;
    let b = eval_expr(rhs, env)?;
    Some(ConstValue::Bool(a == b))
}

/// Integer strength-reduction hint: `x * k` when k is a positive power of
/// two → shift left by `trailing_zeros(k)`.
pub fn strength_mul_int(k: i64) -> Option<u32> {
    if k > 0 && (k & (k - 1)) == 0 {
        Some(k.trailing_zeros())
    } else {
        None
    }
}

/// Integer strength-reduction hint: `x / k` when k is a positive power of
/// two → shift right by `trailing_zeros(k)`.
pub fn strength_div_int(k: i64) -> Option<u32> {
    strength_mul_int(k).filter(|&shift| shift > 0)
}

/// The elements of `readonly [e0, …]` (through groups): an array no code
/// can write, born `readonly` (#1561).
pub fn readonly_array_items<'e, 'a>(ast: &'e Output<'a>) -> Option<&'e [Output<'a>]> {
    let mut node = ast;
    let mut sealed = false;
    loop {
        match node.1.as_ref() {
            Expression::Group(inner) | Expression::Expr(inner) => node = inner,
            Expression::Readonly(inner) => {
                sealed = true;
                node = inner;
            }
            Expression::Array(items) if sealed => return Some(items),
            _ => return None,
        }
    }
}

/// Make each module-level `const X = e;` whose `e` does not fold (a call,
/// an array, another module's value) a slot set once at startup: the
/// `static const` it replaces (#1558). One that folds stays a const the
/// compiler inlines. Folding sees this module's earlier consts, as codegen
/// does, so the split matches what used to fold. `comptime` expressions
/// become consts first. Idempotent.
pub fn lift_startup_consts(ast: &mut Output<'_>) {
    crate::comptime_expr::hoist(ast);
    let Expression::Program(children) = ast.1.as_mut() else {
        return;
    };
    let mut env = HashMap::default();
    for child in children.iter_mut() {
        lift_startup_const(child, &mut env);
    }
}

/// [`lift_startup_consts`] for one top-level item.
fn lift_startup_const<'a>(node: &mut Output<'a>, env: &mut HashMap<String, ConstValue>) {
    let lifted = match node.1.as_mut() {
        Expression::Statement(inner) | Expression::Expr(inner) => return lift_startup_const(inner, env),
        Expression::Fragment(parts) => {
            let [binder, rhs] = parts.as_mut_slice() else {
                return;
            };
            let Expression::Constant(name, ty, docs, attrs) = binder.1.as_mut() else {
                return;
            };
            let Expression::Identifier(name) = name.1.as_ref() else {
                return;
            };
            let name = *name;
            if let Some(value) = eval_expr(rhs, env) {
                env.insert(name.to_string(), value);
                return;
            }
            let init = std::mem::replace(rhs, (rhs.0, Box::new(Expression::Integer(0))));
            Expression::StaticDecl {
                docs: std::mem::take(docs),
                attrs: std::mem::take(attrs),
                is_const: true,
                name,
                ty: ty.take(),
                init,
                lifted: true,
            }
        }
        _ => return,
    };
    *node.1 = lifted;
}

/// Fold a build-time table row with the compiler's ordinary module-level
/// constant evaluator. Accept only distinct scalar constants, with no
/// startup slots, duplicate bindings or executable items.
pub fn bootstrap_int_constant(source: &str, inputs: &[(&str, i64)], output: &str) -> Option<i64> {
    let mut ast = parser::Pratt::default().parse(source).ok()?;
    let Expression::Program(items) = ast.1.as_mut() else { return None };
    let mut env: HashMap<_, _> = inputs.iter().map(|&(k, v)| (k.to_owned(), ConstValue::Int(v))).collect();
    if env.len() != inputs.len() || env.contains_key(output) {
        return None;
    }
    for item in items {
        let before = env.len();
        lift_startup_const(item, &mut env);
        if env.len() != before + 1 {
            return None;
        }
    }
    match env.get(output)? {
        ConstValue::Int(n) => Some(*n),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_int_constant_requires_distinct_foldable_bindings() {
        let fold = |src| bootstrap_int_constant(src, &[("INPUT", 3)], "PLAN");
        assert_eq!(fold("const X = INPUT & 1; const PLAN = X + 2;"), Some(3));
        assert_eq!(fold("const PLAN = UNKNOWN;"), None);
        assert_eq!(fold("const INPUT = 0; const PLAN = INPUT;"), None);
        assert_eq!(fold("const PLAN = 1; const PLAN = 2;"), None);
        assert_eq!(fold("const PLAN = 1; fn main() {}"), None);
    }

    /// A parenthesized subexpression folds as its inner expression (#3419).
    #[test]
    fn bootstrap_int_constant_folds_groups() {
        let fold = |src| bootstrap_int_constant(src, &[("A", 1), ("B", 0)], "OUT");
        assert_eq!(fold("const OUT = A * 2 + B;"), Some(2));
        assert_eq!(fold("const OUT = (A ^ 1) * 2;"), Some(0));
        assert_eq!(fold("const C = A & B;\nconst OUT = A * (C * 2);"), Some(0));
        assert_eq!(fold("const OUT = (A + 1) * (B + 3);"), Some(6));
    }
    use parser::ast::Expression;

    /// Each top-level `const` that folds stays one; the rest become
    /// startup slots, and a const built from a slot is a slot too.
    #[test]
    fn lift_startup_consts_splits_on_folding() {
        let src = "const A = 2;\nconst B = A + 1;\nconst C = f();\nconst D = C + 1;\nconst T = [1, 2];\nfn f() -> int { const L = f(); return 1; }\n";
        let mut ast = parser::Pratt::default().parse(src).expect("parse");
        lift_startup_consts(&mut ast);
        let shown = ast.1.to_string();
        for lifted in ["const C", "const D", "const T"] {
            let at = shown.find(lifted).unwrap_or_else(|| panic!("{lifted} missing: {shown}"));
            assert!(!shown[..at].ends_with("static "), "{shown}");
        }
        let Expression::Program(items) = ast.1.as_ref() else { panic!("program") };
        let slots: Vec<&str> = items
            .iter()
            .filter_map(|i| {
                let mut node = i;
                while let Expression::Statement(inner) | Expression::Expr(inner) = node.1.as_ref() {
                    node = inner;
                }
                match node.1.as_ref() {
                    Expression::StaticDecl { name, lifted: true, is_const: true, .. } => Some(*name),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(slots, ["C", "D", "T"]);
    }

    fn int_expr(n: i64) -> Output<'static> {
        (SimpleSpan::from(0..1), Box::new(Expression::Integer(n)))
    }

    fn id_expr(name: &'static str) -> Output<'static> {
        (
            SimpleSpan::from(0..1),
            Box::new(Expression::Identifier(name)),
        )
    }

    /// A long left-nested `"s" + x + "s" + x …` chain with an unknown operand
    /// must not re-evaluate operands (it was exponential in the chain length).
    #[test]
    fn long_add_chain_with_unknown_operand_is_linear() {
        let mut e: Output<'static> = (SimpleSpan::from(0..1), Box::new(Expression::String("s")));
        for i in 0..200 {
            let rhs = if i % 2 == 0 { id_expr("x") } else { (SimpleSpan::from(0..1), Box::new(Expression::String("s"))) };
            e = (SimpleSpan::from(0..1), Box::new(Expression::Add(e, rhs)));
        }
        let start = std::time::Instant::now();
        assert_eq!(eval_expr(&e, &HashMap::default()), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    fn float_expr(n: f64) -> Output<'static> {
        (SimpleSpan::from(0..1), Box::new(Expression::Float(n)))
    }

    #[test]
    fn fold_float_unary_neg() {
        let env = HashMap::default();
        let neg = (
            SimpleSpan::from(0..4),
            Box::new(Expression::Negate(float_expr(0.55))),
        );
        assert_eq!(eval_expr(&neg, &env), Some(ConstValue::Float(-0.55)));
    }

    #[test]
    fn fold_add_and_cmp() {
        let env = HashMap::default();
        let add = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Add(int_expr(5), int_expr(5))),
        );
        assert_eq!(eval_expr(&add, &env), Some(ConstValue::Int(10)));
        let cmp = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Le(int_expr(4), int_expr(5))),
        );
        assert_eq!(eval_expr(&cmp, &env), Some(ConstValue::Bool(true)));
    }

    /// `Expression::Le` is `<` (not `<=`). Equality must stay false.
    #[test]
    fn le_is_strict_less_than_not_leq() {
        let env = HashMap::default();
        let eq_boundary = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Le(int_expr(5), int_expr(5))),
        );
        assert_eq!(
            eval_expr(&eq_boundary, &env),
            Some(ConstValue::Bool(false)),
            "`5 < 5` must fold to false (Le is strict <)"
        );
        let leq = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Leq(int_expr(5), int_expr(5))),
        );
        assert_eq!(
            eval_expr(&leq, &env),
            Some(ConstValue::Bool(true)),
            "`5 <= 5` must fold to true"
        );
    }

    #[test]
    fn fold_strict_lt_boundary() {
        let env = HashMap::default();
        let cmp = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Le(int_expr(5), int_expr(5))),
        );
        assert_eq!(eval_expr(&cmp, &env), Some(ConstValue::Bool(false)));
    }

    #[test]
    fn const_ident_in_env() {
        let mut env = HashMap::default();
        env.insert("x".into(), ConstValue::Int(5));
        let id: Output = (
            SimpleSpan::from(0..1),
            Box::new(Expression::Identifier("x")),
        );
        let add = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Add(id, int_expr(5))),
        );
        assert_eq!(eval_expr(&add, &env), Some(ConstValue::Int(10)));
    }

    #[test]
    fn div_and_mod_by_zero_do_not_fold() {
        let env = HashMap::default();
        let div0 = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Div(int_expr(10), int_expr(0))),
        );
        let mod0 = (
            SimpleSpan::from(0..3),
            Box::new(Expression::Mod(int_expr(10), int_expr(0))),
        );
        assert_eq!(eval_expr(&div0, &env), None);
        assert_eq!(eval_expr(&mod0, &env), None);
    }

    #[test]
    fn strength_mul_int_only_powers_of_two() {
        assert_eq!(strength_mul_int(8), Some(3));
        assert_eq!(strength_mul_int(1), Some(0));
        assert_eq!(strength_mul_int(6), None);
        assert_eq!(strength_mul_int(0), None);
        assert_eq!(strength_mul_int(-4), None);
    }

    #[test]
    fn strength_div_int_only_positive_powers_of_two() {
        assert_eq!(strength_div_int(2), Some(1));
        assert_eq!(strength_div_int(4), Some(2));
        assert_eq!(strength_div_int(3), None);
        assert_eq!(strength_div_int(0), None);
        assert_eq!(strength_div_int(-2), None);
        assert_eq!(strength_div_int(1), None);
    }

    #[test]
    fn eval_bitand_const() {
        let env = HashMap::default();
        let and = (
            SimpleSpan::from(0..3),
            Box::new(Expression::BitAnd(int_expr(0xFF), int_expr(3))),
        );
        assert_eq!(eval_expr(&and, &env), Some(ConstValue::Int(3)));
    }

    #[test]
    fn string_add_folds_concatenation() {
        let env = HashMap::default();
        let lhs = (SimpleSpan::from(0..1), Box::new(Expression::String("he")));
        let rhs = (SimpleSpan::from(0..1), Box::new(Expression::String("llo")));
        let add = (SimpleSpan::from(0..1), Box::new(Expression::Add(lhs, rhs)));
        assert_eq!(eval_expr(&add, &env), Some(ConstValue::Str("hello".into())));
    }

    #[test]
    fn string_literal_decodes_every_escape() {
        let env = HashMap::default();
        let lit = |raw: &'static str| (SimpleSpan::from(0..1), Box::new(Expression::String(raw)));
        assert_eq!(eval_expr(&lit(r#"a\"b\\c"#), &env), Some(ConstValue::Str("a\"b\\c".into())));
        assert_eq!(eval_expr(&lit(r"\\n"), &env), Some(ConstValue::Str("\\n".into())));
        assert_eq!(eval_expr(&lit(r"\x41\u{e9}\e"), &env), Some(ConstValue::Str("A\u{e9}\x1b".into())));
    }

    #[test]
    fn len_folds_string_array_tuple_literals() {
        let env = HashMap::default();
        let call = |arg: Output<'static>| -> Output<'static> {
            (
                SimpleSpan::from(0..8),
                Box::new(Expression::Call {
                    name: (SimpleSpan::from(0..6), Box::new(Expression::Access(arg, "len"))),
                    args: Some(vec![]),
                }),
            )
        };
        assert_eq!(
            eval_expr(
                &call((SimpleSpan::from(0..3), Box::new(Expression::String("foo")))),
                &env
            ),
            Some(ConstValue::Int(3))
        );
        assert_eq!(
            eval_expr(
                &call((
                    SimpleSpan::from(0..5),
                    Box::new(Expression::Array(vec![int_expr(1), int_expr(2)])),
                )),
                &env
            ),
            Some(ConstValue::Int(2))
        );
        assert_eq!(
            eval_expr(
                &call((
                    SimpleSpan::from(0..5),
                    Box::new(Expression::Tuple(vec![
                        int_expr(1),
                        int_expr(2),
                        int_expr(3)
                    ])),
                )),
                &env
            ),
            Some(ConstValue::Int(3))
        );
    }

    #[test]
    fn len_folds_dict_escapes_grouped_and_env_string() {
        let call = |arg: Output<'static>| -> Output<'static> {
            (
                SimpleSpan::from(0..8),
                Box::new(Expression::Call {
                    name: (SimpleSpan::from(0..6), Box::new(Expression::Access(arg, "len"))),
                    args: Some(vec![]),
                }),
            )
        };
        let env = HashMap::default();
        let dict = (
            SimpleSpan::from(0..9),
            Box::new(Expression::Dict(vec![
                parser::ast::RecordFieldValue {
                    name: "a",
                    value: int_expr(1),
                },
                parser::ast::RecordFieldValue {
                    name: "b",
                    value: int_expr(2),
                },
            ])),
        );
        assert_eq!(eval_expr(&call(dict), &env), Some(ConstValue::Int(2)));

        assert_eq!(
            eval_expr(
                &call((
                    SimpleSpan::from(0..4),
                    Box::new(Expression::String("a\\nb")),
                )),
                &env
            ),
            Some(ConstValue::Int(3)),
            "escape sequences count as one byte each after unescape"
        );

        let grouped = (
            SimpleSpan::from(0..5),
            Box::new(Expression::Group((
                SimpleSpan::from(0..3),
                Box::new(Expression::String("hi")),
            ))),
        );
        assert_eq!(eval_expr(&call(grouped), &env), Some(ConstValue::Int(2)));

        let mut env = HashMap::default();
        env.insert("s".into(), ConstValue::Str("xyz".into()));
        assert_eq!(
            eval_expr(&call(id_expr("s")), &env),
            Some(ConstValue::Int(3))
        );
        env.insert("n".into(), ConstValue::Int(9));
        assert_eq!(
            eval_expr(&call(id_expr("n")), &env),
            None,
            "non-string const bindings must not fold"
        );
    }
}
