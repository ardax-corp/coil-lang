//! Dependency packages and namespace prefixes (`--package`, `--dep`): the
//! project imports a package under a prefix, a library imports the same
//! package without one, and both see one module with one set of types.

use std::path::{Path, PathBuf};
use std::process::Command;

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

/// The coil-stdlib checkout the workspace tests use.
fn stdlib_dir() -> PathBuf {
    compiler::Pipeline::workspace_language_extra_roots()
        .into_iter()
        .find(|r| r.join("io/sync.coil").is_file())
        .expect("a coil-stdlib checkout (.deps/coil-stdlib or ../coil-stdlib)")
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A project in a scratch dir: `app/` (its root), `shapes/` (a package that
/// defines a type) and `geo/` (a package that uses `shapes` and the stdlib
/// without prefixes).
fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil_packages_cli_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write(&dir, "shapes/shapes.coil", "class Point {\n    pub x: int,\n    pub y: int,\n}\n\nfn sum(Point p) -> int {\n    return p.x + p.y;\n}\n");
    write(
        &dir,
        "geo/geo.coil",
        "use shapes::{Point};\nuse io::sync;\n\nfn corner() -> Point {\n    let _ = io::sync::println(\"geo: corner\");\n    return new shapes::Point(3, 4);\n}\n",
    );
    // The project's own `io` module: no clash with the prefixed stdlib's.
    write(&dir, "app/io/local.coil", "fn seven() -> int {\n    return 7;\n}\n\nfn name() -> string {\n    return \"seven\";\n}\n");
    // A macro whose output names a module as `geo` sees it.
    write(
        &dir,
        "geo/greet.coil",
        "use macro::{Code, Expr};\n\nmacro shout(Expr e) -> Code {\n    return quote expr {\n        io::sync::println(${e})\n    };\n}\n\nmacro total(Expr p) -> Code {\n    return quote expr {\n        sh::shapes::sum(${p})\n    };\n}\n",
    );
    dir
}

fn run(dir: &Path, main: &str, extra: &[&str]) -> std::process::Output {
    write(dir, "app/main.coil", main);
    let stdlib = stdlib_dir();
    Command::new(coil_bin())
        .current_dir(dir)
        .arg("app/main.coil")
        .args(["--root", "app"])
        .arg("--package")
        .arg(format!("stdlib={}", stdlib.display()))
        .args(["--package", "shapes=shapes", "--package", "geo=geo"])
        .args(extra)
        .output()
        .expect("spawn coil")
}

#[test]
fn prefixed_and_plain_imports_name_one_module() {
    let dir = project("one_module");
    let main = "use stdlib::io::sync::{println};\nuse string::{format};\nuse pkg::shapes::{Point, sum};\nuse geo::{corner};\nuse io::local::{seven};\n\nfn main() {\n    let p: Point = corner();\n    let q: pkg::shapes::Point = corner();\n    let _ = println(format(\"sum %i, own %i\", sum(p), seven()));\n    let _ = stdlib::io::sync::println(format(\"%i\", pkg::shapes::sum(q)));\n}\n";
    let out = run(&dir, main, &["--dep", "stdlib:stdlib", "--dep", "shapes:pkg", "--dep", "geo"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "coil failed: {}{}", stdout, String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout, "geo: corner\ngeo: corner\nsum 7, own 7\n7\n");
}

#[test]
fn a_prefixed_package_is_not_visible_without_its_prefix() {
    let dir = project("needs_prefix");
    let main = "use io::sync::{println};\n\nfn main() {\n    let _ = println(\"x\");\n}\n";
    let out = run(&dir, main, &["--dep", "stdlib:stdlib", "--dep", "shapes", "--dep", "geo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("under the prefix `stdlib`"), "{stderr}");
    assert!(stderr.contains("use stdlib::io::sync::println"), "{stderr}");
}

#[test]
fn an_undeclared_package_is_not_the_projects() {
    let dir = project("undeclared");
    let main = "use stdlib::io::sync::{println};\nuse shapes::{Point};\n\nfn main() {\n    let _ = println(\"x\");\n}\n";
    let out = run(&dir, main, &["--dep", "stdlib:stdlib", "--dep", "geo"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("not a dependency of this project"), "{stderr}");
}

#[test]
fn two_unprefixed_packages_with_one_module_name_fail() {
    let dir = project("clash");
    write(&dir, "other/shapes.coil", "fn sum() -> int {\n    return 0;\n}\n");
    let main = "use stdlib::io::sync::{println};\nuse shapes::{sum};\n\nfn main() {\n    let _ = println(\"x\");\n}\n";
    let out = run(&dir, main, &["--package", "other=other", "--dep", "stdlib:stdlib", "--dep", "shapes", "--dep", "other"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("more than one package"), "{stderr}");
}

/// A package's macro output names modules the way that package sees them,
/// and the caller's arguments the way the caller does.
#[test]
fn macro_output_resolves_in_the_providers_view() {
    let dir = project("macro_view");
    let main = "use stdlib::io::sync::{println};\nuse string::{format};\nuse greet::{shout, total};\nuse io::local;\nuse pkg::shapes::{Point};\n\nfn main() {\n    let _ = shout!(io::local::name());\n    let _ = println(format(\"%i\", total!(new pkg::shapes::Point(3, 4))));\n}\n";
    // `geo` imports `shapes` under `sh`, the project under `pkg`.
    let out = run(&dir, main, &["--dep", "stdlib:stdlib", "--dep", "geo", "--dep", "shapes:pkg", "--dep", "geo/shapes:sh"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "coil failed: {}{}", stdout, String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout, "seven\n7\n");
}
