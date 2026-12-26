//! `signal::on` handlers in a real process: a handler's `Action` stops the
//! program, every running function's `defer`s run, and the process ends with
//! the exit code or by the signal itself (docs/internals/signals.md). Each
//! case starts `coil`, waits for the program's `ready` line, signals it and
//! checks what it printed and how it ended. Each program also runs
//! packaged with the runtime written in Coil (`--runtime coil`), which must
//! behave the same.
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

/// How a program runs: `coil run`, or packaged with the Coil runtime.
#[derive(Clone, Copy, Debug, PartialEq)]
enum On {
    Run,
    Packaged,
}

const ALL: &[On] = &[On::Run, On::Packaged];

/// Run `src`; once it printed `ready`, send it each of `signals` in turn
/// (by name, `pause` apart). Its whole stdout after `ready` and how it ended.
fn run(on: On, dir: &Path, src: &str, signals: &[&str], pause: Duration) -> (String, ExitStatus) {
    let path = dir.join("main.coil");
    std::fs::write(&path, src).unwrap();
    if on == On::Run {
        return signalled(coil().arg("--allow-exec").arg(&path), signals, pause);
    }
    let app = dir.join("app");
    let mut cmd = Command::new(bin());
    cmd.arg("package").arg(&path).args(["--allow-exec", "--runtime", "coil", "-o"]).arg(&app);
    let out = with_roots(&mut cmd).output().expect("coil package");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    signalled(&mut Command::new(&app), signals, pause)
}

fn with_roots(cmd: &mut Command) -> &mut Command {
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd
}

fn coil() -> Command {
    let mut cmd = Command::new(bin());
    with_roots(&mut cmd);
    cmd
}

/// Start `cmd` and signal it as [`run`] says.
fn signalled(cmd: &mut Command, signals: &[&str], pause: Duration) -> (String, ExitStatus) {
    // stdin stays an open pipe nobody writes: a read of it blocks.
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("coil run");
    let _stdin = child.stdin.take();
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
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["INT"], Duration::ZERO);
        assert_eq!(out, "main defer\n", "{on:?}");
        assert_eq!(status.signal(), Some(SIGINT), "{on:?}: {status:?}");
    }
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
    // Ready once every defer is armed: a signal before this would skip
    // the inner one.
    let _ = println("ready");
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
    work();
    let _ = println("not reached");
}
"#;
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["TERM"], Duration::ZERO);
        assert_eq!(out, "inner defer\nouter defer\n", "{on:?}");
        assert_eq!(status.code(), Some(7), "{on:?}: {status:?}");
    }
}

#[test]
fn the_mir_interpreter_unwinds_loops_and_calls_on_a_stop() {
    let dir = scratch("mir");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;

fn step(int x) -> int {
    return x + 1;
}

fn spin() {
    defer {
        let _ = println("spin defer");
    }
    // Ready once every defer is armed (see above).
    let _ = println("ready");
    let i = 0;
    while i >= 0 {
        i += 1;
    }
}

fn work() {
    defer {
        let _ = println("work defer");
    }
    let i = 0;
    while i < 3 {
        i = step(i);
    }
    spin();
}

fn main() {
    let h = signal::on(Signal::Terminate, fn (Signal s) => Action::Exit(7));
    defer {
        let _ = println("outer defer");
    }
    work();
    let _ = println("not reached");
}
"#;
    let path = dir.join("main.coil");
    std::fs::write(&path, src).unwrap();
    let (out, status) = signalled(coil().arg("--mir").arg(&path), &["TERM"], Duration::ZERO);
    assert_eq!(out, "spin defer\nwork defer\nouter defer\n");
    assert_eq!(status.code(), Some(7), "{status:?}");
}

#[test]
fn a_stop_wakes_a_sleep_and_reaches_other_threads() {
    let dir = scratch("threads");
    let src = r#"use signal::{Signal, Action};
use io::sync::{print, println};
use clock::sleep_ms;
use thread::spawn;

// Both defers can run at once. Keep each short line in one pipe write
// because println writes its newline separately.
fn busy() -> int {
    defer {
        let _ = print("worker defer\n");
    }
    // Let the harness send SIGINT only once both defers are armed.
    let _ = println("ready");
    let i = 0;
    while i >= 0 {
        i += 1;
    }
    return i;
}

fn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(4));
    defer {
        let _ = print("main defer\n");
    }
    let t = spawn(busy)?;
    sleep_ms(60000);
    let _ = println("slept");
}
"#;
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["INT"], Duration::ZERO);
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort_unstable();
        assert_eq!(lines, ["main defer", "worker defer"], "{on:?}");
        assert_eq!(status.code(), Some(4), "{on:?}: {status:?}");
    }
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
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["USR1", "USR1", "INT"], Duration::from_millis(300));
        assert_eq!(out, "got Signal::User1\ngot Signal::User1\nbye\n", "{on:?}");
        assert_eq!(status.code(), Some(0), "{on:?}: {status:?}");
    }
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
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["INT", "INT"], Duration::from_millis(500));
        assert_eq!(out, "slow defer\n", "{on:?}");
        assert_eq!(status.signal(), Some(SIGINT), "{on:?}: {status:?}");
    }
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
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &[], Duration::ZERO);
        assert_eq!(out, "forbidden\ntrue\n", "{on:?}");
        assert!(status.success(), "{on:?}: {status:?}");
    }
}

/// Each program blocks in one wait that only a stop can end: a read of
/// stdin, a channel `recv`, `Child::wait`, and sleeping tasks in a scope.
#[test]
fn a_stop_wakes_reads_receives_child_waits_and_tasks() {
    let dir = scratch("waits");
    let head = "use signal::{Signal, Action};\nuse io::sync::println;\n";
    let cases = [
        (
            "use io::{stdin};\nuse io::sync::{read_line};\n\nfn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(5));
    defer {
        let _ = println(\"defer\");
    }
    let _ = println(\"ready\");
    let l = read_line(stdin());
    let _ = println(\"returned\");
}
",
            "INT",
            5,
        ),
        (
            "use thread::{channel, recv};\n\nfn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(6));
    defer {
        let _ = println(\"defer\");
    }
    let (tx, rx) = channel()?;
    let _ = println(\"ready\");
    let v: int = recv(rx)?;
    let _ = println(\"returned\");
}
",
            "INT",
            6,
        ),
        (
            "use process::{Command, Stdio};\n\nfn main() {
    let h = signal::on(Signal::Terminate, fn (Signal s) => Action::Exit(8));
    defer {
        let _ = println(\"defer\");
    }
    let c = Command::new(\"sleep\");
    c.arg(\"30\");
    // Not this test's pipe: the child outlives the program.
    c.stdout(Stdio::Null);
    let child = c.spawn()?;
    let _ = println(\"ready\");
    let code = child.wait();
    let _ = println(\"returned\");
}
",
            "TERM",
            8,
        ),
        (
            "use task::{scope, Scope};\nuse clock::sleep_ms;\n\nfn main() {
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(9));
    let r = scope(fn (Scope s) {
        let _ = s.spawn(fn () {
            defer {
                let _ = println(\"defer\");
            }
            // The task starts only once the scope's body waits (#3694).
            let _ = println(\"ready\");
            sleep_ms(30000);
            1
        });
        sleep_ms(30000);
        0
    });
    let _ = println(\"returned\");
}
",
            "INT",
            9,
        ),
    ];
    for (on, (body, sig, code)) in ALL.iter().flat_map(|&on| cases.map(|case| (on, case))) {
        let (out, status) = run(on, &dir, &format!("{head}{body}"), &[sig], Duration::ZERO);
        assert_eq!(out, "defer\n", "{on:?}: {body}");
        assert_eq!(status.code(), Some(code), "{on:?}: {body}: {status:?}");
    }
}

/// Whether process `pid` exists (`kill -0`). A zombie counts: the test
/// waits for its parent, `coil`, to be gone first, and init reaps it.
fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// `stop_with_parent` children are ended when the program ends, whether
/// `main` returns or a handler stops it; others go on running.
#[test]
fn stop_with_parent_children_end_with_the_program() {
    let dir = scratch("tied");
    let cases = [("", &[][..]), ("    sleep_ms(30000);\n", &["INT"][..])];
    for (on, (wait, signals)) in ALL.iter().flat_map(|&on| cases.map(|case| (on, case))) {
        let src = format!(
            r#"use signal::{{Signal, Action}};
use io::sync::println;
use process::{{Command, Stdio}};
use clock::sleep_ms;
use string::format;

fn start(bool tied) -> int {{
    let c = Command::new("sleep");
    c.arg("30");
    c.stdout(Stdio::Null);
    c.stop_with_parent(tied);
    return match c.spawn() {{
        Result::Ok(child) => child.pid(),
        Result::Err(_) => -1,
    }};
}}

fn main() {{
    let h = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(0));
    let tied = start(true);
    let free = start(false);
    let _ = println("ready");
    let _ = println(format("%i %i", tied, free));
{wait}}}
"#
        );
        let (out, status) = run(on, &dir, &src, signals, Duration::ZERO);
        assert!(status.success(), "{on:?}: {status:?}");
        let pids: Vec<&str> = out.split_whitespace().collect();
        let [tied, free] = pids[..] else { panic!("{out:?}") };
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(tied) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let (tied_alive, free_alive) = (alive(tied), alive(free));
        let _ = Command::new("kill").args([free]).status();
        assert!(!tied_alive, "{on:?}: a stop_with_parent child outlived the program");
        assert!(free_alive, "{on:?}: a child without stop_with_parent was ended");
    }
}

/// `ignore` makes the OS discard a signal; `reset` gives it its default
/// action back, which ends the program by the signal.
#[test]
fn ignore_discards_a_signal_and_reset_restores_its_default() {
    let dir = scratch("ignore_reset");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;
use clock::sleep_ms;

fn main() {
    let _ = signal::on(Signal::Interrupt, fn (Signal s) => Action::Exit(3));
    signal::ignore(Signal::Interrupt)?;
    let _ = println("ready");
    sleep_ms(600);
    let _ = println("still running");
    signal::reset(Signal::Interrupt)?;
    sleep_ms(30000);
    let _ = println("not reached");
}
"#;
    // The first INT lands while it is ignored, the second after the reset.
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["INT", "INT"], Duration::from_millis(1200));
        assert_eq!(out, "still running\n", "{on:?}");
        assert_eq!(status.signal(), Some(SIGINT), "{on:?}: {status:?}");
    }
}

/// `on_each` registers one handler for several signals; `exit_code` is the
/// status a shell reports.
#[test]
fn on_each_handles_every_listed_signal() {
    let dir = scratch("on_each");
    let src = r#"use signal::{Signal, Action};
use io::sync::println;
use clock::sleep_ms;
use string::format;

fn main() {
    let hs = signal::on_each(
        [Signal::Interrupt, Signal::Terminate],
        fn (Signal s) => Action::Exit(s.exit_code() - 100),
    )?;
    let refused = match signal::on_each([Signal::Hangup, Signal::Other(9)], fn (Signal s) => Action::Continue) {
        Result::Ok(_) => "registered",
        Result::Err(e) => format("%v", e),
    };
    let info = format("%i %v %i", hs.len(), refused, Signal::Interrupt.exit_code());
    defer use (info) {
        let _ = println(info);
    }
    let _ = println("ready");
    sleep_ms(30000);
}
"#;
    for &on in ALL {
        let (out, status) = run(on, &dir, src, &["TERM"], Duration::ZERO);
        assert_eq!(out, "2 SignalError::Forbidden 130\n", "{on:?}");
        assert_eq!(status.code(), Some(128 + 15 - 100), "{on:?}: {status:?}");
    }
}
