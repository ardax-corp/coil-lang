//! The public spawn/join contract on one worker through `coil FILE`, on
//! native code and on the wasm engine (`tests/thread_one_worker.coil.in`).
//! Also a `coil test` `main` case whose thread writes after `main` returns
//! (`tests/thread_main_case_join.coil.in`, #3418), and joins that wait
//! near the end of the stack (`tests/thread_join_near_stack_end.coil.in`, #3546).

use std::process::Command;

const EXPECTED: &str = "value 7\nout_of_order 42\npanicked 1\njoined_twice 71\ndetached 1\nnested 42\nreceived 9\nmain_done 1\nlate\n";

#[test]
fn one_worker_keeps_the_spawn_join_contract() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_thread_one_worker_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("one_worker.coil");
    std::fs::write(&file, include_str!("thread_one_worker.coil.in")).unwrap();
    for engine in [&[][..], &["--engine", "wasm"][..]] {
        let out = Command::new(&bin)
            .args(engine)
            .arg(&file)
            .env("COIL_MAX_WORKER_THREADS", "1")
            .output()
            .expect("run coil");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{engine:?}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED, "{engine:?}: {stderr}");
        assert!(stderr.contains("one boom"), "{engine:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `coil test` `-j 1` checks a `main` case's output after the threads it
/// left are joined, as `coil FILE` does (#3418).
#[test]
fn a_main_case_joins_its_threads_before_the_output_check() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let coil = std::path::PathBuf::from(&bin);
    let release = coil.parent().and_then(std::path::Path::file_name).is_some_and(|d| d == "release");
    let status = Command::new("cargo")
        .args(["build", "-q", "-p", "coil-test"])
        .args(if release { &["--release"][..] } else { &[] })
        .status()
        .expect("spawn cargo build -p coil-test");
    assert!(status.success());
    let dir = std::env::temp_dir().join(format!("coil_thread_main_case_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main_case_join.coil");
    std::fs::write(&file, include_str!("thread_main_case_join.coil.in")).unwrap();
    for engine in ["native", "wasm"] {
        let out = Command::new(&bin)
            .args(["test", "-j", "1", "--engine", engine])
            .arg(&file)
            .env("COIL_MAX_WORKER_THREADS", "1")
            .output()
            .expect("run coil test");
        let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{engine}: {all}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A join that waits close to the end of the stack runs the queued thread
/// elsewhere: recursion past the end still panics with `stack overflow`
/// instead of crashing the process (#3546). It crashed in about a third of
/// the runs, so the program runs several times.
#[test]
fn a_join_near_the_end_of_the_stack_panics_with_stack_overflow() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_thread_join_deep_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("join_deep.coil");
    std::fs::write(&file, include_str!("thread_join_near_stack_end.coil.in")).unwrap();
    for run in 0..8 {
        let out = Command::new(&bin)
            .arg(&file)
            .env("COIL_MAX_WORKER_THREADS", "1")
            .output()
            .expect("run coil");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "run {run}: {:?} {stderr}", out.status);
        assert!(stderr.contains("panic: stack overflow: recursion exceeds the stack limit"), "run {run}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
