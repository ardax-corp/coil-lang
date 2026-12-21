//! `coil package --runtime coil`: the executable carries the runtime written
//! in Coil (`compiler/src/prelude/rt.coil`) and no Rust runtime. Each program
//! here must behave as it does on the ordinary runtime.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Output};

fn run_with(name: &str, source: &str) -> Output {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_runtime_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file: PathBuf = dir.join("app.coil");
    std::fs::write(&file, source).unwrap();
    let mut cmd = Command::new(bin);
    cmd.arg("package").arg(&file).args(["--runtime", "coil", "-o"]).arg(dir.join("app"));
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.output().expect("spawn coil package");
    assert!(out.status.success(), "package {name}: {}", String::from_utf8_lossy(&out.stderr));
    let run = Command::new(dir.join("app")).output().expect("run the packaged program");
    let _ = std::fs::remove_dir_all(&dir);
    run
}

fn stdout(run: &Output) -> String {
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// Spawn and join, a panic in a task, cancel with a `defer`, timers,
/// `timeout`, channels and `shield`.
#[test]
fn tasks_run_on_the_coil_scheduler() {
    let run = run_with("tasks", TASKS);
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(stdout(&run), TASKS_OUT);
}

/// Module values folded at compile time come back from the constant pool.
#[test]
fn startup_values_are_restored() {
    let run = run_with("startup", STARTUP);
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(stdout(&run), "three\n42\n");
}

#[test]
fn a_panic_runs_the_pending_defers() {
    let run = run_with("defer", DEFER);
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(stdout(&run), "x\ndefer ran\n");
    assert!(String::from_utf8_lossy(&run.stderr).contains("index out of bounds"), "{}", String::from_utf8_lossy(&run.stderr));
}

const STARTUP: &str = r#"use io::sync::println;
use string::format;

const NAMES = ["one", "two", "three"];
const NUMBERS = [40, 2];

fn main() {
    println(NAMES[2]);
    println(format("%i", NUMBERS[0] + NUMBERS[1]));
}
"#;

const DEFER: &str = r#"use io::sync::println;

fn f() {
    defer {
        println("defer ran");
    }
    let v = [1, 2];
    let j = 4;
    println("x");
    let _ = v[j];
}

fn main() {
    f();
}
"#;

const TASKS: &str = r#"use io::sync::println;
use string::format;
use task::{scope, Scope, TaskError, sleep, yield_now, timeout, shield, channel, Channel};

fn work(int n) -> int {
    let i = 0;
    let acc = 0;
    while i < n {
        acc = acc + i;
        yield_now();
        i = i + 1;
    }
    return acc;
}

fn main() {
    let r = scope(fn (Scope s) {
        let a = s.spawn(fn () => work(10));
        let b = s.spawn(fn () => work(20));
        return a.join().unwrap_or(0) + b.join().unwrap_or(0);
    });
    println(format("sum %i", r.unwrap_or(-1)));
    // interleaving
    let r2 = scope(fn (Scope s) {
        let x = s.spawn(fn () {
            println("x1");
            yield_now();
            println("x2");
            return 1;
        });
        let y = s.spawn(fn () {
            println("y1");
            yield_now();
            println("y2");
            return 2;
        });
        return x.join().unwrap_or(0) * 10 + y.join().unwrap_or(0);
    });
    println(format("r2 %i", r2.unwrap_or(-1)));
    // panic in a task
    let r3 = scope(fn (Scope s) {
        let p = s.spawn(fn () {
            panic "boom";
            return 1;
        });
        return match p.join() {
            Result::Ok(v) => v,
            Result::Err(TaskError::Panicked(m)) => {
                println(format("joined panic: %s", m));
                -1
            },
            default => -2,
        };
    });
    match r3 {
        Result::Ok(v) => println(format("r3 ok %i", v)),
        Result::Err(TaskError::Panicked(m)) => println(format("r3 panicked %s", m)),
        default => println("r3 other"),
    }
    // cancel
    let r4 = scope(fn (Scope s) {
        let t = s.spawn(fn () {
            defer {
                println("deferred in cancelled");
            }
            sleep(1000);
            return 5;
        });
        yield_now();
        t.cancel();
        return match t.join() {
            Result::Err(TaskError::Cancelled) => 1,
            default => 0,
        };
    });
    println(format("r4 %i", r4.unwrap_or(-1)));
    // sleep ordering
    let r5 = scope(fn (Scope s) {
        let a = s.spawn(fn () {
            sleep(30);
            println("slept 30");
            return 0;
        });
        let b = s.spawn(fn () {
            sleep(10);
            println("slept 10");
            return 0;
        });
        return 0;
    });
    println("r5 done");
    // timeout
    let r6 = timeout(20, fn () {
        sleep(500);
        return 1;
    });
    match r6 {
        Result::Err(TaskError::TimedOut) => println("timed out"),
        default => println("no timeout"),
    }
    // channel
    let r7 = scope(fn (Scope s) {
        let ch: Channel<int> = channel(2);
        let p = s.spawn(fn () use (ch) {
            let i = 0;
            while i < 5 {
                let _ = ch.send(i);
                i = i + 1;
            }
            return 0;
        });
        let total = 0;
        let k = 0;
        while k < 5 {
            total = total + ch.recv().unwrap_or(0);
            k = k + 1;
        }
        return total;
    });
    println(format("r7 %i", r7.unwrap_or(-1)));
    // index panic message
    let r8 = scope(fn (Scope s) {
        let t = s.spawn(fn () {
            let v = [1, 2, 3];
            let j = 5;
            return v[j];
        });
        return 0;
    });
    match r8 {
        Result::Err(TaskError::Panicked(m)) => println(format("r8 %s", m)),
        default => println("r8 other"),
    }
    let r9 = shield(fn () => 9);
    println(format("r9 %i", r9));
}
"#;

const TASKS_OUT: &str = "\
sum 235\n\
x1\n\
y1\n\
x2\n\
y2\n\
r2 12\n\
joined panic: boom\n\
r3 panicked boom\n\
deferred in cancelled\n\
r4 1\n\
slept 10\n\
slept 30\n\
r5 done\n\
timed out\n\
r7 10\n\
r8 index out of bounds\n\
r9 9\n";
