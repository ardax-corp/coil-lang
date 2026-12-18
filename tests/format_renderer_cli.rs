//! A `format` renders through the embedded Coil renderer
//! (`compiler/src/prelude/string/formatting.coil`) and string `+` is `string_concat`:
//! MIR has no `Format` instruction. `tests/strings/format_renderer_fixture.coil`
//! holds the runtime renderer's output, which the Coil one must match.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `coil dissect` re-execs `coil-dissect`; `cargo test -p coil` alone does
/// not build it.
fn ensure_helper(coil: &str, package: &str) {
    let coil = PathBuf::from(coil);
    let helper = coil_cli::sibling_bin(&coil, package);
    let release = coil.parent().and_then(Path::file_name).is_some_and(|d| d == "release");
    let status = Command::new("cargo")
        .args(["build", "-q", "-p", package])
        .args(if release { &["--release"][..] } else { &[] })
        .status()
        .unwrap_or_else(|e| panic!("spawn cargo build -p {package}: {e}"));
    assert!(status.success() && helper.is_file(), "{package} missing at {}", helper.display());
}

#[test]
fn format_lowers_to_the_coil_renderer() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    ensure_helper(&bin, "coil-dissect");
    let dir = std::env::temp_dir().join(format!("coil_format_renderer_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("render.coil");
    std::fs::write(
        &file,
        "use string::{format};\n\nfn show(int n) -> string {\n    return format(\"n=%i\", n);\n}\n\nfn main() {\n    let _ = show(3);\n}\n",
    )
    .unwrap();
    let out = Command::new(&bin).args(["dissect", "--fn", "main"]).arg(&file).output().expect("coil dissect");
    let mir = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(mir.contains("call.i64"), "{mir}");
    let renderer = Command::new(&bin)
        .args(["dissect", "--fn", "string::formatting::int_arg"])
        .arg(&file)
        .output()
        .expect("coil dissect renderer");
    assert!(renderer.status.success(), "{}", String::from_utf8_lossy(&renderer.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}
