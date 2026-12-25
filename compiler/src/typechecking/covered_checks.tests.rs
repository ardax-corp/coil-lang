use super::*;

/// The E0157 messages of the function `f` in `src`, whose `int`
/// parameters are every parameter but `s`: `always` or `never` for each.
fn covered(src: &str) -> Vec<&'static str> {
    let owned = Box::leak(src.to_string().into_boxed_str());
    let ast = parser::Pratt::default().parse(owned).expect("parse");
    let Expression::Program(items) = ast.1.as_ref() else { panic!("program") };
    let results = result_bounds(items);
    for item in items {
        let node = peel_stmt(item);
        if let Expression::Function { name: "f", contracts, body: Some(body), args, .. } = node.1.as_ref() {
            let mut params = Vec::new();
            args.1.for_each_child(&mut |a| {
                if let Expression::Argument { name, .. } = a.1.as_ref()
                    && *name != "s"
                {
                    params.push(*name);
                }
            });
            return covered_checks(contracts, &params, body, &results)
                .iter()
                .map(|m| if m.message().contains("always") { "always" } else { "never" })
                .collect();
        }
    }
    panic!("no fn f");
}

#[test]
fn a_requires_covers_the_body_checks_it_decides() {
    assert_eq!(covered("fn f(int n) -> int requires n >= 1 { if n < 1 { return 0; } return n; }"), ["never"]);
    assert_eq!(covered("fn f(int n) -> int requires n >= 1 { if n > 0 { return n; } return 0; }"), ["always"]);
    assert_eq!(covered("fn f(int n) -> int requires n > 0 { if 0 == n { return 0; } return n; }"), ["never"]);
    assert_eq!(covered("fn f(int n) -> int requires n >= 0 && n < 10 { if n >= 10 { return 0; } return n; }"), ["never"]);
    assert_eq!(covered("fn f(int n) -> int requires n != 3 { if n == 3 { return 0; } return n; }"), ["never"]);
    // `else if` arms too.
    assert_eq!(
        covered("fn f(int n, int m) -> int requires n >= 1 { if m > 0 { return m; } else if n <= 0 { return 0; } return n; }"),
        ["never"]
    );
}

#[test]
fn a_check_the_clause_does_not_decide_is_left_alone() {
    assert!(covered("fn f(int n) -> int requires n >= 1 { if n < 5 { return 0; } return n; }").is_empty());
    assert!(covered("fn f(int n, int m) -> int requires n >= 1 { if m < 1 { return 0; } return n; }").is_empty());
    // Not an `int`: the parameter `s` is left out.
    assert!(covered("fn f(float s) -> int requires s >= 1 { if s < 1 { return 0; } return 1; }").is_empty());
    // An `ensures` is not a `requires`.
    assert!(covered("fn f(int n) -> int ensures n >= 1 { if n < 1 { return 0; } return n; }").is_empty());
}

#[test]
fn a_name_that_may_change_loses_its_bound() {
    assert!(covered("fn f(int n) -> int requires n >= 1 { n = n - 2; if n < 1 { return 0; } return n; }").is_empty());
    assert!(covered("fn f(int n) -> int requires n >= 1 { n--; if n < 1 { return 0; } return n; }").is_empty());
    assert!(covered("fn f(int n) -> int requires n >= 1 { let n = 0 - 5; if n < 1 { return 0; } return n; }").is_empty());
    assert!(covered("fn f(int n) -> int requires n >= 1 { while n > 3 { n -= 1; } if n < 1 { return 0; } return n; }").is_empty());
    // A check before the change still counts.
    assert_eq!(covered("fn f(int n) -> int requires n >= 1 { if n < 1 { return 0; } n = 0; return n; }"), ["never"]);
}

#[test]
fn a_callee_ensures_covers_the_caller_check() {
    let src = "fn pos(int x) -> int ensures result > 0 { if x > 0 { return x; } return 1; }
fn f(int x) -> int { let p = pos(x); if p <= 0 { return 0; } return p; }";
    assert_eq!(covered(src), ["never"]);
    // Reassigned: no bound.
    let src = "fn pos(int x) -> int ensures result > 0 { if x > 0 { return x; } return 1; }
fn f(int x) -> int { let p = pos(x); p = p - 1; if p <= 0 { return 0; } return p; }";
    assert!(covered(src).is_empty());
    // Two functions of that name: which one is called is not this pass's.
    let src = "fn pos(int x) -> int ensures result > 0 { return 1; }
fn pos(string x) -> int ensures result > 0 { return 1; }
fn f(int x) -> int { let p = pos(x); if p <= 0 { return 0; } return p; }";
    assert!(covered(src).is_empty());
}
