//! The public spawn/join contract on one worker through `coil FILE`, on
//! native code and on the MIR interpreter (`tests/thread_one_worker.coil.in`).
//! A `coil test` case can't hold the last line: the harness checks a case's
//! output when `main` returns, before the threads it left are joined.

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
    for engine in [&[][..], &["--mir"][..]] {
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
