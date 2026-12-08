//! `signal::on` handlers in a real process: a handler's `Action` stops the
//! program, every running function's `defer`s run, and the process ends with
//! the exit code or by the signal itself (docs/internals/signals.md). Each
//! case starts `coil`, waits for the program's `ready` line, signals it and
//! checks what it printed and how it ended.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// `SIGINT`, the same number on every Unix.
const SIGINT: i32 = 2;

fn bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil_signal_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `src`; once it printed `ready`, send it each of `signals` in turn
/// (by name, `pause` apart). Its whole stdout after `ready` and how it ended.
fn run(dir: &Path, src: &str, signals: &[&str], pause: Duration) -> (String, ExitStatus) {
    let path = dir.join("main.coil");
    std::fs::write(&path, src).unwrap();
    let mut cmd = Command::new(bin());
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let mut child = cmd.arg(&path).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("coil run");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    assert_eq!(first.trim(), "ready", "the program did not start");
    for &sig in signals {
        let sent = Command::new("kill").args(["-s", sig, &child.id().to_string()]).status().expect("kill");
        assert!(sent.success());
        std::thread::sleep(pause);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the program did not stop");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    (rest, status)
}

#[test]
fn default_runs_defers_then_ends_by_the_signal() {
    let dir = scratch("default");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;

fn step(int x) -> int {
    return x + 1;
}

fn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Default);
    defer {
        let _ = println("main defer");
    }
    let _ = println("ready");
    let i = 0;
    while i >= 0 {
        i = step(i);
    }
}
"#;
    let (out, status) = run(&dir, src, &["INT"], Duration::ZERO);
    assert_eq!(out, "main defer\n");
    assert_eq!(status.signal(), Some(SIGINT), "{status:?}");
}

#[test]
fn exit_unwinds_nested_calls_and_loops_without_calls() {
    let dir = scratch("exit");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;

fn work() {
    defer {
        let _ = println("inner defer");
    }
    let i = 0;
    while i >= 0 {
        i += 1;
    }
}

fn main() {
    let h = signal::on(Signal::Terminate, fn (Signal s) => Action::Exit(7));
    defer {
        let _ = println("outer defer");
    }
    let _ = println("ready");
    work();
    let _ = println("not reached");
}
"#;
    let (out, status) = run(&dir, src, &["TERM"], Duration::ZERO);
    assert_eq!(out, "inner defer\nouter defer\n");
    assert_eq!(status.code(), Some(7), "{status:?}");
}

#[test]
fn a_stop_wakes_a_sleep_and_reaches_other_threads() {
    let dir = scratch("threads");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;
use clock::sleep_ms;
use thread::{spawn, join};

fn busy() -> int {
    defer {
        let _ = println("worker defer");
    }
    let i = 0;
    while i >= 0 {
        i += 1;
    }
    return i;
}

fn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(4));
    defer {
        let _ = println("main defer");
    }
    let t = spawn(busy);
    let _ = println("ready");
    sleep_ms(60000);
    let _ = println("slept");
}
"#;
    let (out, status) = run(&dir, src, &["INT"], Duration::ZERO);
    let mut lines: Vec<&str> = out.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["main defer", "worker defer"]);
    assert_eq!(status.code(), Some(4), "{status:?}");
}

#[test]
fn continue_keeps_running_and_handlers_see_the_signal() {
    let dir = scratch("continue");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;

fn on_user(Signal s) -> Action {
    let _ = println("got " + s.show());
    return Action::Continue;
}

fn main() {
    let a = signal::on(Signal::User1, on_user);
    let b = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(0));
    defer {
        let _ = println("bye");
    }
    let _ = println("ready");
    let i = 0;
    while i >= 0 {
        i += 1;
    }
}
"#;
    let (out, status) = run(&dir, src, &["USR1", "USR1", "INT"], Duration::from_millis(300));
    assert_eq!(out, "got Signal::User1\ngot Signal::User1\nbye\n");
    assert_eq!(status.code(), Some(0), "{status:?}");
}

#[test]
fn a_second_signal_while_unwinding_ends_the_process() {
    let dir = scratch("second");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;

fn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(3));
    defer {
        let _ = println("slow defer");
        let i = 0;
        while i >= 0 {
            i += 1;
        }
    }
    let _ = println("ready");
    let i = 0;
    while i >= 0 {
        i += 1;
    }
}
"#;
    let (out, status) = run(&dir, src, &["INT", "INT"], Duration::from_millis(500));
    assert_eq!(out, "slow defer\n");
    assert_eq!(status.signal(), Some(SIGINT), "{status:?}");
}

#[test]
fn signals_that_cannot_be_handled_are_refused() {
    let dir = scratch("refused");
    let src = r#"use signal::{Signal, SignalError};
use io::sync::println;

fn main() {
    let kill = match signal::on(Signal::Other(9), fn (Signal s) => signal::Action::Continue) {
        Result::Err(SignalError::Forbidden) => "forbidden",
        default => "accepted",
    };
    let _ = println("ready");
    let _ = println(kill);
    if Signal::Interrupt.number() == 2 {
        let _ = println("true");
    }
}
"#;
    let (out, status) = run(&dir, src, &[], Duration::ZERO);
    assert_eq!(out, "forbidden\ntrue\n");
    assert!(status.success(), "{status:?}");
}
