//! A case that never returns must not hold `coil test` forever: after
//! `--wall-timeout S` its process is ended (`--engine wasm`, in the harness's
//! own process: the engine stops it), the case fails as timed out and the
//! run goes on.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

/// `coil test` re-execs `coil-test`; `cargo test -p coil` alone does not build it.
fn ensure_coil_test() {
    // Once per test binary: tests run in parallel, and a second
    // `cargo build` can relink the helper while another test runs it
    // (#2116).
    static BUILT: std::sync::Once = std::sync::Once::new();
    BUILT.call_once(|| {
        let coil = PathBuf::from(coil_bin());
        let helper = coil_cli::sibling_bin(&coil, "coil-test");
        let release = coil.parent().and_then(Path::file_name).is_some_and(|d| d == "release");
        let status = Command::new("cargo")
            .args(["build", "-q", "-p", "coil-test"])
            .args(if release { &["--release"][..] } else { &[] })
            .status()
            .expect("spawn cargo build -p coil-test");
        assert!(status.success() && helper.is_file(), "coil-test missing at {}", helper.display());
    });
}

fn temp_cwd(label: &str) -> PathBuf {
    let cwd = std::env::temp_dir().join(format!("coil_wall_timeout_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");
    cwd
}

/// Run `coil test args…` in `cwd`; kill it after `limit` (the old behaviour:
/// a hang). Returns the exit code (`None` when killed) and stderr.
fn run_bounded(cwd: &Path, args: &[&str], limit: Duration) -> (Option<i32>, String) {
    let mut child = Command::new(coil_bin())
        .current_dir(cwd)
        .arg("test")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn coil test");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some(status);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::Read as _;
        let _ = err.read_to_string(&mut stderr);
    }
    (status.and_then(|s| s.code()), stderr.replace('\\', "/"))
}

const SPIN: &str = "test(\"spins\") {\n    let i = 0;\n    while i >= 0 {\n        i = (i + 1) % 1000;\n    }\n}\n";

#[test]
fn a_case_past_the_wall_timeout_fails_and_the_run_goes_on() {
    ensure_coil_test();
    let cwd = temp_cwd("process");
    let tests = cwd.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(tests.join("spin.coil"), format!("{SPIN}\ntest(\"after\") {{}}\n")).unwrap();

    for engine in ["native", "wasm"] {
        let (code, stderr) = run_bounded(&cwd, &["--engine", engine, "--wall-timeout", "2", "--no-shuffle", "tests"], Duration::from_secs(60));
        assert_eq!(code, Some(1), "{engine}: stderr={stderr}");
        assert!(stderr.contains("---- tests/spin.coil: spins ----\nfailed: timed out"), "{engine}: stderr={stderr}");
        assert!(stderr.contains("1 passed; 1 failed; 2 total"), "{engine}: stderr={stderr}");
    }
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn a_finished_case_never_trips_the_wall_timeout() {
    ensure_coil_test();
    let cwd = temp_cwd("finished");
    let tests = cwd.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    // A quick case waited on long after it finished (the runner reports
    // files in start order, so a case can sit done for a while).
    for i in 0..6 {
        std::fs::write(tests.join(format!("q{i}.coil")), "test(\"q\") {\n    let _x = 1;\n}\n").unwrap();
    }
    let (code, stderr) = run_bounded(&cwd, &["--wall-timeout", "1", "-j", "4", "tests"], Duration::from_secs(60));
    assert_eq!(code, Some(0), "stderr={stderr}");
    let _ = std::fs::remove_dir_all(&cwd);
}
