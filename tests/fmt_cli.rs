//! Integration tests for `coil fmt`.

use std::path::PathBuf;
use std::process::Command;

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn ensure_coil_fmt() {
    // Once per test binary: tests run in parallel, and a second
    // `cargo build` can relink the helper while another test runs it
    // (#2116).
    static BUILT: std::sync::Once = std::sync::Once::new();
    BUILT.call_once(|| {
        let coil = PathBuf::from(coil_bin());
        let helper = coil_cli::sibling_bin(&coil, "coil-fmt");
        // Build even when present: a helper left from other sources is one
        // `coil` refuses to run (#1598), and cargo makes a fresh one a no-op.
        let status = Command::new("cargo")
            .args(["build", "-q", "-p", "coil-fmt"])
            .args(release_flag(&coil))
            .status()
            .expect("spawn cargo build -p coil-fmt");
        assert!(
            status.success() && helper.is_file(),
            "coil-fmt missing at {}",
            helper.display()
        );
    });
}

fn scratch_dir(suffix: &str) -> PathBuf {
    let cwd = std::env::temp_dir().join(format!(
        "coil_fmt_{suffix}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");
    cwd
}

#[test]
fn fmt_rewrites_messy_file_in_place() {
    ensure_coil_fmt();
    let cwd = scratch_dir("rewrite");
    let path = cwd.join("messy.coil");
    let messy = "fn  main ( ) { return  ; }\n";
    std::fs::write(&path, messy).expect("write");

    let out = Command::new(coil_bin())
        .args(["fmt", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt");
    assert!(
        out.status.success(),
        "fmt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let rewritten = std::fs::read_to_string(&path).expect("read");
    assert_ne!(rewritten, messy);
    assert!(
        rewritten.contains("fn main"),
        "expected formatted fn, got:\n{rewritten}"
    );

    let check = Command::new(coil_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt --check");
    assert!(
        check.status.success(),
        "already-formatted file should pass --check: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn fmt_check_fails_when_reformat_needed() {
    ensure_coil_fmt();
    let cwd = scratch_dir("check");
    let path = cwd.join("messy.coil");
    std::fs::write(&path, "fn  main ( ) { return  ; }\n").expect("write");
    let before = std::fs::read_to_string(&path).unwrap();

    let out = Command::new(coil_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt --check");
    assert!(
        !out.status.success(),
        "expected non-zero exit when reformat needed"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("would reformat") || err.contains("would be reformatted"),
        "stderr={err}"
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "--check must not rewrite");

    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn fmt_walks_directory() {
    ensure_coil_fmt();
    let cwd = scratch_dir("dir");
    let nested = cwd.join("pkg");
    std::fs::create_dir_all(&nested).unwrap();
    let a = cwd.join("a.coil");
    let b = nested.join("b.coil");
    std::fs::write(&a, "fn  main ( ) { return  ; }\n").unwrap();
    std::fs::write(&b, "fn  g ( ) { return  ; }\n").unwrap();

    let out = Command::new(coil_bin())
        .args(["fmt", cwd.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt dir");
    assert!(
        out.status.success(),
        "fmt dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(std::fs::read_to_string(&a).unwrap().contains("fn main"));
    assert!(std::fs::read_to_string(&b).unwrap().contains("fn g"));

    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn fmt_preserves_comments_and_docs() {
    ensure_coil_fmt();
    let cwd = scratch_dir("docs");
    let path = cwd.join("doc.coil");
    let src = "\
/// Adds one.
fn  add ( int x ) -> int {
    // body note
    return x + 1;
}
";
    std::fs::write(&path, src).expect("write");

    let out = Command::new(coil_bin())
        .args(["fmt", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt");
    assert!(
        out.status.success(),
        "fmt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let rewritten = std::fs::read_to_string(&path).expect("read");
    assert!(
        rewritten.contains("/// Adds one."),
        "docs lost:\n{rewritten}"
    );
    assert!(
        rewritten.contains("// body note"),
        "comment lost:\n{rewritten}"
    );

    let check = Command::new(coil_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt --check");
    assert!(
        check.status.success(),
        "formatted docs file should pass --check: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    let _ = std::fs::remove_dir_all(&cwd);
}

/// Runs `coil fmt` on `src` and returns the rewritten text, asserting that a
/// second run changes nothing.
fn fmt_roundtrip(suffix: &str, src: &str) -> String {
    ensure_coil_fmt();
    let cwd = scratch_dir(suffix);
    let path = cwd.join("case.coil");
    std::fs::write(&path, src).expect("write");
    let out = Command::new(coil_bin())
        .args(["fmt", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt");
    assert!(
        out.status.success(),
        "fmt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rewritten = std::fs::read_to_string(&path).expect("read");
    let check = Command::new(coil_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt --check");
    assert!(
        check.status.success(),
        "formatted output should pass --check:\n{rewritten}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
    rewritten
}

/// A `//` comment between declarations of an `extern` block stays inside it
/// (coil-lang#2910).
#[test]
fn fmt_keeps_comments_inside_extern_block() {
    let src = "\
extern \"sum\" {
    // Before the first.
    fn sum(int a, int b) -> int;
    // Between.
    fn widen(int x) -> int;
    // After the last.
}

fn main() {}
";
    let out = fmt_roundtrip("extern_comments", src);
    assert_eq!(out, src, "extern block comments moved:\n{out}");
}

/// `///` before an `impl` is accepted as its docs and survives `coil fmt`.
#[test]
fn fmt_accepts_docs_before_impl() {
    let src = "\
class Point {
    x: int,
    y: int,
}

/// Inherent methods.
impl Point {
    pub fn sum() -> int {
        return self.x + self.y;
    }
}

trait Show {
    fn show(Point p) -> int {}
}

/// The trait instance.
impl Show for Point {
    pub fn show(Point p) -> int {
        return p.x;
    }
}

fn main() {}
";
    let out = fmt_roundtrip("impl_docs", src);
    assert_eq!(out, src, "impl docs lost:\n{out}");
}

/// `coil fmt` and the compiler share the parser, so `pub` on a top-level
/// item is rejected by both with the same message (coil-lang#1725).
#[test]
fn fmt_rejects_pub_on_top_level_item_like_the_compiler() {
    ensure_coil_fmt();
    let cwd = scratch_dir("pub-item");
    let path = cwd.join("pub_item.coil");
    let src = "pub const X = 1;\n\nfn main() {\n    println(X);\n}\n";
    std::fs::write(&path, src).expect("write");

    let fmt = Command::new(coil_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .expect("spawn coil fmt --check");
    let run = Command::new(coil_bin())
        .arg(path.to_str().unwrap())
        .output()
        .expect("spawn coil");
    let fmt_err = String::from_utf8_lossy(&fmt.stderr);
    let run_err = String::from_utf8_lossy(&run.stderr);
    assert!(!fmt.status.success(), "fmt accepted it: {fmt_err}");
    assert!(!run.status.success(), "coil accepted it: {run_err}");
    for (tool, err) in [("coil fmt", &fmt_err), ("coil", &run_err)] {
        assert!(
            err.contains("`pub` is not allowed on `const`"),
            "{tool} should name `pub`:\n{err}"
        );
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), src, "file untouched");

    let _ = std::fs::remove_dir_all(&cwd);
}

const LONGHAND: &str = "fn sum(Vec<int> xs) -> int {
    let n = 0;
    let i = 0;
    while i < xs.len() {
        n = n + xs[i];
        i = i + 1;
    }
    #[allow(rewrites)]
    {
        n = n + 1;
    }
    return n;
}
";

#[test]
fn fmt_fix_rewrites_and_plain_fmt_does_not() {
    ensure_coil_fmt();
    let cwd = scratch_dir("fix");
    let path = cwd.join("a.coil");
    std::fs::write(&path, LONGHAND).expect("write");
    let fmt = |flags: &[&str]| {
        let out = Command::new(coil_bin()).arg("fmt").args(flags).arg(&path).output().expect("spawn coil fmt");
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned(), std::fs::read_to_string(&path).expect("read"))
    };

    assert_eq!(fmt(&["--check"]).0, Some(0), "layout alone is fine");
    assert_eq!(fmt(&[]).2, LONGHAND);

    let (code, listed, text) = fmt(&["--fix", "--check"]);
    assert_eq!((code, text.as_str()), (Some(1), LONGHAND));
    assert!(listed.contains(&format!("{}:5:9: ", path.display())) && listed.contains("(compound_assign)"), "{listed}");
    assert!(!listed.contains(":10:9: "), "an allowed block is left alone: {listed}");

    let (code, _, fixed) = fmt(&["--fix"]);
    assert_eq!(code, Some(0));
    assert!(fixed.contains("n += ") && !fixed.contains("while"), "{fixed}");
    assert!(fixed.contains("    #[allow(rewrites)]\n    {\n        n = n + 1;\n    }\n"), "{fixed}");
    assert_eq!(fmt(&["--fix", "--check"]).0, Some(0), "nothing is left to rewrite");
    let _ = std::fs::remove_dir_all(&cwd);
}

/// `--release` when `coil` is a release build, so the helper matches it.
fn release_flag(coil: &std::path::Path) -> &'static [&'static str] {
    match coil.parent().and_then(std::path::Path::file_name) {
        Some(dir) if dir == "release" => &["--release"],
        _ => &[],
    }
}
