use super::*;
use crate::fmt::format_source;

/// `body` as a function's body, rewritten and laid out, without the function.
fn fixed_in(head: &str, body: &str) -> String {
    let src = format!("{head} {{\n{body}\n}}\n");
    let (fixed, _) = fix_source(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
    let out = format_source(&fixed).unwrap_or_else(|e| panic!("{fixed}: {e:?}"));
    let again = fix_source(&out).unwrap().0;
    assert_eq!(format_source(&again).unwrap(), out, "a second run changes the result");
    let (_, rest) = out.split_once("{\n").unwrap();
    unindent(rest.rsplit_once('}').unwrap().0)
}

fn unindent(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let by = lines.iter().map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    lines.iter().map(|l| &l[by..]).collect::<Vec<_>>().join("\n")
}

const HEAD: &str = "fn f(Vec<int> xs, string s, int n, Option<int> o, Result<int, string> r, bool b)";

#[track_caller]
fn check(body: &str, want: &str) {
    assert_eq!(fixed_in(HEAD, body), unindent(want));
}

#[track_caller]
fn kept(body: &str) {
    let src = format!("{HEAD} {{\n{body}\n}}\n");
    let found = suggestions(&src).unwrap();
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn compound_assignments() {
    check("n = n + 1;", "n += 1;");
    check("n = n * (n + 2);", "n *= n + 2;");
    check("xs[n + 1] = xs[n + 1] - 3;", "xs[n + 1] -= 3;");
    check("n = n << 2;", "n <<= 2;");
    kept("n = n + 1 + 2;");
    kept("n = 1 + n;");
    // The index would run once instead of twice.
    kept("xs[g()] = xs[g()] + 1;");
}

#[test]
fn coalescing() {
    check("let v = match o { Some(x) => x, None => n + 1 };", "let v = o ?? (n + 1);");
    check("let v = match g(o) { Option::None => 0, Option::Some(x) => x };", "let v = g(o) ?? 0;");
    check("let v = match r { Ok(x) => x, Err(_) => 0 };", "let v = r.unwrap_or(0);");
    check("let v = match r { Ok(x) => x, Err(e) => 0 };", "let v = r.unwrap_or(0);");
    check("let v = match yield x { Some(v) => v, None => 0 };", "let v = (yield x) ?? 0;");
    check("let v = yield x; return v;", "return yield x;");
    check("let v = 1 + match o { Some(x) => x, default => 0 };", "let v = 1 + (o ?? 0);");
    // `unwrap_or` would run it on success too.
    kept("let v = match r { Ok(x) => x, Err(_) => g(1) };");
    // The fallback reads the error, leaves, or the value is changed.
    kept("let v = match r { Ok(x) => x, Err(e) => e.len() };");
    kept("let v = match o { Some(x) => x, None => panic \"none\" };");
    kept("let v = match o { Some(x) => x + 1, None => 0 };");
}

#[test]
fn question_marks() {
    let result = "fn f(Result<int, string> r) -> Result<int, string>";
    assert_eq!(fixed_in(result, "let v = match r { Ok(x) => x, Err(e) => raise e }; return Ok(v + 1);"), "let v = r?;\nreturn Ok(v + 1);");
    assert_eq!(fixed_in(result, "let v = match r { Ok(x) => x, Err(e) => { return Err(e); } }; return Ok(v + 1);"), "let v = r?;\nreturn Ok(v + 1);");
    let option = "fn f(Option<int> o) -> Option<int>";
    assert_eq!(fixed_in(option, "let v = match o { Some(x) => x, None => { return None; } }; return Some(v + 1);"), "let v = o?;\nreturn Some(v + 1);");
    // An `Err` of another value, or a function that has none to give.
    kept("let v = match r { Ok(x) => x, Err(e) => { return Err(e); } };");
    let other = "fn f(Result<int, string> r) -> Result<int, string> { let v = match r { Ok(x) => x, Err(e) => raise \"no\" }; return Ok(v); }";
    assert_eq!(suggestions(other).unwrap(), []);
}

#[test]
fn a_match_with_one_arm_is_an_if_let() {
    check("match o { Some(v) => { g(v); }, None => {} }", "if let Some(v) = o {\n    g(v);\n}");
    check("match o { default => {}, Some(v) => { g(v); } }", "if let Some(v) = o {\n    g(v);\n}");
    kept("match o { Some(v) => { g(v); }, None => { h(); } }");
}

#[test]
fn a_loop_that_breaks_on_a_pattern_is_a_while_let() {
    check("while true { match xs.pop() { Some(v) => { g(v); }, None => { break; } } }", "while let Some(v) = xs.pop() {\n    g(v);\n}");
    kept("while true { match xs.pop() { Some(v) => { g(v); }, None => { break; } } h(); }");
}

#[test]
fn needless_bools() {
    check("if n > 1 { return true; } else { return false; }", "return n > 1;");
    check("if n > 1 { return false; } return true;", "return !(n > 1);");
    check("if n == 1 { return false; } return true;", "return n != 1;");
    // `b` may be anything that is true or false here.
    kept("if g(b) { return true; } return false;");
    check("if b == true { g(); }", "if b {\n    g();\n}");
    check("if b == false && n > 1 { g(); }", "if !b && n > 1 {\n    g();\n}");
    check("if !(n == 1) { g(); }", "if n != 1 {\n    g();\n}");
    kept("if !(n < 1) { g(); }");
}

#[test]
fn nested_ifs() {
    check("if b { if n > 1 || n < 0 { g(); } }", "if b && (n > 1 || n < 0) {\n    g();\n}");
    check("if b { g(); } else { if n > 1 { h(); } }", "if b {\n    g();\n} else if n > 1 {\n    h();\n}");
    kept("if b { if n > 1 { g(); } else { h(); } }");
    kept("if b { if n > 1 { g(); } } else { h(); }");
    kept("if b { if n > 1 { g(); } h(); }");
}

#[test]
fn a_value_named_only_to_be_returned() {
    check("let v = g(n); return v;", "return g(n);");
    // The type may be what decides the value.
    kept("let v: int = g(n); return v;");
    kept("let v = mut xs; return v;");
}

#[test]
fn counting_loops() {
    check("let i = 0; while i < n { g(i); i += 1; }", "for i in 0..n {\n    g(i);\n}");
    kept("let i = 0; while i <= n { g(i); i += 1; }");
    kept("let i = 0; while i <= 9223372036854775807 { g(i); i += 1; }");
    check("let i = 0; while i <= 9 { g(i); i = i + 1; }", "for i in 0..=9 {\n    g(i);\n}");
    check("let i = n + 1; while i < xs.len() - 1 { g(xs[i]); i++; }", "for i in n + 1..xs.len() - 1 {\n    g(xs[i]);\n}");
    check("let i = 0; let t = 1; while i < n { t += i; i += 1; } g(t);", "let t = 1;\nfor i in 0..n {\n    t += i;\n}\ng(t);");
    // `i` is read after, skipped to, changed, or steps otherwise.
    kept("let i = 0; while i < n { g(i); i += 1; } g(i);");
    kept("let i = 0; while i < n { if b { continue; } g(i); i += 1; }");
    kept("let i = 0; while i < n { if b { i += 2; } g(i); i += 1; }");
    kept("let i = 0; while i < n { g(i); i += 2; }");
    kept("let i = 0; while i < n { i += 1; g(i); }");
    // The end moves, or may.
    kept("let i = 0; while i < n { n = g(i); i += 1; }");
    kept("let i = 0; while i < xs.len() { xs.push(i); i += 1; }");
    kept("let i = 0; while i < xs.len() { g(xs); i += 1; }");
    kept("let i = 0; while i < h() { g(i); i += 1; }");
    kept("let i = 0; let m = mut n; while i < n { m = g(i); i += 1; }");
    kept("let i = 0.0; while i < n { g(i); i += 1; }");
}

#[test]
fn a_loop_over_the_indices_of_a_vec() {
    check("for i in 0..xs.len() { let x = xs[i]; g(x); }", "for x in xs {\n    g(x);\n}");
    check("let i = 0; while i < xs.len() { let x = xs[i]; g(x); i += 1; }", "for x in xs {\n    g(x);\n}");
    kept("for i in 0..xs.len() { let x = xs[i]; g(x, i); }");
    kept("for i in 0..xs.len() { let x = xs[i]; xs[0] = x; }");
    kept("for i in 1..xs.len() { let x = xs[i]; g(x); }");
    // A string's elements are not what `for` gives.
    kept("for i in 0..s.len() { let x = s[i]; g(x); }");
    // Writing `x` would be another copy.
    kept("for i in 0..xs.len() { let x = xs[i]; x += 1; g(x); }");
}

#[test]
fn comments_survive() {
    check(
        "// before\nlet i = 0; // zero\nwhile i < n {\n// inside\ng(i); // call\ni += 1;\n}",
        "// before\n// zero\nfor i in 0..n {\n    // inside\n    g(i); // call\n}",
    );
    kept("let v = match o { Some(x) => x, /* nothing */\n// why\nNone => 0 };");
}

#[test]
fn allowed_code_is_left_alone() {
    kept("#[allow(rewrites)] { n = n + 1; }");
    kept("#[allow(compound_assign)] { n = n + 1; }");
    check("#[allow(range_loop)] { n = n + 1; }", "#[allow(range_loop)]\n{\n    n += 1;\n}");
    assert_eq!(suggestions("#[allow(rewrites)]\nfn f(int n) { n = n + 1; }").unwrap(), []);
    assert_eq!(suggestions("#[allow(rewrites)]\nenum E { A }\nfn f(int n) { n = n + 1; }").unwrap().len(), 1);
}

#[test]
fn macro_arguments_and_templates_are_left_alone() {
    kept("m!(n = n + 1);");
}
