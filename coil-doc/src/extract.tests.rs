use super::*;

const SAMPLE: &str = r#"//! The sample module.
//!
//! More words.
use io::{read};
pub use a::b::{x};
// Plain note.
const MAX: int = 5;
/// Doc const.
const MIN = 1;
/// A fn.
#[inline]
fn f<T: Show>(
    /// the x
    T x, int... rest) -> Option<T> where Into<T, int> uses {read} requires x > 0 ensures true { return None; }
/// Cls
#[derive(Show, Eq)]
class P<T> invariant x >= 0 {
    /// fx
    pub x: int,
    y: T,
}
impl P<T> {
    /// m
    pub static fn new() -> P<T> { return new P<T>(); }
    fn hidden() {}
}
impl Show for P<T> { fn show() -> string { return ""; } }
/// A trait.
trait Tr<T> {
    type Elem;
    /// req
    fn a(T x) -> int;
}
enum E {
    /// v
    A,
    B(int, string),
    C { x: int },
}
type Alias<T> = Vec<T>;
/// mac
macro m(Expr a) -> Code { return quote expr { 1 }; }
"#;

fn item<'a>(file: &'a RawFile, name: &str) -> &'a RawItem {
    file.items.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("{name} missing"))
}

#[test]
fn module_docs_come_from_inner_doc_lines() {
    let file = extract(SAMPLE).unwrap();
    assert_eq!(file.module_docs, "The sample module.\n\nMore words.");
}

#[test]
fn uses_and_reexports_are_listed() {
    let file = extract(SAMPLE).unwrap();
    assert_eq!(file.uses.len(), 2);
    assert!(file.uses[1].public);
    assert_eq!(file.uses[1].path, vec!["a", "b"]);
}

#[test]
fn constants_keep_value_and_comment() {
    let file = extract(SAMPLE).unwrap();
    let max = item(&file, "MAX");
    assert_eq!(max.kind, "const");
    assert_eq!(max.signature, "const MAX: int = 5;");
    assert_eq!(max.comment, "Plain note.");
    assert_eq!(max.ty.as_deref(), Some("int"));
    assert_eq!(item(&file, "MIN").docs, "Doc const.");
}

#[test]
fn functions_have_params_clauses_and_signature() {
    let file = extract(SAMPLE).unwrap();
    let f = item(&file, "f");
    assert_eq!(f.signature, "fn f<T: Show>( T x, int... rest) -> Option<T> where Into<T, int> uses {read}");
    assert_eq!(f.generics, "T: Show");
    assert_eq!(f.params[0].doc.as_deref(), Some("the x"));
    assert!(f.params[1].rest);
    assert_eq!(f.params[1].ty, "int");
    assert_eq!(f.returns.as_deref(), Some("Option<T>"));
    let kinds: Vec<&str> = f.clauses.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(kinds, ["uses", "where", "requires", "ensures"]);
    assert_eq!(f.clauses[2].1, "x > 0");
    assert_eq!(f.line, 12);
}

#[test]
fn classes_fields_impls_traits_enums() {
    let file = extract(SAMPLE).unwrap();
    let p = item(&file, "P");
    assert_eq!(p.signature, "class P<T>");
    assert_eq!(p.invariants, ["x >= 0"]);
    assert_eq!(p.derives, ["Show", "Eq"]);
    assert_eq!(p.members[0].signature, "pub x: int");
    assert!(p.members[0].public);
    assert!(!p.members[1].public);
    let impls: Vec<&RawItem> = file.items.iter().filter(|i| i.kind == "impl").collect();
    assert_eq!(impls[0].members[0].kind, "static method");
    assert_eq!(impls[0].members[0].signature, "pub static fn new() -> P<T>");
    assert!(impls[0].members[0].public);
    assert!(!impls[0].members[1].public);
    assert_eq!(impls[1].trait_name.as_deref(), Some("Show"));
    assert_eq!(impls[1].target.as_deref(), Some("P<T>"));
    let tr = item(&file, "Tr");
    assert_eq!(tr.signature, "trait Tr<T>");
    assert_eq!(tr.members[0].kind, "associated type");
    assert_eq!(tr.members[1].kind, "method");
    assert_eq!(tr.members[1].docs, "req");
    let e = item(&file, "E");
    let sigs: Vec<&str> = e.members.iter().map(|m| m.signature.as_str()).collect();
    assert_eq!(sigs, ["A", "B(int, string)", "C { x: int }"]);
    assert_eq!(item(&file, "Alias").value.as_deref(), Some("Vec<T>"));
    assert_eq!(item(&file, "m").kind, "macro");
}

#[test]
fn bodyless_trait_methods() {
    let file = extract("trait Conn<S> {\n    /// The ALPN.\n    /// more\n    fn protocol(S s) -> string;\n}\n").unwrap();
    let m = &file.items[0].members[0];
    assert_eq!(m.signature, "fn protocol(S s) -> string");
    assert_eq!(m.line, 4);
}
