//! A crash in a case fails that case; one of the harness itself, where the
//! cases run in it (`--engine native`), names the signal, the cases in flight
//! and the seed.
#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;

#[test]
fn a_crash_in_a_case_fails_that_case() {
    let root = std::env::temp_dir().join(format!("coil_test_case_crash_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("crash.coil"),
        "extern \"c\" {\n    fn strlen(int text) -> int;\n}\n\ntest(\"it crashes\") {\n    let _ = strlen(4096);\n}\n\ntest(\"it runs\") {}\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_coil-test")).args(["--allow-libc", "--no-shuffle"]).arg(&root).output().expect("spawn coil-test");
    let err = String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(out.status.code(), Some(1), "{:?}: {err}", out.status);
    // The status also says `(core dumped)` where the system writes one.
    for part in ["crash.coil: it crashes", "the case crashed (signal: 11 (SIGSEGV)", "1 passed; 1 failed; 2 total"] {
        assert!(err.contains(part), "`{part}` missing: {err}");
    }
}

#[test]
fn a_crash_names_the_signal_and_the_cases_in_flight() {
    let root = std::env::temp_dir().join(format!("coil_test_crash_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    // C reads through an address nothing is mapped at. It is page aligned:
    // a vectorized `strlen` (macOS on AArch64) reads from the address
    // rounded down to its vector width, and the fault reports that one.
    std::fs::write(
        root.join("crash.coil"),
        "extern \"c\" {\n    fn strlen(int text) -> int;\n}\n\ntest(\"it crashes\") {\n    let _ = strlen(4096);\n}\n",
    )
    .unwrap();
    for jobs in ["1", "2"] {
        let out = Command::new(env!("CARGO_BIN_EXE_coil-test"))
            .args(["--engine", "native", "--seed", "0x7", "--allow-libc", "-j", jobs])
            .arg(&root)
            .output()
            .expect("spawn coil-test");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.signal(), Some(11), "{:?}: {err}", out.status);
        for part in ["coil-test crashed: SIGSEGV at address 0x1000", "stack of the crashed thread:", "crash.coil: it crashes (", "--seed 0x7"] {
            assert!(err.contains(part), "`{part}` missing with -j {jobs}: {err}");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}
