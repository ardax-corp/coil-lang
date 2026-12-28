//! Copy-on-write warnings: E0141 at a write that copies, with the borrow
//! that avoids it, E0142 at a write to a temporary copy, and E0143 at an
//! assignment to a `use (mut x)` capture.

use compiler::Pipeline;
use reporting::ErrorCode;

/// `(code, message, help)` of each copy-on-write warning in `src`.
fn cow_notes(src: &str) -> Vec<(ErrorCode, String, String)> {
    let mut pipeline = Pipeline::new();
    pipeline.compile_src(src).expect("compile");
    pipeline
        .messages()
        .iter()
        .filter(|m| matches!(m.code(), Some(ErrorCode::CowCopy | ErrorCode::CowDroppedWrite | ErrorCode::CaptureAssign)))
        .map(|m| (m.code().unwrap(), m.message().to_string(), m.help().clone().unwrap_or_default()))
        .collect()
}

const ITEM: &str = "
class Item {
    pub n: int,
}

impl Item {
    pub fn bump() {
        self.n += 1;
    }
}
";

#[test]
fn a_write_to_an_unused_copy_suggests_a_let_borrow() {
    let src = format!("{ITEM}
fn main() {{
    let a = new Item(1);
    let b = a;
    b.n = 2;
    b.bump();
    if a.n != 1 {{
        panic \"copy\";
    }}
}}
");
    let notes = cow_notes(&src);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].0, ErrorCode::CowCopy);
    assert!(notes[0].1.contains("this write is lost: it changes `b`, a copy of `a`"), "{notes:?}");
    assert!(notes[0].2.contains("`let b = mut a`"), "{notes:?}");
}

// A copy that is used once it is changed was made on purpose.
#[test]
fn a_copy_used_after_the_write_does_not_warn() {
    for then in ["if a.n + b.n != 3 { panic \"copy\"; }", "return b;", "let f = fn () use (b) { b.n }; let _ = f();", "let v = [b]; let _ = v.len() + a.n;"] {
        let src = format!("{ITEM}
fn changed(Item a) -> Item {{
    let b = a;
    b.n = 2;
    {then}
    return a;
}}

fn main() {{
    let a = new Item(1);
    let _ = changed(a).n + a.n;
}}
");
        let notes = cow_notes(&src);
        assert!(notes.is_empty(), "{then}: {notes:?}");
    }
}

// A loop reads what its last round wrote, but only to write it again.
#[test]
fn a_copy_read_only_to_be_written_warns() {
    let looped = |body: &str| {
        cow_notes(&format!("
fn fill(Vec<int> v, int n) -> int {{
    let o = v;
    let t = 0;
    for i in 0..n {{
        {body}
    }}
    return t + v.len();
}}

fn main() {{
    let v: Vec<int> = [1, 2];
    let _ = fill(v, 2) + v[0];
}}
"))
    };
    assert_eq!(looped("o[i] = o[i] + 1;").len(), 1);
    assert_eq!(looped("o[i] += 1;").len(), 1);
    assert!(looped("o[i] += 1; t += o[i];").is_empty());
}

// A write through a trait may reach a `shared class`.
#[test]
fn a_write_through_a_trait_value_does_not_warn() {
    let notes = cow_notes("
trait Put<S> {
    fn put(S s, int n) {}
}
shared class Sink {
    pub n: int,
}
impl Put for Sink {
    fn put(Sink s, int n) {
        s.n += n;
    }
}
fn main() {
    let s = new Sink(1);
    let p: Put = s;
    p.put(2);
    if s.n != 3 {
        panic \"shared\";
    }
}
");
    assert!(notes.is_empty(), "{notes:?}");
}

// #2073: a `for` binding is borrowed with `for mut`, not `let … = mut`.
#[test]
fn for_copy_suggests_for_mut() {
    let src = format!("{ITEM}
fn main() {{
    let items: Vec<Item> = [new Item(1)];
    for it in items {{
        it.n = 9;
    }}
    if items[0].n != 1 {{
        panic \"copy\";
    }}
}}
");
    let notes = cow_notes(&src);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].2.contains("`for mut it in items`"), "{notes:?}");
}

#[test]
fn write_to_a_returned_element_is_a_dropped_write() {
    let src = format!("{ITEM}
fn first(Vec<Item> v) -> Item {{
    return v[0];
}}

fn main() {{
    let items: Vec<Item> = [new Item(1)];
    first(items).bump();
    if items[0].n != 1 {{
        panic \"dropped\";
    }}
}}
");
    let notes = cow_notes(&src);
    assert!(notes.iter().any(|n| n.0 == ErrorCode::CowDroppedWrite && n.1.contains("`.bump()`")), "{notes:?}");
}

// #3247: a field store into a call's result lowers (the call runs into a
// temp) and warns as a method write to one does.
#[test]
fn field_store_to_a_returned_element_is_a_dropped_write() {
    let src = format!("{ITEM}
fn first(Vec<Item> v) -> Item {{
    return v[0];
}}

fn main() {{
    let items: Vec<Item> = [new Item(1)];
    first(items).n = 5;
}}
");
    let notes = cow_notes(&src);
    assert!(notes.iter().any(|n| n.0 == ErrorCode::CowDroppedWrite && n.1.contains("`.n = …`")), "{notes:?}");
}

// #2072: `use (mut n)` shares `n`'s object; assigning `n` stays in the
// closure.
#[test]
fn assigning_a_mut_capture_warns() {
    let notes = cow_notes("
fn main() {
    let n = 0;
    let f = fn () use (mut n) { n += 1; };
    f();
    if n != 0 {
        panic \"write-back\";
    }
}
");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].0, ErrorCode::CaptureAssign);
    assert!(notes[0].2.contains("`Ref<T>`"), "{notes:?}");
}

#[test]
fn writing_through_a_mut_capture_does_not_warn() {
    let src = format!("{ITEM}
fn main() {{
    let it = new Item(1);
    let f = fn () use (mut it) {{ it.n += 1; }};
    f();
    if it.n != 2 {{
        panic \"borrow\";
    }}
}}
");
    assert!(cow_notes(&src).is_empty(), "{:?}", cow_notes(&src));
}

// #2155: a `Stream` is an opaque handle, so passing a captured one on is no copy.
#[test]
fn captured_stream_passed_on_does_not_warn() {
    let src = "
use io::{close};
fn takes(Stream s, Stream -> unit h) { h(s); }
fn run(Stream l) {
    let g = fn () use (l) { takes(l, fn (Stream x) { let _ = close(x); }); };
    g();
}
fn main() {}
";
    let notes = cow_notes(src);
    assert!(notes.is_empty(), "{notes:?}");
}
