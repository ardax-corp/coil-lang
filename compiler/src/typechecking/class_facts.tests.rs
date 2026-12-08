use super::*;

/// The facts of the first class in `src`; its `int` fields are every
/// field but `name`.
fn facts(src: &str) -> Option<ClassFacts> {
    let owned = Box::leak(src.to_string().into_boxed_str());
    let ast = parser::Pratt::default().parse(owned).expect("parse");
    let Expression::Program(items) = ast.1.as_ref() else { panic!("program") };
    for item in items {
        let mut node = item;
        while let Expression::Statement(inner) | Expression::Expr(inner) = node.1.as_ref() {
            node = inner;
        }
        if let Expression::Class { invariants, .. } = node.1.as_ref() {
            return class_facts(invariants, |f| f != "name");
        }
    }
    panic!("no class");
}

fn nonneg(src: &str) -> Vec<String> {
    let mut v: Vec<String> = facts(src).expect("facts").nonneg.into_iter().collect();
    v.sort();
    v
}

#[test]
fn a_lower_bound_of_zero_or_more_is_a_fact() {
    assert_eq!(nonneg("readonly class C invariant self.n >= 0 { n: int }"), ["n"]);
    assert_eq!(nonneg("readonly class C invariant self.n > -1 { n: int }"), ["n"]);
    assert_eq!(nonneg("readonly class C invariant self.n == self.n && 0 <= self.n { n: int }"), ["n"]);
    assert_eq!(nonneg("readonly class C invariant self.n >= 3 && self.m > 0 { n: int, m: int }"), ["m", "n"]);
    assert_eq!(nonneg("readonly class C invariant self.n >= 0 invariant self.m == 4 { n: int, m: int }"), ["m", "n"]);
}

#[test]
fn a_clause_that_does_not_bound_below_is_no_fact() {
    for src in [
        "readonly class C invariant self.n > -2 { n: int }",
        "readonly class C invariant self.n <= 9 { n: int }",
        "readonly class C invariant self.n >= 0 || self.m >= 0 { n: int, m: int }",
        "readonly class C invariant self.n != 0 { n: int }",
    ] {
        let facts = facts(src).unwrap_or_else(|| panic!("no facts: {src}"));
        assert!(facts.nonneg.is_empty(), "{src}");
    }
}

#[test]
fn a_clause_naming_anything_else_leaves_no_facts() {
    assert!(facts("readonly class C invariant self.name >= 0 { name: int }").is_none());
    assert!(facts("readonly class C invariant self.n >= LIMIT { n: int }").is_none());
    assert!(facts("readonly class C invariant self.n >= 0 invariant self.v.len() > 0 { n: int, v: Vec<int> }").is_none());
}

/// Whether the `ensures` of the first function in `src` bounds `result`.
fn result_nonneg(src: &str) -> bool {
    let owned = Box::leak(src.to_string().into_boxed_str());
    let ast = parser::Pratt::default().parse(owned).expect("parse");
    let Expression::Program(items) = ast.1.as_ref() else { panic!("program") };
    for item in items {
        let mut node = item;
        while let Expression::Statement(inner) | Expression::Expr(inner) = node.1.as_ref() {
            node = inner;
        }
        if let Expression::Function { contracts, .. } = node.1.as_ref() {
            return contracts.iter().any(|c| bounds_result_nonneg(&c.expr));
        }
    }
    panic!("no function");
}

#[test]
fn an_ensures_that_bounds_the_result_below_is_a_fact() {
    for src in [
        "fn f(int x) -> int ensures result >= 0 { return 1; }",
        "fn f(int x) -> int ensures result > -1 { return 1; }",
        "fn f(int x) -> int ensures x == x && 0 <= result { return 1; }",
        "fn f(int x) -> int ensures result <= x && result >= 2 { return 2; }",
        "fn f(int x) -> int requires x > 0 ensures result == 3 { return 3; }",
    ] {
        assert!(result_nonneg(src), "{src}");
    }
    for src in [
        "fn f(int x) -> int ensures result > -2 { return 1; }",
        "fn f(int x) -> int ensures result >= x { return 1; }",
        "fn f(int x) -> int ensures result >= 0 || x > 0 { return 1; }",
        "fn f(int x) -> int requires x >= 0 { return x; }",
    ] {
        assert!(!result_nonneg(src), "{src}");
    }
}
