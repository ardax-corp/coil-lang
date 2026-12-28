//! A crash in a case fails that case, and the run goes on.
#![cfg(unix)]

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
