//! `coil package --runtime coil`: the executable carries the runtime written
//! in Coil (`compiler/src/prelude/rt.coil`) and no Rust runtime. Each program
//! here must behave as it does on the ordinary runtime.
#![cfg(any(target_os = "linux", target_os = "macos", all(windows, target_env = "gnu")))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn run_with(name: &str, source: &str) -> Output {
    let dir = std::env::temp_dir().join(format!("coil_runtime_src_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("app.coil");
    std::fs::write(&file, source).unwrap();
    let run = run_file(name, &file);
    let _ = std::fs::remove_dir_all(&dir);
    run
}

/// Package `file` (its `test`s run as its `main` when it has none) and run
/// the executable.
fn run_file(name: &str, file: &Path) -> Output {
    run_in(name, file, |_| {})
}

/// [`run_file`], in a directory `before` set up.
fn run_in(name: &str, file: &Path, before: impl Fn(&Path)) -> Output {
    run_command(name, file, |app| {
        before(app.parent().unwrap());
        Command::new(app)
    })
}

/// [`run_file`], as the command `start` makes of the executable.
fn run_command(name: &str, file: &Path, start: impl Fn(&Path) -> Command) -> Output {
    run_flags(name, file, &[], start)
}

/// [`run_command`], packaged with `flags` too.
fn run_flags(name: &str, file: &Path, flags: &[&str], start: impl Fn(&Path) -> Command) -> Output {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_runtime_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(bin);
    cmd.arg("package").arg(file).arg("--include-tests").args(["-A", "--contracts", "all", "--runtime", "coil", "-o"]).arg(exe(&dir, "app")).args(flags);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.output().expect("spawn coil package");
    assert!(out.status.success(), "package {name}: {}", String::from_utf8_lossy(&out.stderr));
    let run = output_in_time(name, start(&exe(&dir, "app")).current_dir(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    run
}

/// [`Command::output`] of a program that has to end: one that hangs fails
/// with its name, what it printed and, on a Mac, where its threads are.
fn output_in_time(name: &str, cmd: &mut Command) -> Output {
    use std::io::Read;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run the packaged program");
    fn reader(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = from.read_to_end(&mut all);
            all
        })
    }
    let (out, err) = (reader(child.stdout.take().unwrap()), reader(child.stderr.take().unwrap()));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(240);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for the program") {
            break status;
        }
        if std::time::Instant::now() > end {
            let threads = match cfg!(target_os = "macos") {
                true => Command::new("sample").args([&child.id().to_string(), "1", "-mayDie"]).output().map(|o| stdout(&o)).unwrap_or_default(),
                false => String::new(),
            };
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} hangs: {}{}{threads}", String::from_utf8_lossy(&out.join().unwrap()), String::from_utf8_lossy(&err.join().unwrap()));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    Output { status, stdout: out.join().unwrap(), stderr: err.join().unwrap() }
}

/// MinGW has no `cc`.
const CC: &str = if cfg!(windows) { "gcc" } else { "cc" };

/// The executable `name` in `dir`.
fn exe(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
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

/// The runtime stays optimized when the program is not.
#[test]
fn an_unoptimized_program_runs_the_same() {
    let dir = std::env::temp_dir().join(format!("coil_runtime_src_o0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("app.coil");
    std::fs::write(&file, TASKS).unwrap();
    let run = run_flags("o0", &file, &["-O0"], |app| Command::new(app));
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(stdout(&run), TASKS_OUT);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Closure calls and frees, whose runtime bodies an optimized program
/// takes in place and `-O size` calls, give the same output either way.
#[test]
fn inlined_runtime_bodies_run_the_same() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/coil_runtime/programs/closure_free.coil.in");
    let want = "calls 14050995\nfreed 8000\nalive 1 of weak\n";
    for (name, flags) in [("inline_aggressive", &["-O", "aggressive"][..]), ("inline_size", &["-O", "size"][..])] {
        let run = run_flags(name, &file, flags, |app| Command::new(app));
        assert!(run.status.success(), "{name}: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(stdout(&run), want, "{name}");
    }
}

/// The runtime's MIR is kept between packages; an entry that does not read
/// is compiled again.
#[test]
fn the_compiled_runtime_is_cached() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_runtime_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.coil"), "fn main() {\n    panic \"hi\";\n}\n").unwrap();
    let package = || {
        let app = exe(&dir, "app");
        let mut cmd = Command::new(&bin);
        cmd.arg("package").arg(dir.join("app.coil")).args(["--runtime", "coil", "-o"]).arg(&app);
        let made = cmd.env("XDG_CACHE_HOME", dir.join("cache")).output().expect("spawn coil package");
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let run = Command::new(&app).output().expect("run the packaged program");
        assert!(String::from_utf8_lossy(&run.stderr).starts_with("panic: hi"));
        // Beside the entry is the lock its compile took.
        let entries: Vec<PathBuf> = std::fs::read_dir(dir.join("cache/coil/runtime")).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "mir")).collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        entries[0].clone()
    };
    let entry = package();
    let bytes = std::fs::read(&entry).unwrap();
    std::fs::write(&entry, &bytes[..bytes.len() / 2]).unwrap();
    assert_eq!(package(), entry);
    assert_eq!(std::fs::read(&entry).unwrap(), bytes);
    assert_eq!(package(), entry);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Another target needs only a C compiler to link (`CC`): the same programs
/// on AArch64, under qemu. Skipped where either is not installed.
#[test]
fn programs_built_for_aarch64_run_the_same() {
    let has = |tool: &str| Command::new(tool).arg("--version").output().is_ok_and(|o| o.status.success());
    if !has("aarch64-linux-gnu-gcc") || !has("qemu-aarch64") {
        eprintln!("skipped: no aarch64-linux-gnu-gcc or qemu-aarch64");
        return;
    }
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_runtime_arm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The cleanup after a panic runs on the system's stack, which lies below
    // the program's own there: it is no overflow.
    let panics = "fn main() {\n    defer {\n        let _ = 1;\n    }\n    panic \"hi\";\n}\n";
    for (name, source, out, err) in [("tasks", TASKS, TASKS_OUT, ""), ("panic", panics, "", "panic: hi")] {
        let (file, app) = (dir.join(format!("{name}.coil")), dir.join(name));
        std::fs::write(&file, source).unwrap();
        let mut cmd = Command::new(&bin);
        cmd.arg("package").arg(&file).args(["-A", "--runtime", "coil", "--target", "aarch64-unknown-linux-gnu", "-o"]).arg(&app);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        let made = cmd.env("CC", "aarch64-linux-gnu-gcc").output().expect("spawn coil package");
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let run = Command::new("qemu-aarch64").args(["-L", "/usr/aarch64-linux-gnu"]).arg(&app).output().expect("run under qemu");
        assert_eq!(run.status.success(), err.is_empty(), "{name}");
        assert_eq!(stdout(&run), out, "{name}");
        assert!(String::from_utf8_lossy(&run.stderr).starts_with(err), "{name}");
        if !err.is_empty() {
            assert_eq!(String::from_utf8_lossy(&run.stderr).matches("panic:").count(), 1, "{name}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A strategy's own hooks decide what the cycle pass keeps and where young
/// slots come from.
#[test]
fn a_strategys_hooks_run() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    for (dir, main, memory, out) in [
        ("collector", "main", "fan_in", "2\n4\n"),
        ("graph_collector", "main", "long_cycles", "2\ncut\n8\n10\n"),
        ("closed_collector", "main", "root_dfs", "8\ngone\n8\n10\n"),
        ("memory-demo", "custom", "bump", "sum 16129\nreleased slots available\nsecond list advanced cursor\n"),
        ("memory-demo", "custom", "recycle", "sum 16129\nreleased slots available\nsecond list reused slots\n"),
    ] {
        let dir = examples.join(dir);
        let flags = ["--memory", memory, "--allow-memory", "--fold-calls", "off", "--root", dir.to_str().unwrap()];
        let run = run_flags(memory, &dir.join(format!("{main}.coil")), &flags, |app| Command::new(app));
        assert!(run.status.success(), "{memory}: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(stdout(&run), out, "{memory}");
    }
}

/// A hook for a step the runtime written in Coil does not have is named when
/// the program is packaged, and the program runs.
#[test]
fn a_hook_without_a_step_is_named() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let dir = std::env::temp_dir().join(format!("coil_runtime_refused_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let custom = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/memory-demo/custom.coil")).unwrap().replace("\r\n", "\n");
    let hook = "impl Bump {\n    #[no_alloc]\n    pub static fn next_slot(int at, int slot) -> int {\n        return 0;\n    }\n";
    std::fs::write(dir.join("app.coil"), custom.replacen("impl Bump {\n", hook, 1)).unwrap();
    let mut cmd = Command::new(&bin);
    cmd.arg("package").arg(dir.join("app.coil")).args(["--runtime", "coil", "--memory", "bump", "--allow-memory", "--fold-calls", "off", "-o"]).arg(exe(&dir, "app"));
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.output().expect("spawn coil package");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.contains("never calls the strategy's `mem::slab::next_slot`"), "{err}");
    let run = output_in_time("hook_without_a_step", &mut Command::new(exe(&dir, "app")));
    assert_eq!(stdout(&run), "sum 16129\nreleased slots available\nsecond list advanced cursor\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A process that may not have the heap's usual 64 GiB of addresses gets a
/// smaller region, and one that may have next to none says so.
#[cfg(target_os = "linux")]
#[test]
fn a_program_starts_under_an_address_limit() {
    let limited = |kib: u32| move |app: &Path| {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!("ulimit -v {kib}; exec \"$0\"")).arg(app);
        cmd
    };
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/memory-demo/custom.coil");
    let flags = ["--memory", "bump", "--allow-memory"];
    let run = run_flags("limited", &file, &flags, limited(1_000_000));
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert!(stdout(&run).starts_with("sum 16129\n"), "{}", stdout(&run));
    let run = run_flags("too_limited", &file, &flags, limited(16_000));
    assert!(!run.status.success() && String::from_utf8_lossy(&run.stderr).contains("out of memory"), "{run:?}");
}

/// `#[allocator(..)]` settings reach the runtime: past its capacity the
/// heap panics.
#[test]
fn a_heap_past_its_capacity_panics() {
    let run = run_with("capacity", CAPACITY);
    assert!(!run.status.success());
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(err.contains("heap limit exceeded: live objects outgrew the memory cap"), "{err}");
}

/// An allocation the system cannot give ends the program, and says why.
#[test]
fn a_block_too_large_is_out_of_memory() {
    let run = run_with("too_large", "fn main() {\n    let b: Vec<byte> = Vec::with_capacity(9223372036854775807);\n    b.push(1);\n}\n");
    assert!(!run.status.success());
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(err.contains("out of memory"), "{err}");
}

/// Raw mode on a real terminal (`script` gives it one), left as found when
/// the program ends without leaving it.
#[cfg(unix)]
#[test]
fn a_terminal_goes_raw_and_back() {
    let dir = std::env::temp_dir().join(format!("coil_runtime_tty_src_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.coil"), TERMINAL).unwrap();
    let run = run_command("tty", &dir.join("app.coil"), |app| {
        let line = format!("{} && stty -a", app.display());
        let mut cmd = Command::new("script");
        if cfg!(target_os = "macos") {
            cmd.args(["-q", "/dev/null", "sh", "-c", &line]);
        } else {
            cmd.args(["-qec", &line, "/dev/null"]);
        }
        cmd
    });
    let _ = std::fs::remove_dir_all(&dir);
    let out = stdout(&run).replace("\r\n", "\n");
    let (app, stty) = out.split_once("done\n").unwrap_or_else(|| panic!("{out:?}"));
    // macOS' `script` shows the end of its own input.
    assert_eq!(app.trim_start_matches("^D\u{8}\u{8}").replace('\r', ""), "true false\nOk(()) true\nOk(()) false\nOk(())\n");
    // One line of them, or one each where the terminal has no size.
    let modes: Vec<&str> = stty.split_whitespace().collect();
    assert!(modes.contains(&"icanon") && !modes.contains(&"-icanon") && !modes.contains(&"-echo"), "{stty}");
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

/// A backtrace names the functions of the program, not the workers auto-par
/// makes for a recursive call, and a failed `requires` the call it blames.
#[test]
fn a_backtrace_reads_as_the_program_is_written() {
    let source = "fn f(int n) -> int {\n    if n <= 1 {\n        return 4611686018427387904;\n    }\n    return f(n - 1) + f(n - 2);\n}\n\nfn main() {\n    let r = f(25);\n}\n";
    let run = run_with("fork_frames", source);
    let err = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 4, "{err}");
    assert!(lines[1].starts_with("  in f at ") && lines[1].ends_with("app.coil:5:11"), "{err}");
    assert_eq!(lines[2], "  ... repeated 23 more times");
    assert!(lines[3].starts_with("  in main at ") && lines[3].ends_with("app.coil:9:12"), "{err}");

    let source = "fn f(int n) -> int\n    requires n != 27\n{\n    if n <= 2 {\n        return 1;\n    }\n    return f(n - 1) + f(n - 2);\n}\n\nfn main() {\n    let r = f(27);\n}\n";
    let run = run_with("contract_caller", source);
    let err = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    let first = err.lines().next().unwrap_or_default();
    assert!(first.contains("requires n != 27 in f, called from ") && first.ends_with("app.coil:11:12"), "{err}");
}

/// The language's own tests of calls through function values (partial
/// applications, rest parameters, calls past the arity, generic values with
/// their evidence, two-word results, generators of many parameters) and of
/// `defer`s that panic; of strings, vectors, files, the environment and
/// contracts, whose natives have bodies of their own here; of sockets, threads,
/// channels, locks, atomics and auto-par; of deep recursion, matrix math,
/// what the program's end cleans up, the arena and the tracing collector.
#[test]
fn language_tests_pass() {
    let tests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let names = [
        "codegen/auto_par_loop_reductions",
        "codegen/auto_par_static_products",
        "codegen/auto_par_string_pair",
        "codegen/auto_par_thread_heaps",
        "collections/vec_insert_out_of_range",
        "contracts/contract_failure_messages",
        "control_flow/defer_panic_order",
        "data/enum_methods_drop",
        "functions/closure_call_shapes",
        "functions/closure_over_application",
        "functions/fn_value_pair_return",
        "functions/many_parameters",
        "generics/polyfn_local_escape",
        "host/env_vars_and_cwd",
        "host/extern_libc",
        "host/extern_static_method",
        "host/extern_variadic_in_module",
        "host/extern_variadic_libc",
        "host/fs_copy_result",
        "host/fs_tree_round_trip",
        "host/io_park_policy",
        "host/net_localhost_round_trip",
        "host/process_spawn",
        "host/process_unix",
        "host/tcp_connect_past_backlog",
        "host/tcp_helpers_on_file_error",
        "host/tcp_http_close_churn",
        "host/tty_natives",
        "mem/arena_drops",
        "mem/cycle_roots",
        "mem/custom_bytes",
        "mem/own_hooks",
        "mem/marksweep",
        "mem/marksweep_collect",
        "mem/marksweep_task_wait",
        "mem/no_alloc",
        "mem/nofree_jobs",
        "mem/raw_memory",
        "mem/region_arena",
        "memory/cycle_finalizer_sequence",
        "memory/gc_collect_frees_garbage",
        "memory/gc_finalizer_nested_collect",
        "memory/gc_frame_maps_collect",
        "memory/gc_root_weak_semantics",
        "memory/gc_set_auto_collect",
        "memory/gc_suspended_holders",
        "memory/lane_vec_methods",
        "memory/map_key_retention",
        "memory/rc_cycles_collected_on_pressure",
        "memory/rc_graph_disposition",
        "memory/rc_io_wait_owners",
        "memory/rc_suspended_generator_frees",
        "programs/matrix_and_tuples",
        "strings/ord_char",
        "strings/string_building",
        "tasks/gen_fn_value",
        "tasks/thread_atomic",
        "tasks/thread_channel_close_try_recv",
        "tasks/thread_channels_and_locks",
        "tasks/thread_closure_jobs",
        "tasks/thread_detach_then_join_fails",
        "tasks/thread_handle_lifecycle",
        "tasks/thread_join_panicked",
    ];
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(name) = names.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    // The grants its `@flags` line asks for.
                    let file = tests.join(format!("{name}.coil"));
                    let text = std::fs::read_to_string(&file).unwrap();
                    let needs = |what: &str| text.lines().filter_map(|l| l.strip_prefix("// @needs ")).flat_map(str::split_whitespace).any(|n| n == what);
                    // `processes` tests start a shell's programs.
                    if cfg!(windows) && (needs("unix") || needs("processes")) {
                        continue;
                    }
                    let mut flags: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("// @flags ")).flat_map(str::split_whitespace).collect();
                    if let Some(memory) = text.lines().find_map(|l| l.strip_prefix("// @memory ")) {
                        flags.extend(["--memory", memory]);
                    }
                    let run = run_flags(&name.replace('/', "_"), &file, &flags, |app| Command::new(app));
                    assert!(run.status.success(), "{name}: {}{}", stdout(&run), String::from_utf8_lossy(&run.stderr));
                }
            });
        }
    });
}

/// The scheduler fixtures of #3487: parking, a failing child, a program with
/// no task, and reads of a FIFO that park only their task.
#[test]
fn scheduler_fixtures_match() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/scheduler_parity");
    for (name, ok) in [("task_park", true), ("task_fail", false), ("no_task", true), ("io_park", true)] {
        if cfg!(windows) && name == "io_park" {
            continue;
        }
        let run = run_in(name, &dir.join(format!("{name}.coil.in")), |cwd| {
            assert!(cfg!(windows) || Command::new("mkfifo").arg(cwd.join("park.fifo")).status().unwrap().success());
        });
        assert_eq!(run.status.success(), ok, "{name}: {}", String::from_utf8_lossy(&run.stderr));
        let expected = std::fs::read_to_string(dir.join(format!("{name}.expected"))).unwrap();
        assert_eq!(stdout(&run), expected.replace("\r\n", "\n"), "{name}");
    }
}

/// Calls of a C library linked into the executable: strings, buffers,
/// `extern struct`s by value, by pointer and in arrays, results C makes or
/// frees, and callbacks (functions, closures, one that parks its task);
/// then callbacks that panic, whose C frames return first.
#[test]
fn c_libraries_are_called() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/c_calls");
    let tmp = std::env::temp_dir().join(format!("coil_runtime_clib_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let (object, library) = (tmp.join("calls.o"), tmp.join("libcalls.a"));
    assert!(Command::new(CC).args(["-O2", "-c"]).arg(dir.join("calls.c")).arg("-o").arg(&object).status().expect("cc").success());
    assert!(Command::new("ar").arg("rcs").arg(&library).arg(&object).status().expect("ar").success());
    let flags = ["--allow-dload", "calls", "--link-static", library.to_str().unwrap()];
    let run = run_flags("calls", &dir.join("calls.coil.in"), &flags, |app| Command::new(app));
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(stdout(&run), "4000000680\n8000002212400 2001\nOk(Ok(27) Ok(243))\n");
    let run = run_flags("call_panics", &dir.join("panics.coil.in"), &flags, |app| Command::new(app));
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(stdout(&run), "20\ncb defer 3\ncb defer 4\ndeep defer\nErr(TaskError::Panicked)\nmain defer\n");
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(err.starts_with("panic: index out of bounds") && err.contains("in main at") && !err.contains("bad callback"), "{err}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A program starts itself again: arguments the child reads back as they were
/// given, its environment, 200 kB through its pipes, a child that is killed,
/// and a program that is not there.
#[test]
fn child_processes_run() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/coil_runtime/children.coil.in");
    let run = run_flags("children", &file, &["--allow-exec"], |app| Command::new(app));
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let expected = std::fs::read_to_string(file.with_file_name("children.expected")).unwrap();
    assert_eq!(stdout(&run), expected.replace("\r\n", "\n"));
}

/// The `drop`s of objects still live when `main` ends run; one that panics
/// ends the program.
#[test]
fn the_end_cleans_up_what_is_live() {
    let run = run_with("end", END);
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(stdout(&run), "main\ndropped a\n");
    assert!(String::from_utf8_lossy(&run.stderr).contains("in a drop"), "{}", String::from_utf8_lossy(&run.stderr));
}

/// A task parked in a stream read, two calls down, lets the others run; a
/// write, a cancel, a timeout and a close each end the wait.
#[cfg(unix)]
#[test]
fn a_parked_read_lets_other_tasks_run() {
    let fifo = std::env::temp_dir().join(format!("coil_runtime_fifo_{}", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    assert!(Command::new("mkfifo").arg(&fifo).status().expect("mkfifo").success());
    let run = run_with("io", &IO.replace("FIFO_PATH", &fifo.display().to_string()));
    let _ = std::fs::remove_file(&fifo);
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(
        stdout(&run),
        "tick 0\ntick 1\ntick 2\nread 3 first 65\ncancelled read's defer\ncancelled\ntimed out\nclosed\nbad fd\n"
    );
}

#[cfg(unix)]
const TERMINAL: &str = r#"use io::sync::println;
use io::{stdin, stdout};
use io::tty::{enter_raw, is_raw, is_tty, leave_raw};
use string::format;

fn main() {
    println(format("%v %v", is_tty(stdin()), is_raw(stdin())));
    println(format("%v %v", enter_raw(stdin(), false, false), is_raw(stdin())));
    println(format("%v %v", leave_raw(stdin()), is_raw(stdin())));
    println(format("%v", enter_raw(stdin(), false, false)));
    println("done");
}
"#;

const STARTUP: &str = r#"use io::sync::println;
use string::format;

const NAMES = ["one", "two", "three"];
const NUMBERS = [40, 2];

fn main() {
    println(NAMES[2]);
    println(format("%i", NUMBERS[0] + NUMBERS[1]));
}
"#;

#[cfg(unix)]
const IO: &str = r#"use io::{open, Stream, IoError, close, write, wait_fd};
use io::sync::{println, read_exact};
use string::format;
use task::{scope, Scope, TaskError, sleep, timeout};

fn helper_a(Stream s) -> string {
    return helper_b(s);
}

fn helper_b(Stream s) -> string {
    let buf: Vec<byte> = [0, 0, 0];
    return match read_exact(s, buf) {
        Result::Ok(Option::Some(n)) => format("read %i first %i", n, buf[0] as int),
        Result::Ok(Option::None) => "eof",
        Result::Err(IoError::AlreadyClosed) => "closed",
        Result::Err(e) => "error",
    };
}

fn opened(string path) -> Stream {
    return match open(path, "rw") {
        Result::Ok(s) => s,
        default => panic "open",
    };
}

fn main() {
    let path = "FIFO_PATH";
    let r = opened(path);
    let w = opened(path);
    let a = scope(fn (Scope s) use (r, w) {
        let t = s.spawn(fn () use (r) => helper_a(r));
        let u = s.spawn(fn () use (w) {
            let i = 0;
            while i < 3 {
                sleep(10);
                println(format("tick %i", i));
                let _ = write(w, [65 + i as byte]);
                i = i + 1;
            }
            return 0;
        });
        println(t.join().unwrap_or("failed"));
        return 0;
    });
    // cancelled while parked
    let b = scope(fn (Scope s) use (r) {
        let t = s.spawn(fn () use (r) {
            defer {
                println("cancelled read's defer");
            }
            return helper_a(r);
        });
        sleep(10);
        t.cancel();
        match t.join() {
            Result::Err(TaskError::Cancelled) => println("cancelled"),
            default => println("not cancelled"),
        }
        return 0;
    });
    // timeout
    match timeout(20, fn () use (r) => helper_a(r)) {
        Result::Err(TaskError::TimedOut) => println("timed out"),
        default => println("no timeout"),
    }
    // closed while parked
    let c = scope(fn (Scope s) use (r) {
        let t = s.spawn(fn () use (r) => helper_a(r));
        sleep(10);
        let _ = close(r);
        println(t.join().unwrap_or("failed"));
        return 0;
    });
    match wait_fd(-1, 10) {
        Result::Err(IoError::InvalidInput) => println("bad fd"),
        default => println("?"),
    }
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

const END: &str = r#"use io::sync::println;

class Res {
    pub name: string,
}

impl Res {
    fn drop() {
        let _ = println("dropped " + self.name);
        if self.name == "a" {
            panic "in a drop";
        }
    }
}

static let kept: Vec<Res> = [];

fn main() {
    kept.push(new Res("a"));
    let _ = println("main");
}
"#;

const CAPACITY: &str = r#"
class Node {
    pub id: int,
}

#[allocator(Counting, capacity = 4194304)]
fn main() {
    let keep: Vec<Node> = Vec::new();
    let i = 0;
    while i < 1000000 {
        keep.push(new Node(i));
        i += 1;
    }
}
"#;
