//! Cranelift's stack maps, a diagnostic (`machine::stack_maps`,
//! `COIL_STACK_MAPS`): under the tracing collector the JIT's maps find
//! every frame of a deep recursion, name only slots that hold references,
//! and leave the program's output as it is without them.

use std::process::{Command, Output};

const PROGRAM: &str = r#"use gc::collect;
use io::sync::println;
use string::format;

class Cell {
    pub n: int,
    pub label: string,
}

#[inline(never)]
fn churn(int k) -> int {
    let total = 0;
    let i = 0;
    while i < k {
        let c = new Cell(i, format("x%i", i));
        total = total + c.n;
        i = i + 1;
    }
    collect();
    return total;
}

#[inline(never)]
fn deep(int d) -> int {
    let mine = new Cell(d, format("cell %i", d));
    if d == 0 {
        return churn(200) - 19900 + mine.n;
    }
    let below = deep(d - 1);
    let again = churn(50) - 1225;
    return below + mine.n + mine.label.len() + again;
}

fn main() {
    let _ = println(format("%i", deep(20)));
}
"#;

fn run(dir: &std::path::Path, maps: &str) -> Output {
    let program = dir.join("main.coil");
    std::fs::write(&program, PROGRAM).unwrap();
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let mut cmd = Command::new(bin);
    // Folded at compile time, `main` would collect nothing.
    cmd.arg(&program).args(["--memory", "gc", "--fold-calls", "off", "--no-build-cache"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.env("COIL_ROOT_PARITY", "report").env("COIL_STACK_MAPS", maps);
    cmd.output().expect("spawn coil")
}

#[test]
fn stack_maps_name_the_references_frames_hold() {
    let tmp = std::env::temp_dir().join(format!("coil_stack_maps_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for maps in ["0", "1"] {
        let out = run(&tmp, maps);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "COIL_STACK_MAPS={maps}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "341\n", "COIL_STACK_MAPS={maps}: {stderr}");
        let lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("coil roots: gc stack-maps ")).collect();
        if maps == "0" || !cfg!(target_arch = "x86_64") {
            assert!(lines.is_empty(), "COIL_STACK_MAPS={maps}: {lines:#?}");
            continue;
        }
        assert!(lines.len() >= 20, "a report at each collection: {stderr}");
        let frames = |l: &str| l.split_whitespace().find_map(|f| f.strip_prefix("frames=")).and_then(|n| n.parse::<usize>().ok()).unwrap();
        assert!(lines.iter().any(|l| frames(l) >= 20), "the deepest collection walks every frame of `deep`: {lines:#?}");
        assert!(lines.iter().all(|l| l.ends_with(" misnamed=0")), "{lines:#?}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
