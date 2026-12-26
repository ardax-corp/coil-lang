//! `coil package --target wasm32-wasip1 --runtime coil`: one standalone
//! module on the runtime written in Coil, with no Rust runtime and no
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
    let mut cmd = Command::new(coil());
    cmd.arg("package").arg(file).args(["--target", "wasm32-wasip1", "--runtime", "coil", "-o"]).arg(out);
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
/// and message), files under the preopened directory, recursion deeper
/// than compiled code's stack budget, generators (sends, `yield from`, a
/// loop that leaves one early), and threads, which run where they are
/// waited for. Each prints and exits as it
/// does under `coil`, and the module imports WASI alone.
#[test]
fn examples_run_as_they_do_natively() {
    let Some(node) = node() else { return };
    let examples = [
        "fizbuz", "vec", "tree", "collections_map", "dict", "string_fmt", "format_literal", "option", "result", "raise_try", "classes", "generic_enum", "generic_class",
        "lambda", "defer", "panic", "panic_loc", "io_file", "io_text", "matrix_mask", "simd", "wasm_deep_recursion",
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

/// What the module cannot run stops the package, with the list: nothing
/// falls back to an interpreter it does not have.
#[test]
fn what_it_lacks_stops_the_package() {
    let dir = scratch("signal");
    let file = dir.join("app.coil");
    std::fs::write(&file, "use signal::{ignore, Signal};\n\nfn main() {\n    let _ = ignore(Signal::Terminate);\n}\n").unwrap();
    let made = package(&file, &dir.join("app.wasm"));
    assert!(!made.status.success(), "packaged");
    let err = text(&made.stderr);
    assert!(err.contains("cannot run on the runtime written in Coil") && err.contains("signal_disposition"), "{err}");
    assert!(!dir.join("app.wasm").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
