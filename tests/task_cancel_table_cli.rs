//! The scheduler's cancellation tables (`machine/src/task_cancel_table.rs`)
//! are what the Coil state machine in `machine/coil/task_cancel.coil`
//! decides: its generator writes them the same way on native code and on
//! the wasm engine, and its decision-table tests pass on both.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Each engine's `coil` run flags and `coil test` flags.
const ENGINES: [(&str, &[&str], &[&str]); 2] = [("native", &[], &["--engine", "native"]), ("wasm", &["--engine", "wasm"], &["--engine", "wasm"])];

fn coil() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn machine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("machine")
}

fn with_roots(cmd: &mut Command) {
    cmd.arg("--root").arg(machine_dir().join("coil"));
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
}

/// `coil test` re-execs `coil-test`, which `cargo test -p coil` alone does
/// not build: build it in this `coil`'s profile.
fn ensure_coil_test() {
    let coil = PathBuf::from(coil());
    let release: &[&str] = match coil.parent().and_then(Path::file_name) {
        Some(dir) if dir == "release" => &["--release"],
        _ => &[],
    };
    let status = Command::new("cargo")
        .args(["build", "-q", "-p", "coil-test"])
        .args(release)
        .status()
        .expect("spawn cargo build -p coil-test");
    let helper = coil_cli::sibling_bin(&coil, "coil-test");
    assert!(status.success() && helper.is_file(), "coil-test missing at {}", helper.display());
}

#[test]
fn generated_tables_match_the_coil_state_machine() {
    // A Windows checkout may turn the file's line ends into CRLF; the
    // generator always writes LF.
    let checked_in = std::fs::read_to_string(machine_dir().join("src/task_cancel_table.rs"))
        .expect("read the generated tables")
        .replace("\r\n", "\n");
    for (engine, run, _) in ENGINES {
        let mut cmd = Command::new(coil());
        cmd.args(run);
        with_roots(&mut cmd);
        let out = cmd.arg(machine_dir().join("coil/task_cancel_table.coil")).output().expect("run coil");
        assert!(out.status.success(), "{engine}: {}", String::from_utf8_lossy(&out.stderr));
        let generated = String::from_utf8(out.stdout).expect("utf-8 tables").replace("\r\n", "\n");
        assert!(
            generated == checked_in,
            "{engine}: machine/src/task_cancel_table.rs is stale; regenerate it with \
             `coil --root machine/coil machine/coil/task_cancel_table.coil > machine/src/task_cancel_table.rs`"
        );
    }
}

#[test]
fn decision_table_cases_pass() {
    ensure_coil_test();
    for (engine, _, test) in ENGINES {
        let mut cmd = Command::new(coil());
        cmd.arg("test").args(test);
        with_roots(&mut cmd);
        let out = cmd.arg(machine_dir().join("coil/task_cancel_test.coil")).output().expect("run coil test");
        assert!(
            out.status.success(),
            "{engine}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
