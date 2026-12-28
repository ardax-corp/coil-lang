//! `#[allow(…)]` over warnings, and `--deny-warnings`
//! (`compiler/src/allow.rs`).

use reporting::{ErrorCode, MessageKind};

/// A function that loses a write (E0141), with `on` before it and `open` /
/// `close` around the write.
fn lossy(on: &str, open: &str, close: &str) -> String {
    format!(
        "class Item {{
    pub n: int,
}}

{on}
fn lose(Item a) -> int {{
    {open}
    let b = a;
    b.n = 2;
    {close}
    return a.n;
}}

fn main() {{
    let a = new Item(1);
    let _ = lose(a) + a.n;
}}
"
    )
}

/// The kinds and codes `src` is reported with, and whether it compiled.
fn compile(src: &str, deny: bool) -> (Vec<(MessageKind, Option<ErrorCode>)>, bool) {
    let mut pipeline = compiler::Pipeline::new();
    pipeline.set_deny_warnings(deny);
    let ok = pipeline.compile_src(src).is_ok() && !pipeline.had_errors();
    (pipeline.messages().iter().map(|m| (*m.kind(), m.code())).collect(), ok)
}

const LOST: Option<ErrorCode> = Some(ErrorCode::CowCopy);

#[test]
fn a_denied_warning_is_an_error() {
    let src = lossy("", "", "");
    assert_eq!(compile(&src, false), (vec![(MessageKind::WARNING, LOST)], true));
    assert_eq!(compile(&src, true), (vec![(MessageKind::ERROR, LOST)], false));
}

#[test]
fn an_allowed_warning_is_not_reported() {
    for src in [
        lossy("", "#[allow(E0141)] {", "}"),
        lossy("", "#[allow(E0136, E0141)] {", "}"),
        lossy("", "#[allow(warnings)] {", "}"),
        lossy("#[allow(E0141)]", "", ""),
    ] {
        assert_eq!(compile(&src, true), (Vec::new(), true), "{src}");
    }
    // Another warning's name does not cover it.
    assert!(!compile(&lossy("", "#[allow(E0136)] {", "}"), true).1);
    assert!(!compile(&lossy("", "#[allow(rewrites)] {", "}"), true).1);
}

#[test]
fn an_allowed_block_runs_as_a_block() {
    let (messages, ok) = compile("fn main() { let n = 1; #[allow(rewrites)] { n = n + 1; } if n != 2 { panic \"n\"; } }", false);
    assert!(ok, "{messages:?}");
}

#[test]
fn allow_names_a_warning_or_a_rewrite() {
    for bad in ["#[allow(E0100)] {}", "#[allow(nothing)] {}", "#[allow] {}", "#[inline] {}", "#[memory(Arena)] {}"] {
        let (messages, ok) = compile(&format!("fn main() {{ {bad} }}"), false);
        assert!(!ok, "{bad}: {messages:?}");
    }
    assert!(!compile("#[allow(nothing)] class A { pub n: int, } fn main() {}", false).1);
}
