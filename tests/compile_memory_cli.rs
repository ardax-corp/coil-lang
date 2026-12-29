//! What compiling a large function takes in memory (#3619).
#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};

/// The most memory, in MB, that packaging `source` held.
fn peak_mb(name: &str, source: &str) -> i64 {
    let dir = std::env::temp_dir().join(format!("coil-compile-memory-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("app.coil");
    std::fs::write(&file, source).expect("write source");
    #[expect(clippy::zombie_processes, reason = "`wait4` waits, for the child's use of memory")]
    let child = Command::new(env!("CARGO_BIN_EXE_coil"))
        .args(["package", "--no-build-cache", "-O", "0", "-o"])
        .arg(dir.join("app"))
        .arg(&file)
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn coil package");
    let mut status = 0;
    // SAFETY: `wait4` fills both, and the child is ours to wait for: `Child`
    // is not used after it.
    let used = unsafe {
        let mut used: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::wait4(child.id() as i32, &mut status, 0, &mut used), child.id() as i32);
        used
    };
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status, 0, "{name}: coil package failed");
    used.ru_maxrss / 1024
}

/// Each vector adds variables and blocks. An array of every block for every
/// variable took 100 MB for 100 vectors, 1 GB for 600.
#[test]
fn memory_does_not_grow_with_variables_times_blocks() {
    let program = |vectors: usize| {
        let body: String = (0..vectors).map(|i| format!("    let v{i}: Vec<int> = [{i}];\n    t += v{i}.len();\n")).collect();
        format!("fn main() {{\n    let t = 0;\n{body}    if t == 1 {{ panic(\"no\"); }}\n}}\n")
    };
    let small = peak_mb("small", &program(10));
    let large = peak_mb("large", &program(600));
    assert!(large - small < 400, "600 vectors took {large} MB, 10 took {small} MB");
}
