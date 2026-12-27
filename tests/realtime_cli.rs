//! `#[realtime]` (machine/src/realtime.rs): from a function's second call on
//! a thread, the runtime reports on stderr, once per function and kind,
//! what a call did that a realtime function should not (allocate, free,
//! grow an array, block). A function that does none of it says nothing.
//! Both engines watch the same way.

use std::process::Command;

const SRC: &str = r#"
use thread::Atomic;
use clock::sleep_ms;

static let hits: Atomic = Atomic::new(0);

class Voice {
    pub gain: float,
}

#[realtime]
fn quiet(int n) -> int {
    let i = 0;
    let s = 0;
    while i < n {
        s += i;
        i += 1;
    }
    let _ = hits.add(1);
    return s;
}

#[realtime]
fn noisy(int n) -> int {
    let v: Vec<Voice> = [];
    let i = 0;
    while i < n {
        v.push(new Voice(0.5));
        i += 1;
    }
    return v.len();
}

#[realtime]
fn sleepy() {
    sleep_ms(0);
}

fn main() {
    sleepy();
    sleepy();
    let k = 0;
    let total = 0;
    while k < 4 {
        total += quiet(1000) + noisy(5);
        k += 1;
    }
    if total != 4 * (499500 + 5) || hits.load() != 4 {
        panic "a realtime function's result changed";
    }
}
"#;

fn run(engine: &[&str]) -> (bool, String) {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_realtime_{}_{}", std::process::id(), engine.len()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("realtime.coil");
    std::fs::write(&file, SRC).unwrap();
    let out = Command::new(&bin).args(engine).arg(&file).output().expect("run coil");
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn realtime_reports_what_a_call_should_not_do() {
    for engine in [&[][..], &["--engine", "wasm"][..]] {
        let (ok, stderr) = run(engine);
        assert!(ok, "{engine:?}: {stderr}");
        let lines: Vec<&str> = stderr.lines().filter(|l| l.contains("realtime fn")).collect();
        assert_eq!(lines.len(), 2, "{engine:?}: a report per function, once: {stderr}");
        assert!(lines.iter().any(|l| l.contains("`sleepy` made 1 host call that may block or do IO (first: `clock_sleep_ms`)")), "{engine:?}: {stderr}");
        let line = lines.iter().find(|l| l.contains("`noisy`")).expect("noisy's report");
        assert!(line.contains("`noisy` allocated 6 objects"), "{engine:?}: {line}");
        assert!(line.contains("freed 6 objects"), "{engine:?}: {line}");
        assert!(line.contains("grew array storage"), "{engine:?}: {line}");
        assert!(!stderr.contains("`quiet`"), "{engine:?}: a loop and an atomic are fine: {stderr}");
    }
}
