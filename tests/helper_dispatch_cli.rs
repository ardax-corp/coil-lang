//! Integration tests for `coil` helper re-exec (`coil-{debug,dissect,test}`) and
//! of the tools spool installs (`coil-{fmt,lsp,doc,verify}`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn coil_bin() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_BIN_EXE_coil")
            .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)"),
    )
}

fn scratch_dir(suffix: &str) -> PathBuf {
    let cwd = std::env::temp_dir().join(format!("coil_dispatch_{suffix}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");
    cwd
}

/// `coil` alone in a fresh directory (no helper binaries beside it).
///
/// A hard link has no write fd at all; a copy (other filesystem) is closed
/// before we spawn, but a `fork` on another test thread can still inherit
/// the fd while it is open, so exec'ing the copy may fail with `ETXTBSY`
/// until that child execs (#599). [`run`] retries for that window.
fn isolated_coil(cwd: &Path) -> PathBuf {
    let isolated = cwd.join(format!("coil{}", std::env::consts::EXE_SUFFIX));
    if std::fs::hard_link(coil_bin(), &isolated).is_err() {
        std::fs::copy(coil_bin(), &isolated).expect("copy coil without helpers");
    }
    isolated
}

/// Run `bin args…`, retrying while the binary is still busy (see [`isolated_coil`]).
fn run(bin: &Path, args: &[&str]) -> Output {
    run_with(bin, args, |_| {})
}

fn run_with(bin: &Path, args: &[&str], set: impl Fn(&mut Command)) -> Output {
    let mut attempt = 0;
    loop {
        let mut command = Command::new(bin);
        command.args(args);
        set(&mut command);
        match command.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 50 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => {
                return result.unwrap_or_else(|e| panic!("spawn {} {args:?}: {e}", bin.display()));
            }
        }
    }
}

/// `coil args…` with no `coil-*` tool in reach: `COIL_HOME` is `home`.
fn run_with_home(bin: &Path, home: &Path, args: &[&str]) -> Output {
    run_with(bin, args, |command| {
        command.env("COIL_HOME", home).env("PATH", "");
    })
}

#[test]
fn missing_tool_says_how_to_install_it() {
    let cwd = scratch_dir("missing");
    let isolated = isolated_coil(&cwd);
    for sub in ["fmt", "lsp", "doc", "verify"] {
        let out = run_with_home(&isolated, &cwd.join("home"), &[sub, "x.coil"]);
        assert!(!out.status.success(), "expected failure when coil-{sub} is absent");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("coil-{sub}")) && err.contains("spool setup --tools-only"), "stderr={err}");
    }
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The tool in `$COIL_HOME/bin` gets the arguments, this coil's path and no
/// build id, and its exit code is coil's.
#[cfg(unix)]
#[test]
fn installed_tool_gets_the_arguments() {
    use std::os::unix::fs::PermissionsExt;
    let cwd = scratch_dir("tool");
    let isolated = isolated_coil(&cwd);
    let bin = cwd.join("home/bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let tool = bin.join("coil-fmt");
    std::fs::write(&tool, "#!/bin/sh\necho \"$* [$COIL_PARENT_BUILD_ID] $COIL_PARENT_EXE\"\nexit 3\n").expect("tool");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = run_with_home(&isolated, &cwd.join("home"), &["fmt", "--check", "a b.coil"]);
    assert_eq!(out.status.code(), Some(3), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("--check a b.coil [] ") && text.contains("coil"), "stdout={text}");
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn test_subcommand_requires_and_forwards_to_coil_test() {
    let cwd = scratch_dir("test_missing");
    let isolated = isolated_coil(&cwd);
    let out = run(&isolated, &["test", "--fail-fast"]);
    assert!(
        !out.status.success(),
        "expected failure when coil-test is absent"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("requires `coil-test`"), "stderr={err}");
    let _ = std::fs::remove_dir_all(&cwd);

    // Beside the real helper, unknown flags reach `coil-test` and are rejected there.
    // Build even when present: a helper left from other sources is one
    // `coil` refuses to run (#1598), and cargo makes a fresh one a no-op.
    let helper = coil_cli::sibling_bin(&coil_bin(), "coil-test");
    let release: &[&str] = match coil_bin().parent().and_then(Path::file_name) {
        Some(dir) if dir == "release" => &["--release"],
        _ => &[],
    };
    let status = Command::new("cargo")
        .args(["build", "-q", "-p", "coil-test"])
        .args(release)
        .status()
        .expect("spawn cargo build -p coil-test");
    assert!(
        status.success() && helper.is_file(),
        "coil-test missing at {}",
        helper.display()
    );
    let out = Command::new(coil_bin())
        .args(["test", "--definitely-not-a-flag"])
        .output()
        .expect("spawn coil test");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unexpected argument"), "stderr={err}");

    // `coil mutate` is `coil-test mutate`.
    let out = Command::new(coil_bin())
        .args(["mutate", "--operators", "nope"])
        .output()
        .expect("spawn coil mutate");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("unknown mutation operator `nope`"),
        "stderr={err}"
    );
    assert!(err.contains("coil mutate"), "mutate usage follows: {err}");
}
