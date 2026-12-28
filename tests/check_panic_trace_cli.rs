//! A check the compiler made (a failed `Vec<byte>` to `[byte; N]` cast)
//! reports its call stack as any runtime error does, without
//! `COIL_BACKTRACE`; an explicit `panic` still prints only its line
//! (#2859). On native code, on the wasm engine and from a `.ccoil`
//! archive.

use std::path::{Path, PathBuf};
use std::process::Command;

fn coil() -> Command {
    let mut cmd = Command::new(std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)"));
    cmd.env_remove("COIL_BACKTRACE");
    cmd
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil-check-panic-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The panic report in `stderr`: its `panic:` line and the frames after it.
fn report(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let start = text.find("panic:").unwrap_or_else(|| panic!("no panic in:\n{text}"));
    text[start..].lines().take_while(|l| l.starts_with("panic:") || l.starts_with("  ")).collect::<Vec<_>>().join("\n")
}

fn run(file: &Path, args: &[&str]) -> String {
    let out = coil().args(args).arg(file).output().expect("spawn coil");
    assert!(!out.status.success(), "{} {args:?}: expected a panic", file.display());
    report(&out.stderr)
}

/// The frames' function names, innermost first.
fn frames(report: &str) -> Vec<String> {
    report.lines().skip(1).map(|l| l.trim_start().trim_start_matches("in ").split(" at ").next().unwrap_or("").to_string()).collect()
}

const CAST: &str = "\
fn to2(Vec<byte> v) -> [byte; 2] {
    return v as [byte; 2];
}

fn main() {
    let v: Vec<byte> = Vec::new();
    v.push(1);
    let a = to2(v);
    if a[0] == 7 {
        panic(\"unreachable\");
    }
}
";

#[test]
fn a_failed_cast_prints_its_call_stack() {
    let dir = scratch("cast");
    let file = dir.join("cast.coil");
    std::fs::write(&file, CAST).expect("write source");
    for args in [&["-O", "0"][..], &[], &["--engine", "wasm"], &["--clone-budget", "0"]] {
        let got = run(&file, args);
        assert!(got.starts_with("panic: cannot cast a `Vec<byte>` of 1 bytes to `[byte; 2]`"), "{args:?}:\n{got}");
        assert_eq!(frames(&got), ["to2", "main"], "{args:?}:\n{got}");
    }
    // Through the archive's MIR section too.
    let archive = dir.join("cast.ccoil");
    let out = coil().arg("compile").arg(&file).arg("-o").arg(&archive).output().expect("spawn coil compile");
    assert!(out.status.success(), "compile: {}", String::from_utf8_lossy(&out.stderr));
    let out = coil().arg("run").arg(&archive).output().expect("spawn coil run");
    assert!(!out.status.success(), "archive: expected a panic");
    assert_eq!(frames(&report(&out.stderr)), ["to2", "main"]);
}

#[test]
fn an_explicit_panic_prints_only_its_line() {
    let dir = scratch("explicit");
    let file = dir.join("explicit.coil");
    std::fs::write(&file, "fn f() {\n    panic(\"stop\");\n}\n\nfn main() {\n    f();\n}\n").expect("write source");
    for args in [&[][..], &["--engine", "wasm"]] {
        let got = run(&file, args);
        assert!(got.starts_with("panic: stop"), "{args:?}:\n{got}");
        assert!(frames(&got).is_empty(), "{args:?}:\n{got}");
    }
}
