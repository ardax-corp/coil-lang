//! `coil package --target wasm32-wasip1`: one standalone
//! module on the runtime written in Coil, with no
//! interpreter in it (docs/internals/wasm.md, "On the runtime written in
//! Coil"). Each program runs under Node's WASI as it runs natively; what
//! the module cannot have stops the package.
//!
//! Node runs the modules: `COIL_TEST_NODE`, else `node` on `PATH`. Without
//! one the tests say so and pass.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn coil() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Node, if it can run a WASI module here.
fn node() -> Option<String> {
    let node = std::env::var("COIL_TEST_NODE").unwrap_or_else(|_| "node".to_string());
    let ok = Command::new(&node).arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("note: no Node to run wasm modules with (set COIL_TEST_NODE); skipped");
    }
    ok.then_some(node)
}

fn roots(cmd: &mut Command) -> &mut Command {
    cmd.args(["--root"]).arg(root().join("examples/src"));
    for r in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(r);
    }
    cmd.arg("-A")
}

/// A fresh directory for `name`.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil_rt_wasm_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `coil package` of `file` as a module on the runtime written in Coil.
fn package(file: &Path, out: &Path) -> Output {
    package_with(file, out, &[])
}

/// [`package`] with more flags.
fn package_with(file: &Path, out: &Path, flags: &[&str]) -> Output {
    let mut cmd = Command::new(coil());
    cmd.arg("package").arg(file).args(["--target", "wasm32-wasip1", "--runtime", "coil", "-o"]).arg(out).args(flags);
    roots(&mut cmd).output().expect("spawn coil package")
}

/// Run `module` under Node's WASI in `dir`.
fn run_module(node: &str, module: &Path, dir: &Path) -> Output {
    Command::new(node)
        .args(["--no-warnings", "--no-turbo-fast-api-calls"])
        .arg(root().join("scripts/wasi_coil.mjs"))
        .arg(module)
        .current_dir(dir)
        .output()
        .expect("run node")
}

/// Run `file` with `coil` itself, in `dir`.
fn run_native(file: &Path, dir: &Path) -> Output {
    let mut cmd = Command::new(coil());
    roots(&mut cmd).arg(file).current_dir(dir).output().expect("run coil")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The module names a module imports from.
fn import_modules(wasm: &[u8]) -> Vec<String> {
    fn leb(b: &[u8], at: &mut usize) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = b[*at];
            *at += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    fn name(b: &[u8], at: &mut usize) -> String {
        let n = leb(b, at) as usize;
        let s = String::from_utf8_lossy(&b[*at..*at + n]).into_owned();
        *at += n;
        s
    }
    let mut at = 8;
    let mut out = Vec::new();
    while at < wasm.len() {
        let id = wasm[at];
        at += 1;
        let size = leb(wasm, &mut at) as usize;
        let end = at + size;
        if id == 2 {
            let mut p = at;
            for _ in 0..leb(wasm, &mut p) {
                out.push(name(wasm, &mut p));
                let _field = name(wasm, &mut p);
                match wasm[p] {
                    0 => {
                        p += 1;
                        leb(wasm, &mut p);
                    }
                    kind => panic!("an import of kind {kind}"),
                }
            }
        }
        at = end;
    }
    out
}

/// Examples across the language: calls, strings and formatting, vectors,
/// maps, classes, enums, `Option` and `Result`, `defer`, panics (status
/// and message), files under the preopened directory, generators (sends,
/// `yield from`, a loop that leaves one early), and threads, which run where
/// they are waited for. Each prints and exits as it does under `coil`, and
/// the module imports WASI alone.
#[test]
fn examples_run_as_they_do_natively() {
    let Some(node) = node() else { return };
    let examples = [
        "fizbuz", "vec", "tree", "collections_map", "dict", "string_fmt", "format_literal", "option", "result", "raise_try", "classes", "generic_enum", "generic_class",
        "lambda", "defer", "panic", "panic_loc", "io_file", "io_text", "matrix_mask", "simd",
        "coro_gen", "coro_send", "coro_yield_from", "for_in_coro", "generator_steps", "thread_join", "thread_channel", "thread_mutex", "thread_reply",
    ];
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(name) = examples.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let file = root().join(format!("examples/{name}.coil"));
                    let dir = scratch(name);
                    let module = dir.join("app.wasm");
                    let made = package(&file, &module);
                    assert!(made.status.success(), "package {name}: {}", text(&made.stderr));
                    let bytes = std::fs::read(&module).unwrap();
                    assert!(import_modules(&bytes).iter().all(|m| m == "wasi_snapshot_preview1"), "{name} imports {:?}", import_modules(&bytes));
                    let want = run_native(&file, &dir);
                    let got = run_module(&node, &module, &dir);
                    assert_eq!(text(&got.stdout), text(&want.stdout), "{name}: {}", text(&got.stderr));
                    assert_eq!(got.status.code(), want.status.code(), "{name}: {}", text(&got.stderr));
                    if !want.status.success() {
                        // The message; the file's path is as each was given it.
                        let first = |o: &Output| text(&o.stderr).lines().next().unwrap_or_default().split(" at ").next().unwrap_or_default().to_string();
                        assert_eq!(first(&got), first(&want), "{name}");
                    }
                    let _ = std::fs::remove_dir_all(&dir);
                }
            });
        }
    });
}

/// The arguments, the environment and the exit status.
#[test]
fn arguments_environment_and_status() {
    let Some(node) = node() else { return };
    let dir = scratch("args");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use env::{args, exit, var};\nuse io::sync::print;\nuse string::format;\n\nfn main() {\n    let a = match args() {\n        Result::Ok(v) => v,\n        Result::Err(_) => Vec::new(),\n    };\n    let v = match var(\"COIL_WASM_TEST\") {\n        Result::Ok(v) => v,\n        Result::Err(_) => \"none\",\n    };\n    let _ = print(format(\"%i %s %s\\n\", a.len(), a[a.len() - 1], v));\n    exit(7);\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let run = Command::new(&node).args(["--no-warnings", "--no-turbo-fast-api-calls"]).arg(root().join("scripts/wasi_coil.mjs")).arg(&module).args(["one", "two words"]).env("COIL_WASM_TEST", "set").current_dir(&dir).output().unwrap();
    assert_eq!(text(&run.stdout), "3 two words set\n", "{}", text(&run.stderr));
    assert_eq!(run.status.code(), Some(7));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Rings no count frees are collected as the heap grows, as they are
/// natively: the module carries the cycle collector.
#[test]
fn cycles_are_collected() {
    let Some(node) = node() else { return };
    let dir = scratch("cycles");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use gc::heap_bytes;\nuse io::sync::print;\n\nshared class Ring {\n    pub payload: Vec<int>,\n    pub next: Option<Ring>,\n}\n\nfn ring(int i) {\n    let a = new Ring(Vec::from([i, i + 1, i + 2]), Option::None);\n    let b = new Ring(Vec::from([i]), Option::Some(a));\n    a.next = Option::Some(b);\n}\n\nfn main() {\n    let before = heap_bytes();\n    let i = 0;\n    while i < 200000 {\n        ring(i);\n        i += 1;\n    }\n    let _ = print(if heap_bytes() - before < 16000000 { \"bounded\\n\" } else { \"grew\\n\" });\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "bounded\n", "{}", text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tasks take turns as they do natively: a yield, a sleep and a join each
/// park the task's frames until the scheduler resumes them.
#[test]
fn tasks_take_turns() {
    let Some(node) = node() else { return };
    let dir = scratch("tasks");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use io::sync::print;\nuse string::format;\nuse task::{scope, Scope, TaskError};\n\nshared class Log {\n    pub items: Vec<int>,\n}\n\nfn ok_or(Result<int, TaskError> r, int fallback) -> int {\n    return match r {\n        Result::Ok(v) => v,\n        Result::Err(_) => fallback,\n    };\n}\n\nfn main() {\n    let log = new Log(Vec::new());\n    let r = scope(fn (Scope s) use (log) {\n        let a = s.spawn(fn () use (log) {\n            log.items.push(1);\n            task::yield_now();\n            log.items.push(3);\n            task::sleep(20);\n            log.items.push(5);\n            20\n        });\n        let b = s.spawn(fn () use (log) {\n            log.items.push(2);\n            task::yield_now();\n            log.items.push(4);\n            22\n        });\n        ok_or(a.join(), -100) + ok_or(b.join(), -100)\n    });\n    let _ = print(format(\"%i\", ok_or(r, -1)));\n    for x in log.items {\n        let _ = print(format(\" %i\", x));\n    }\n    let _ = print(\"\\n\");\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "42 1 2 3 4 5\n", "{}", text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A closed standard stream answers `AlreadyClosed` as it does natively,
/// here and in a job whose static is a copy of it (#3689).
#[test]
fn a_closed_stream_is_already_closed() {
    let Some(node) = node() else { return };
    let dir = scratch("closed");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use io::sync::println;\nuse io::{close, read, stdin, stdout, write, IoError, Stream};\nuse string::to_bytes;\nuse thread::{join, spawn};\n\nstatic let SHUT: Stream = stdout();\n\nfn kind<T>(Result<T, IoError> r) -> string {\n    return match r {\n        Result::Ok(_) => \"open\",\n        Result::Err(IoError::AlreadyClosed) => \"closed\",\n        Result::Err(_) => \"other\",\n    };\n}\n\nfn job() -> string {\n    return kind(write(SHUT, to_bytes(\"\")));\n}\n\nfn in_job() -> string {\n    return match spawn(job) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(s) => s,\n            Result::Err(_) => \"join failed\",\n        },\n        Result::Err(_) => \"spawn failed\",\n    };\n}\n\nfn main() {\n    let _ = println(in_job());\n    let _ = close(SHUT);\n    let _ = println(job());\n    let _ = println(in_job());\n    let from = stdin();\n    let _ = close(from);\n    let _ = println(kind(read(from, to_bytes(\"1234\"))));\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "open\nclosed\nclosed\nclosed\n", "{}", text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A thread `main` neither joins nor detaches still runs before the module
/// ends, as before a native program does.
#[test]
fn a_thread_nobody_joins_runs_at_the_end() {
    let Some(node) = node() else { return };
    let dir = scratch("late");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use io::sync::println;\nuse thread::spawn;\n\nfn late(int x) -> int {\n    let _ = println(\"late\");\n    return x;\n}\n\nfn main() {\n    let _ = spawn(late, 3)?;\n    let _ = println(\"done\");\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "done\nlate\n", "{}", text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Doubles' powers, the C library's `pow` in Coil: within one unit in the
/// last place of this machine's (whose algorithm it is, but for the fused
/// multiply it may use), and the special cases exactly.
#[test]
fn powers_of_floats() {
    let Some(node) = node() else { return };
    let dir = scratch("pow");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        r#"
use io::sync::print;
use prelude::num::{wrapping_add, wrapping_mul};
use string::format;

fn next(int s) -> int {
    return wrapping_add(wrapping_mul(s, 6364136223846793005), 1442695040888963407);
}

// 2^e, exactly.
fn two(int e) -> float {
    let x = 1.0;
    let i = 0;
    while i < e {
        x = x * 2.0;
        i += 1;
    }
    while i > e {
        x = x * 0.5;
        i -= 1;
    }
    return x;
}

// A double with an exponent from `lo` to `hi`.
fn pick(int r, int q, int lo, int hi) -> float {
    let m = (r >> 11) & 4503599627370495 | 4503599627370496;
    let e = lo + ((q >> 33) & 1048575) % (hi - lo + 1);
    let x = (m as float) * two(e - 52);
    if (q >> 20) & 7 == 0 {
        return -x;
    }
    return x;
}

#[inline(never)]
fn show(float x, float y) {
    let _ = print(format("%f %f %f\n", x, y, x ** y));
}

fn main() {
    let inf = two(1023) * 2.0;
    let nan = inf - inf;
    let most = two(970) * 9007199254740991.0;
    let edge = [
        0.0, -0.0, 1.0, -1.0, 2.0, -2.0, 0.5, -0.5, 3.0, -3.0, 1.5, -1.5, inf, -inf, nan, two(-1074), -two(-1074),
        two(-1022), two(-1023), most, -most, 9007199254740991.0, -9007199254740991.0, 9007199254740992.0,
        4503599627370497.5, 4503599627370497.0, 1.0000000000000002, 0.9999999999999999, two(63), two(64), two(-65),
        two(-66), 1023.0, 1024.0, -1022.0, -1074.0, -1075.0, -1074.5, 10.0, 0.1, 308.0, -323.0, -324.0,
    ];
    for x in edge {
        for y in edge {
            show(x, y);
        }
    }
    let s = 88172645463325252;
    let k = 0;
    while k < 6000 {
        let a = next(s);
        let b = next(a);
        let c = next(b);
        s = next(c);
        if k % 4 == 0 {
            show(pick(a, b, -1074, 1023), pick(c, s, -70, 66));
        } else if k % 4 == 1 {
            show(1.0 + pick(a, b, -40, -2), pick(c, s, 0, 45));
        } else if k % 4 == 2 {
            show(pick(a, b, -30, 30), pick(c, s, -10, 6));
        } else {
            // Results at both ends of the range.
            show(pick(a, b, 1, 40), pick(c, s, 4, 9));
        }
        k += 1;
    }
}
"#,
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(got.status.code(), Some(0), "{}", text(&got.stderr));
    let out = text(&got.stdout);
    assert_eq!(out.lines().count(), 43 * 43 + 6000);
    for line in out.lines() {
        let words: Vec<f64> = line.split(' ').map(|w| w.parse().unwrap()).collect();
        let [x, y, r] = words[..] else { panic!("{line}") };
        let want = x.powf(y);
        let near = r.to_bits().abs_diff(want.to_bits()) <= 1 && want.is_finite() && want != 0.0;
        assert!(near || r.to_bits() == want.to_bits() || (r.is_nan() && want.is_nan()), "{x:e} ** {y:e} is {r:e}, not {want:e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What [`sockets_fail_and_descriptors_are_ready`] prints, as the Rust
/// runner's package of it does.
const NET_OUTPUT: &str = "127.0.0.1 80
connect Other
connect_timeout Other
listen Other
bind Other
udp connect Other
127.0.0.1 -1
connect InvalidInput
connect_timeout InvalidInput
listen InvalidInput
bind InvalidInput
udp connect InvalidInput
::1 80
connect Other
connect_timeout Other
listen Other
bind Other
udp connect Other
::1 -1
connect InvalidInput
connect_timeout InvalidInput
listen InvalidInput
bind InvalidInput
udp connect InvalidInput
localhost 80
connect Other
connect_timeout Other
listen Other
bind Other
udp connect Other
localhost -1
connect InvalidInput
connect_timeout InvalidInput
listen InvalidInput
bind InvalidInput
udp connect InvalidInput
 80
connect Other
connect_timeout Other
listen Other
bind Other
udp connect Other
 -1
connect InvalidInput
connect_timeout InvalidInput
listen InvalidInput
bind InvalidInput
udp connect InvalidInput
file
peer_addr InvalidInput
local_addr InvalidInput
set_nodelay InvalidInput
shutdown InvalidInput
accept InvalidInput
local_port AlreadyClosed
send_to v4 AlreadyClosed
send_to v6 AlreadyClosed
send_to name Other
send_to bad v4 Other
send_to bad v6 Other
send_to bad port InvalidInput
recv_from AlreadyClosed
wait_readable ok
wait_writable ok
closed
peer_addr AlreadyClosed
local_addr AlreadyClosed
set_nodelay AlreadyClosed
shutdown AlreadyClosed
accept AlreadyClosed
local_port AlreadyClosed
send_to v4 AlreadyClosed
send_to v6 AlreadyClosed
send_to name Other
send_to bad v4 Other
send_to bad v6 Other
send_to bad port InvalidInput
recv_from AlreadyClosed
wait_readable AlreadyClosed
wait_writable AlreadyClosed
stdout ok
wait_fd 0 ok
wait_fd -1 InvalidInput
task connect Other
task connect name Other
task listen Other
task wait_fd ok
task stdin ok
";

/// WASI preview 1 opens no socket: a program that asks for one packages,
/// and reads `Other`, once the host, the port and the stream are looked at. The host's descriptors
/// are ready at once.
#[test]
fn sockets_fail_and_descriptors_are_ready() {
    let Some(node) = node() else { return };
    let dir = scratch("net");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        r#"
use io::{close, open, stdin, stdout, wait_fd, wait_readable, wait_writable, IoError, Stream};
use io::net::tcp::{accept, connect, connect_timeout, listen, local_addr, peer_addr, set_nodelay, shutdown};
use io::net::udp::{bind, connect as udp_connect, local_port, recv_from, send_to};
use io::sync::print;
use string::{format, to_bytes};
use task::{scope, Scope};

fn told<T>(string what, Result<T, IoError> r) {
    let _ = print(format("%s %s\n", what, match r {
        Result::Ok(_) => "ok",
        Result::Err(e) => format("%v", e),
    }));
}

fn on(string what, Stream s) {
    let z: byte = 0;
    let _ = print(what + "\n");
    told("peer_addr", peer_addr(s));
    told("local_addr", local_addr(s));
    told("set_nodelay", set_nodelay(s, true));
    told("shutdown", shutdown(s, 1));
    told("accept", accept(s));
    told("local_port", local_port(s));
    told("send_to v4", send_to(s, to_bytes("hi"), "127.0.0.1", 9));
    told("send_to v6", send_to(s, to_bytes("hi"), "2001:db8::1:192.0.2.1", 9));
    told("send_to name", send_to(s, to_bytes("hi"), "localhost", 9));
    told("send_to bad v4", send_to(s, to_bytes("hi"), "127.0.0.01", 9));
    told("send_to bad v6", send_to(s, to_bytes("hi"), "1::2::3", 9));
    told("send_to bad port", send_to(s, to_bytes("hi"), "127.0.0.1", 70000));
    told("recv_from", recv_from(s, Vec::from([z, z])));
}

fn main() {
    for host in ["127.0.0.1", "::1", "localhost", ""] {
        for port in [80, -1] {
            let _ = print(format("%s %i\n", host, port));
            told("connect", connect(host, port));
            told("connect_timeout", connect_timeout(host, port, 20));
            told("listen", listen(host, port));
            told("bind", bind(host, port));
            told("udp connect", udp_connect(host, port));
        }
    }
    match open("net.txt", "w") {
        Result::Ok(s) => {
            on("file", s);
            told("wait_readable", wait_readable(s));
            told("wait_writable", wait_writable(s));
            let _ = close(s);
            on("closed", s);
            told("wait_readable", wait_readable(s));
            told("wait_writable", wait_writable(s));
        },
        Result::Err(e) => told("open", Result::Err(e)),
    }
    told("stdout", wait_writable(stdout()));
    told("wait_fd 0", wait_fd(0, 10));
    told("wait_fd -1", wait_fd(-1, 10));
    let _ = scope(fn (Scope s) {
        let t = s.spawn(fn () {
            told("task connect", connect("127.0.0.1", 80));
            told("task connect name", connect("localhost", 80));
            told("task listen", listen("127.0.0.1", 0));
            told("task wait_fd", wait_fd(0, 10));
            told("task stdin", wait_readable(stdin()));
            0
        });
        let _ = t.join();
        0
    });
}
"#,
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(got.status.code(), Some(0), "{}", text(&got.stderr));
    assert_eq!(text(&got.stdout), NET_OUTPUT);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--memory gc`: the collector finds what only frames, closures, a
/// suspended generator, parked tasks and a thread's body hold, and frees
/// what nothing holds.
#[test]
fn the_tracing_collector_finds_its_roots() {
    let Some(node) = node() else { return };
    let dir = scratch("traced");
    let file = dir.join("app.coil");
    std::fs::copy(root().join("tests/coil_runtime/programs/traced_roots.coil.in"), &file).unwrap();
    let module = dir.join("app.wasm");
    let made = package_with(&file, &module, &["--memory", "gc"]);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "499500 9900\nbounded\nword 39 of 4950\n500835\n1225\n", "{}", text(&got.stderr));
    // The collector's own tests, run as the package's `main`.
    let made = package_with(&root().join("tests/mem/marksweep_collect.coil"), &module, &["--memory", "gc", "--include-tests"]);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert!(got.status.success(), "{}{}", text(&got.stdout), text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sleep lasts at least what it was asked for, though the host's wait may
/// end a little before it.
#[test]
fn sleeps_are_not_cut_short() {
    let Some(node) = node() else { return };
    let dir = scratch("sleep");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        "use clock::{mono_nanos, sleep_ms};\nuse io::sync::print;\nuse string::format;\n\nfn main() {\n    let short = 0;\n    let i = 0;\n    while i < 300 {\n        let ms = 1 + i % 5;\n        let from = mono_nanos();\n        sleep_ms(ms);\n        if mono_nanos() - from < ms * 1000000 {\n            short += 1;\n        }\n        i += 1;\n    }\n    let _ = print(format(\"%i short\\n\", short));\n}\n",
    )
    .unwrap();
    let module = dir.join("app.wasm");
    let made = package(&file, &module);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let got = run_module(&node, &module, &dir);
    assert_eq!(text(&got.stdout), "0 short\n", "{}", text(&got.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The module's memory holds no stack for code to run on: its code runs on
/// the host's.
#[test]
fn no_memory_goes_to_stacks() {
    let Some(node) = node() else { return };
    let dir = scratch("memory");
    let file = dir.join("app.coil");
    std::fs::write(&file, "use io::sync::print;\n\nfn main() {\n    let _ = print(\"hi\\n\");\n}\n").unwrap();
    let module = dir.join("app.wasm");
    let host = dir.join("size.mjs");
    std::fs::write(
        &host,
        r#"import { readFileSync } from "node:fs";
import { WASI } from "node:wasi";
const wasi = new WASI({ version: "preview1", returnOnExit: true });
const { instance } = await WebAssembly.instantiate(readFileSync(process.argv[2]), wasi.getImportObject());
wasi.start(instance);
console.log(instance.exports.memory.buffer.byteLength);
"#,
    )
    .unwrap();
    for flags in [&[][..], &["--memory", "gc"]] {
        let made = package_with(&file, &module, flags);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let got = Command::new(&node).args(["--no-warnings", "--no-turbo-fast-api-calls"]).arg(&host).arg(&module).output().expect("run node");
        let out = text(&got.stdout);
        let bytes: u64 = out.strip_prefix("hi\n").and_then(|n| n.trim().parse().ok()).unwrap_or_else(|| panic!("{}: {out}{}", got.status, text(&got.stderr)));
        // The heap's region is 1 GiB of address space at most.
        assert!(bytes < (1 << 30) + (32 << 20), "{bytes} bytes");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Recursion through a function value, which the runtime's own functions are
/// part of, ends in the stack overflow panic too, not in the host's error.
#[test]
fn recursion_through_the_runtime_overflows_as_a_panic() {
    let Some(node) = node() else { return };
    let dir = scratch("deep");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        r#"use io::sync::print;
use string::format;

shared class F {
    pub f: Option<fn(F, int, int) -> int>,
}

#[inline(never)]
fn down(F s, int n, int end) -> int {
    if n == end {
        return 0;
    }
    let v = Vec::from([n]);
    let r = match s.f {
        Option::Some(g) => g(s, n + 1, end),
        Option::None => 0,
    };
    return r + v[0];
}

fn main() {
    let s = new F(Option::None);
    s.f = Option::Some(fn (F t, int n, int end) {
        down(t, n, end)
    });
    let _ = print(format("%i\n", down(s, 0, 100)));
    let _ = print(format("%i\n", down(s, 0, -1)));
}
"#,
    )
    .unwrap();
    let module = dir.join("app.wasm");
    for flags in [&[][..], &["--memory", "gc"]] {
        let made = package_with(&file, &module, flags);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let got = run_module(&node, &module, &dir);
        let err = text(&got.stderr);
        assert_eq!(text(&got.stdout), "4950\n", "{err}");
        assert!(err.starts_with("panic: stack overflow") && !err.contains("RangeError"), "{err}");
        assert_eq!(got.status.code(), Some(1), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Vectors of tuples of three words and more: read, written and grown in
/// lanes, and as boxed tuples.
#[test]
fn vectors_of_wide_tuples_run() {
    let Some(node) = node() else { return };
    let dir = scratch("wide");
    let module = dir.join("app.wasm");
    // The tests that count when a tuple's object is dropped need Counting.
    let programs = [
        ("memory/wide_lanes", &["rc", "gc"][..]),
        ("memory/wide_heap_lanes", &["rc"]),
        ("memory/wide_nested", &["rc"]),
        ("memory/rc_tuple_store", &["rc"]),
        ("collections/map_table", &["rc", "gc"]),
    ];
    for (name, memories) in programs {
        for memory in memories {
            let made = package_with(&root().join(format!("tests/{name}.coil")), &module, &["--memory", memory, "--include-tests"]);
            assert!(made.status.success(), "{name}: {}", text(&made.stderr));
            let got = run_module(&node, &module, &dir);
            assert!(got.status.success(), "{name}, {memory}: {}{}", text(&got.stdout), text(&got.stderr));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run the Node program `host` (of `scripts/wasm/`, or written in `dir`) on
/// `module`.
fn run_host(node: &str, host: &Path, module: &Path) -> Output {
    Command::new(node).args(["--no-warnings", "--no-turbo-fast-api-calls"]).arg(host).arg(module).output().expect("run node")
}

/// The program's `extern fn`s are exports the host calls after `_start`
/// (#3516), with strings through the module's memory.
#[test]
fn a_host_calls_the_exports() {
    let Some(node) = node() else { return };
    let dir = scratch("exports");
    let wasm = dir.join("app.wasm");
    let made = package(&root().join("scripts/wasm/exports.coil"), &wasm);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let ran = run_host(&node, &root().join("scripts/wasm/exports_host.mjs"), &wasm);
    assert_eq!(text(&ran.stdout), "started\ntotal 6\nscale 2.5 1.25\nhello, page\nsaid from coil\n", "{}", text(&ran.stderr));
    let _ = std::fs::remove_dir_all(dir);
}

/// Handles, structs and a panic across an export: a class stays live while
/// the host holds its handle, a struct goes both ways by address, and a
/// call after a panic returns 0.
#[test]
fn exports_take_handles_and_structs_and_end_with_a_panic() {
    let Some(node) = node() else { return };
    let dir = scratch("export_kinds");
    let file = dir.join("app.coil");
    std::fs::write(
        &file,
        r#"
use io::sync::println;
use string::format;

extern struct Point {
    x: int32,
    y: float,
};

class Counter {
    pub n: int,
}

impl Counter {
    fn drop() {
        let _ = println(format("dropped at %i", self.n));
    }
}

extern fn counter(int from) -> Counter {
    return new Counter(from);
}

extern fn hit(Counter c, int by) -> int {
    c.n = c.n + by;
    return c.n;
}

extern fn moved(Point p, float by) -> Point {
    return { x: p.x + 1, y: p.y + by };
}

extern fn fail(int n) -> int {
    if n > 2 {
        panic "too many";
    }
    return n;
}
"#,
    )
    .unwrap();
    let host = dir.join("host.mjs");
    std::fs::write(
        &host,
        r#"
import { readFile } from "node:fs/promises";
import { WASI } from "node:wasi";
const wasi = new WASI({ version: "preview1", args: ["app.wasm"], env: {} });
const { instance } = await WebAssembly.instantiate(await readFile(process.argv[2]), wasi.getImportObject());
const x = instance.exports;
wasi.start(instance);
const c = x.counter(5n);
const other = x.counter(100n);
console.log(`hit ${x.hit(c, 2n)} ${x.hit(c, 3n)} ${x.hit(other, 1n)}`);
console.log(`release ${x.coil_handle_release(c)}`);
console.log(`again ${x.coil_handle_release(c)} stale ${x.hit(c, 1n)} other ${x.hit(other, 1n)}`);
const p = x.coil_wasm_alloc(32);
let view = new DataView(x.memory.buffer);
view.setInt32(p, -7, true);
view.setFloat64(p + 8, 1.5, true);
x.moved(p, 0.25, p + 16);
view = new DataView(x.memory.buffer);
console.log(`moved ${view.getInt32(p + 16, true)} ${view.getFloat64(p + 24, true)}`);
x.coil_wasm_free(p, 32);
console.log(`fail ${x.fail(1n)} ${x.fail(3n)} ${x.fail(1n)}`);
"#,
    )
    .unwrap();
    let wasm = dir.join("app.wasm");
    let made = package(&file, &wasm);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let ran = run_host(&node, &host, &wasm);
    assert_eq!(
        text(&ran.stdout),
        "hit 7 10 101\ndropped at 10\nrelease 1\nagain 0 stale 0 other 102\nmoved -6 1.75\nfail 1 0 0\n",
        "{}",
        text(&ran.stderr)
    );
    assert!(text(&ran.stderr).contains("too many"), "{}", text(&ran.stderr));
    let _ = std::fs::remove_dir_all(dir);
}

/// A page drives `main`'s frames (#3516): `task::next_frame()` returns to it
/// until its next `coil_wasm_frame()`, with tasks beside `main` and calls of
/// an `extern fn` between; the same module runs to its end without a page.
#[test]
fn a_page_drives_the_frames() {
    let Some(node) = node() else { return };
    let dir = scratch("frames");
    let wasm = dir.join("app.wasm");
    let made = package(&root().join("scripts/wasm/frames.coil"), &wasm);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let host = root().join("scripts/wasm/frames_host.mjs");
    let ran = run_host(&node, &host, &wasm);
    assert_eq!(
        text(&ran.stdout),
        "started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\npage: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)\n",
        "{}",
        text(&ran.stderr)
    );
    let ran = run_module(&node, &wasm, &dir);
    assert_eq!(text(&ran.stdout), "started\nturn 1\nhelper 0\nturn 2\nhelper 1\nturn 3\ndone\n", "{}", text(&ran.stderr));

    // A timer that is not due ends the frame, not the page's thread; a
    // panic in `main` is reported once and ends the frames with -1.
    let source = |body: &str| {
        format!(
            "use io::sync::println;\nuse task::{{next_frame, scope, sleep, Scope}};\nstatic let turns: int = 0;\nextern fn turns_so_far() -> int {{ return turns; }}\nfn main() {{\n{body}\n}}\n"
        )
    };
    let file = dir.join("t.coil");
    let run = |body: &str| {
        std::fs::write(&file, source(body)).unwrap();
        let made = package(&file, &wasm);
        assert!(made.status.success(), "{}", text(&made.stderr));
        run_host(&node, &host, &wasm)
    };
    let ran = run("let _ = scope(fn (Scope s) {\n s.spawn(fn () { sleep(500); let _ = println(\"slept\"); });\n next_frame(); turns = turns + 1; next_frame();\n });");
    let out = text(&ran.stdout);
    assert!(out.starts_with("page: started\npage: frame 1 -> 1 (turns 1)\n") && out.ends_with("-> 0 (turns 1)\n") && out.contains("slept\n"), "{out}{}", text(&ran.stderr));
    let ran = run("defer { let _ = println(\"deferred\"); }\nnext_frame();\npanic \"lost\";");
    assert_eq!(text(&ran.stdout), "page: started\ndeferred\npage: frame 1 -> -1 (turns 0)\n", "{}", text(&ran.stderr));
    assert_eq!(text(&ran.stderr).matches("lost").count(), 1, "{}", text(&ran.stderr));
    let _ = std::fs::remove_dir_all(dir);
}

/// WASI has no signals: a program that would handle one is told so.
#[test]
fn signals_are_unsupported() {
    let Some(node) = node() else { return };
    let dir = scratch("signal");
    let file = dir.join("app.coil");
    let source = "use io::sync::println;\nuse signal::{ignore, on, stopping, Action, Signal};\nuse string::format;\n\nfn main() {\n    \
        let _ = println(format(\"%v\", on(Signal::Interrupt, fn (Signal s) => Action::Continue).is_ok()));\n    \
        let _ = println(format(\"%v %i %v\", ignore(Signal::Terminate), Signal::Terminate.number(), stopping()));\n}\n";
    std::fs::write(&file, source).unwrap();
    let out = dir.join("app.wasm");
    let made = package(&file, &out);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let ran = run_module(&node, &out, &dir);
    assert_eq!(text(&ran.stdout), "false\nErr(SignalError::Unsupported) -1 false\n", "{}", text(&ran.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Raw loads and stores of every width, at any alignment (#3772: 16 bits
/// could not be packaged).
#[test]
fn raw_memory_of_every_width() {
    let Some(node) = node() else { return };
    let dir = scratch("raw_widths");
    let file = dir.join("app.coil");
    let source = r#"use io::sync::println;
use mem::os::{map, page_size};
use mem::raw::{load8, load16, load32, load64, store8, store16, store32, store64};
use string::format;

fn main() {
    let p = map(page_size());
    store64(p, -2);
    let _ = println(format("%i %i %i %i", load8(p), load16(p), load32(p), load64(p)));
    store64(p, 0);
    store8(p, 74565);
    store16(p + 1, 92041);
    store32(p + 4, 2864434397);
    let _ = println(format("%i %i %i %i", load8(p), load16(p + 1), load8(p + 3), load32(p + 4)));
}
"#;
    std::fs::write(&file, source).unwrap();
    let out = dir.join("app.wasm");
    let made = package_with(&file, &out, &["--allow-memory"]);
    assert!(made.status.success(), "{}", text(&made.stderr));
    let ran = run_module(&node, &out, &dir);
    assert_eq!(text(&ran.stdout), "254 65534 4294967294 -2\n69 26505 0 2864434397\n", "{}", text(&ran.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A strategy of the program's own: the runtime calls its hooks for the
/// objects' slots, buffers and the cycle pass, and their memory natives
/// answer.
#[test]
fn a_program_s_own_strategy_runs() {
    let Some(node) = node() else { return };
    let dir = scratch("strategy");
    for (file, flags) in [("own_hooks", &["--memory", "own_hooks"][..]), ("custom_bytes", &[]), ("strategy_natives", &[]), ("host_allocator", &[])] {
        let out = dir.join(format!("{file}.wasm"));
        let made = package_with(&root().join(format!("tests/mem/{file}.coil")), &out, &[&["--include-tests", "--allow-memory"], flags].concat());
        assert!(made.status.success(), "{file}: {}", text(&made.stderr));
        let ran = run_module(&node, &out, &dir);
        assert!(ran.status.success(), "{file}: {}{}", text(&ran.stdout), text(&ran.stderr));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the module cannot have stops the package, with the list: nothing
/// falls back to an interpreter.
#[test]
fn what_it_lacks_stops_the_package() {
    let dir = scratch("gap");
    let file = dir.join("app.coil");
    std::fs::write(&file, "extern \"c\" {\n    fn abs(int32 x) -> int32;\n}\n\nfn main() {\n    let _ = abs(-1);\n}\n").unwrap();
    let out = dir.join("app.wasm");
    let mut cmd = Command::new(coil());
    let made = roots(cmd.args(["package", "--allow-libc", "--target", "wasm32-wasip1-threads", "--runtime", "coil", "-o"]).arg(&out)).arg(&file).output().expect("run coil");
    assert!(!made.status.success(), "packaged");
    let err = text(&made.stderr);
    assert!(err.contains("cannot be packaged for") && err.contains("C libraries"), "{err}");
    assert!(!out.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
