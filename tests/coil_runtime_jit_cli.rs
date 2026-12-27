//! `coil FILE --runtime coil` and `coil run X.ccoil --runtime coil`: the
//! program runs in process on the runtime written in Coil, compiled with it
//! as `coil package` links them. Output, status and panic reports are the
//! packaged executable's.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::path::PathBuf;
use std::process::{Command, Output};

fn coil() -> Command {
    Command::new(std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)"))
}

/// `--root` for each of the workspace's module roots (the stdlib).
fn roots(cmd: &mut Command) -> &mut Command {
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd
}

/// A directory of its own for test `name`, with `source` as `app.coil`.
fn source(name: &str, source: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("coil_runtime_jit_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("app.coil");
    std::fs::write(&file, source).unwrap();
    (dir, file)
}

/// `coil FILE --runtime coil -- args` of `text`.
fn run(name: &str, text: &str, args: &[&str]) -> Output {
    run_flags(name, text, &[], args)
}

/// [`run`], compiled with `flags` too.
fn run_flags(name: &str, text: &str, flags: &[&str], args: &[&str]) -> Output {
    let (dir, file) = source(name, text);
    let out = roots(coil().arg(&file)).args(["-A", "--runtime", "coil"]).args(flags).arg("--").args(args).current_dir(&dir).output().expect("run coil");
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).replace('\\', "/")
}

#[test]
fn hello_runs() {
    let out = run("hello", "use io::sync::println;\n\nfn main() {\n    let _ = println(\"hello, world\");\n}\n", &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hello, world\n");
}

/// A panic in a `drop` that a release runs ends the program at once, as on
/// the Rust runtime: it is reported, the status is 1, and neither the code
/// after it nor a `defer` runs.
#[test]
fn a_panic_in_a_drop_ends_the_program() {
    let text = "use io::sync::println;\n\nclass Res {\n    pub n: int,\n}\n\nimpl Res {\n    fn drop() {\n\
                \x20       if self.n == 2 {\n            panic \"drop failed\";\n        }\n        let _ = println(\"dropped \" + self.n.show());\n    }\n}\n\n\
                fn make(int n) {\n    let _ = new Res(n);\n}\n\n\
                fn main() {\n    defer {\n        let _ = println(\"main defer\");\n    }\n    make(1);\n    make(2);\n    make(3);\n    let _ = println(\"after\");\n}\n";
    let out = run("drop_panic", text, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(stdout(&out), "dropped 1\n");
    assert!(stderr(&out).contains("panic: drop failed"), "{}", stderr(&out));
}

/// `-g0` keeps no locations and no names: a panic reads as on the Rust
/// runtime, with neither.
#[test]
fn a_panic_under_g0_has_no_locations() {
    let text = "fn inner(int x) -> int {\n    if x > 2 {\n        panic(\"boom: x too large\");\n    }\n    return x;\n}\n\n\
                fn outer(int x) -> int {\n    return inner(x + 1) * 2;\n}\n\n\
                fn main() {\n    let v: Vec<int> = [1, 2, 3];\n    let i = outer(v[2]);\n}\n";
    let (dir, file) = source("g0", text);
    let go = |g: &str| roots(coil().arg(&file)).args(["-A", "--runtime", "coil", "-O", "0", g]).env("COIL_BACKTRACE", "1").current_dir(&dir).output().expect("run coil");
    let (g0, g1) = (go("-g0"), go("-g1"));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(g0.status.code(), Some(1), "{}", stderr(&g0));
    assert_eq!(stderr(&g0).trim_end(), "panic: boom: x too large\n  in <unknown>\n  ... repeated 2 more times");
    assert!(stderr(&g1).contains("  in outer at app.coil:9:11"), "{}", stderr(&g1));
}

/// A panic is reported as the packaged executable reports it, with the
/// frames, and the status is 1.
#[test]
fn a_panic_reports_and_fails() {
    let text = "use io::sync::println;\n\nfn get(Vec<int> v, int i) -> int {\n    return v[i];\n}\n\nfn main() {\n    let v: Vec<int> = [1, 2, 3];\n    let _ = println(\"before\");\n    let _ = get(v, 7);\n}\n";
    let out = run("panic", text, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(stdout(&out), "before\n");
    let err = stderr(&out);
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 3, "{err}");
    assert!(lines[0].starts_with("panic: index out of bounds at ") && lines[0].ends_with("app.coil:4:11"), "{err}");
    assert!(lines[1].starts_with("  in get at "), "{err}");
    assert!(lines[2].starts_with("  in main at ") && lines[2].ends_with("app.coil:10:12"), "{err}");
}

/// The arguments after `--` follow the file's path, and `exit` sets the
/// status.
#[test]
fn arguments_and_exit() {
    let text = "use io::sync::println;\nuse env::{args, exit};\n\nfn main() {\n    let a = match args() {\n        Result::Ok(v) => v,\n        Result::Err(_) => Vec::new(),\n    };\n    let i = 1;\n    while i < a.len() {\n        let _ = println(a[i]);\n        i = i + 1;\n    }\n    exit(a.len() + 40);\n}\n";
    let out = run("args", text, &["one", "two words"]);
    assert_eq!(out.status.code(), Some(43), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\ntwo words\n");
}

/// Strings, vectors and maps, whose natives are the runtime's bodies.
#[test]
fn collections_run() {
    let text = r#"use collections::map::HashMap;
use io::sync::println;
use string::format;
use text::Searchable;

fn main() {
    let v: Vec<int> = Vec::new();
    let i = 0;
    while i < 1000 {
        v.push(i * i);
        i = i + 1;
    }
    let m: HashMap<string, int> = HashMap::new();
    for x in v {
        m.insert(format("k%i", x % 97), x);
    }
    let words = "a b c".split(" ");
    let _ = println(format("%i %i %i %s", v.len(), m.len(), v[999], words[2] + "!"));
}
"#;
    let out = run("collections", text, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "1000 49 998001 c!\n");
}

/// OS threads and scoped tasks run on the Coil runtime's own scheduler.
#[test]
fn threads_and_tasks_run() {
    let text = r#"use io::sync::println;
use string::format;
use thread::{spawn, join};
use task::{scope, Scope, yield_now};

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
    let t = match spawn(fn () => work(100)) {
        Result::Ok(t) => t,
        Result::Err(_) => panic "no thread",
    };
    let r = scope(fn (Scope s) {
        let a = s.spawn(fn () => work(10));
        let b = s.spawn(fn () => work(20));
        return a.join().unwrap_or(0) + b.join().unwrap_or(0);
    });
    let _ = println(format("tasks %i", r.unwrap_or(-1)));
    let _ = println(format("thread %i", join(t).unwrap_or(-1)));
}
"#;
    let out = run("threads", text, &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "tasks 235\nthread 4950\n");
}

/// An archive runs on the Coil runtime too.
#[test]
fn an_archive_runs() {
    let (dir, file) = source("archive", "use io::sync::println;\n\nfn main() {\n    let _ = println(\"from the archive\");\n    panic \"done\";\n}\n");
    let archive = dir.join("app.ccoil");
    let built = roots(coil().arg("compile").arg(&file)).arg("-o").arg(&archive).output().expect("run coil compile");
    assert!(built.status.success(), "{}", stderr(&built));
    let out = coil().arg("run").arg(&archive).args(["--runtime", "coil"]).output().expect("run coil run");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from the archive\n");
    assert!(stderr(&out).starts_with("panic: done at "), "{}", stderr(&out));
}

/// `text` compiled to an archive with `flags`, and `coil run` of it (no
/// `--runtime`) with `run`, twice: compiled, then from the code cache. Both
/// on the Coil runtime.
fn run_compiled(dir: &std::path::Path, file: &std::path::Path, flags: &[&str], run: &[&str]) -> String {
    let archive = dir.join("app.ccoil");
    let built = roots(coil().arg("compile").arg(file)).args(["-A", "-o"]).arg(&archive).args(flags).output().expect("run coil compile");
    assert!(built.status.success(), "{}", stderr(&built));
    // The archive is all the run has.
    std::fs::remove_file(file).unwrap();
    let go = || {
        let out = coil().arg("run").arg(&archive).args(run).env("XDG_CACHE_HOME", dir.join("cache")).env("COIL_NATIVE_STATS", "1").output().expect("run coil run");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(!stderr(&out).contains("on the Rust runtime"), "{}", stderr(&out));
        out
    };
    let (first, second) = (go(), go());
    assert!(stderr(&first).contains("functions compiled on the Coil runtime"), "{}", stderr(&first));
    assert!(stderr(&second).contains("code from the cache, on the Coil runtime"), "{}", stderr(&second));
    assert_eq!(stdout(&first), stdout(&second));
    stdout(&first)
}

/// An archive with `extern fn`s runs on the Coil runtime, which calls them as
/// functions.
#[test]
fn an_archive_with_extern_fns_runs() {
    let text = "use io::sync::println;\nuse string::format;\n\nextern struct Point {\n    x: float,\n    y: float,\n};\n\n\
                extern fn scale(int x, float f) -> float {\n    return (x as float) * f;\n}\n\n\
                extern fn sum(Point p) -> float {\n    return p.x + p.y;\n}\n\n\
                extern fn greet(string name) -> string {\n    return \"hello \" + name;\n}\n\n\
                fn main() {\n    let _ = println(format(\"%f %f %s\", scale(4, 0.5), sum({ x: 1.0, y: 2.5 }), greet(\"archive\")));\n}\n";
    let (dir, file) = source("archive_exports", text);
    let out = run_compiled(&dir, &file, &[], &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out, "2.0 3.5 hello archive\n");
}

/// An archive keeps the library of each C function it calls, and `coil run`
/// opens it as the grants on its command line allow.
#[cfg(target_os = "linux")]
#[test]
fn an_archive_with_a_c_library_runs() {
    let text = "use io::sync::println;\nuse string::format;\n\nextern \"twice\" {\n    fn twice(int x) -> int;\n}\n\n\
                fn main() {\n    let _ = println(format(\"%i\", twice(21)));\n}\n";
    let (dir, file) = source("archive_library", text);
    std::fs::write(dir.join("twice.c"), "long long twice(long long x) { return 2 * x; }\n").unwrap();
    let cc = Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(dir.join("libtwice.so")).arg(dir.join("twice.c")).status();
    assert!(cc.is_ok_and(|s| s.success()));
    let search = dir.to_str().unwrap();
    let out = run_compiled(&dir, &file, &["--allow-dload", "twice"], &["--dload-trusted", "twice", "--ffi-search-path", search]);
    // `coil test` runs an archive too, from a directory of its own: the
    // library is the one next to the source.
    let test = dir.join("twice_test.coil");
    std::fs::write(&test, "extern \"twice\" {\n    fn twice(int x) -> int;\n}\n\ntest(\"calls C\") {\n    if twice(21) != 42 { raise \"wrong\"; }\n}\n").unwrap();
    let tested = coil().args(["test", "--allow-dload", "twice", "--dload-trusted", "twice"]).arg(&test).output().expect("run coil test");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out, "42\n");
    assert!(tested.status.success(), "{}", stderr(&tested));
}

/// An archive keeps which hooks its own memory strategy brings, and the
/// runtime calls them.
#[test]
fn an_archive_with_a_strategy_of_its_own_runs() {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mem/own_hooks.coil")).unwrap();
    let (dir, file) = source("archive_strategy", &text);
    let _ = run_compiled(&dir, &file, &["--allow-memory", "--memory", "own_hooks", "--include-tests"], &[]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the Coil runtime cannot run stops before it starts, and says how to
/// run it: a C library it would have to open.
#[test]
fn what_it_cannot_run_is_refused() {
    let text = "extern \"m_nowhere\" {\n    fn nowhere(int x) -> int;\n}\n\nfn main() {\n    let _ = nowhere(1);\n}\n";
    let out = run_flags("refused", text, &["--allow-dload", "m_nowhere"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).is_empty());
    let err = stderr(&out);
    assert!(err.contains("without `--runtime coil`"), "{err}");
}

/// Without `--runtime`, a program the Coil runtime refuses runs on the Rust
/// runtime after a note that says why, and its warnings show once. (The
/// Rust runtime then refuses to load the library, which is not pinned: its
/// panic shows the run got there.)
#[test]
fn a_refused_program_falls_back_with_a_note() {
    let text = "use io::{stdout, write};\nuse string::to_bytes;\n\nextern \"m_nowhere\" {\n    fn nowhere(int x) -> int;\n}\n\n\
                fn main() {\n    write(stdout(), to_bytes(\"ran\\n\"));\n    if false {\n        let _ = nowhere(1);\n    }\n}\n";
    let (dir, file) = source("fallback", text);
    let out = roots(coil().arg(&file)).args(["-A", "--allow-dload", "m_nowhere", "--no-build-cache"]).current_dir(&dir).output().expect("run coil");
    let _ = std::fs::remove_dir_all(&dir);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("note: running on the Rust runtime: "), "{err}");
    assert!(err.contains("FFI library `m_nowhere`"), "{err}");
    assert_eq!(err.matches("unused `Result` value").count(), 1, "{err}");
}

/// The Coil runtime is the default; `--runtime rust` warns that the Rust
/// runtime is deprecated.
#[test]
fn the_coil_runtime_is_the_default() {
    let (dir, file) = source("default", "use io::sync::println;\n\nfn main() {\n    let _ = println(\"hi\");\n}\n");
    let go = |flags: &[&str]| roots(coil().arg(&file)).arg("--no-build-cache").args(flags).env("COIL_NATIVE_STATS", "1").current_dir(&dir).output().expect("run coil");
    let default = go(&[]);
    let rust = go(&["--runtime", "rust"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!((stdout(&default), stdout(&rust)), ("hi\n".to_string(), "hi\n".to_string()));
    assert!(stderr(&default).contains("functions compiled on the Coil runtime"), "{}", stderr(&default));
    assert!(!stderr(&default).contains("deprecated"), "{}", stderr(&default));
    assert!(stderr(&rust).contains("`--runtime rust` is deprecated"), "{}", stderr(&rust));
    assert!(!stderr(&rust).contains("on the Coil runtime"), "{}", stderr(&rust));
}

/// The flag is for native code: the interpreter has no runtime to pick.
#[test]
fn the_interpreter_takes_no_runtime() {
    let (dir, file) = source("mir", "fn main() {}\n");
    let out = roots(coil().arg(&file)).args(["--mir", "--runtime", "coil"]).output().expect("run coil");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!out.status.success());
}

/// A second run of the same source takes the module from the code cache,
/// arguments and status as the first run's; `--no-build-cache` compiles.
#[test]
fn a_second_run_takes_the_cached_module() {
    let text = "use io::sync::println;\nuse env::{args, exit};\n\nfn main() {\n    let a = match args() {\n        Result::Ok(v) => v,\n        Result::Err(_) => Vec::new(),\n    };\n    let _ = println(a[a.len() - 1]);\n    exit(7);\n}\n";
    let (dir, file) = source("cached", text);
    let cache = dir.join("cache");
    let go = |extra: &[&str], last: &str| {
        let mut cmd = coil();
        roots(cmd.arg(&file)).args(["-A", "--runtime", "coil"]).args(extra).args(["--", last]);
        cmd.env("XDG_CACHE_HOME", &cache).env("COIL_NATIVE_STATS", "1").current_dir(&dir).output().expect("run coil")
    };
    let first = go(&[], "one");
    let second = go(&[], "two");
    let fresh = go(&["--no-build-cache"], "three");
    let _ = std::fs::remove_dir_all(&dir);
    for (out, last) in [(&first, "one"), (&second, "two"), (&fresh, "three")] {
        assert_eq!(out.status.code(), Some(7), "{}", stderr(out));
        assert_eq!(stdout(out), format!("{last}\n"));
    }
    assert!(stderr(&first).contains("functions compiled on the Coil runtime"), "{}", stderr(&first));
    assert!(stderr(&second).contains("code from the cache"), "{}", stderr(&second));
    assert!(stderr(&fresh).contains("functions compiled on the Coil runtime"), "{}", stderr(&fresh));
}

/// A program coil has not seen takes the functions it shares with an
/// earlier one from the cache: the runtime's, and after an edit its own.
/// What they run and report is as compiled, also when the cache is damaged.
#[test]
fn a_new_program_takes_the_functions_of_earlier_ones() {
    let text = |says: &str| {
        format!(
            "use io::sync::println;\nuse string::format;\n\n#[inline(never)]\nfn half(int n) -> int {{\n    return 100 / n;\n}}\n\n\
             fn main() {{\n    let _ = println(\"{says}\");\n    let v: Vec<int> = [5, 4, 0];\n    for n in v {{\n        let _ = println(format(\"%i\", half(n)));\n    }}\n}}\n"
        )
    };
    let (dir, _) = source("function_cache", "fn main() {}\n");
    let cache = dir.join("cache");
    let go = |name: &str, says: &str| {
        let file = dir.join(name);
        std::fs::write(&file, text(says)).unwrap();
        let out = roots(coil().arg(&file)).args(["--runtime", "coil"]).env("XDG_CACHE_HOME", &cache).env("COIL_BACKTRACE", "1").env("COIL_NATIVE_STATS", "1").current_dir(&dir).output().expect("run coil");
        let said = stderr(&out);
        assert_eq!(stdout(&out), format!("{says}\n20\n25\n"), "{said}");
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("panic: division by zero") && said.contains(&format!("in half at {name}:6:")) && said.contains(&format!("in main at {name}:13:")), "{said}");
        let counts = said.lines().find_map(|l| l.strip_prefix("native: ")?.strip_suffix(" new")).unwrap_or_else(|| panic!("no counts: {said}"));
        let (kept, made) = counts.split_once(" functions from the function cache, ").expect("counts");
        (kept.parse::<usize>().unwrap(), made.parse::<usize>().unwrap())
    };
    let (kept, all) = go("one.coil", "one");
    assert_eq!(kept, 0);
    let (kept, made) = go("other.coil", "another");
    assert!(kept > made * 10, "{kept} kept, {made} compiled");
    let file = std::fs::read_dir(cache.join("coil/code")).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|x| x == "funcs")).expect("the function cache");
    let mut bytes = std::fs::read(&file).unwrap();
    let at = bytes.len() / 2;
    bytes[at] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    assert_eq!(go("third.coil", "a third"), (0, all));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `coil test` runs each case as a program on the Coil
/// runtime: the report (passes, an `Err`'s text, a panic, the output shown)
/// is the Rust runtime's.
#[test]
fn coil_test_reports_as_on_the_rust_runtime() {
    let text = "use io::sync::println;\nuse tests::assert;\n\nstatic let seen: Vec<int> = Vec::new();\n\n\
                fn add(int a, int b) -> int {\n    return a + b;\n}\n\n\
                test(\"adds\") {\n    seen.push(1);\n    assert!(add(1, 2) == 3);\n    let _ = println(\"adds ran\");\n}\n\n\
                test(\"fails\") {\n    assert!(add(1, 2) == 4);\n}\n\n\
                test(\"panics\") {\n    let v: Vec<int> = Vec::new();\n    let _ = println(\"before\");\n    let _ = v[3];\n}\n\n\
                test(\"own statics\") {\n    assert!(seen.len() <= 1);\n}\n";
    let (dir, file) = source("coil_test", text);
    let go = |runtime: &[&str]| {
        let mut cmd = coil();
        cmd.arg("test");
        roots(&mut cmd).arg(&file).args(["--seed", "7", "--show-output"]).args(runtime);
        cmd.current_dir(&dir).output().expect("run coil test")
    };
    let rust = go(&["--runtime", "rust"]);
    let coil = go(&[]);
    let _ = std::fs::remove_dir_all(&dir);
    // `coil test` reports on stderr; the time a run took is its own.
    let report = |out: &Output| stderr(out).lines().filter(|l| !l.starts_with("test result")).map(str::to_owned).collect::<Vec<_>>().join("\n");
    assert_eq!(coil.status.code(), Some(1), "{}", stderr(&coil));
    assert_eq!(report(&coil), report(&rust));
    assert!(stderr(&coil).contains("failed: Assertion: 'add(1, 2) == 4' failed"), "{}", stderr(&coil));
    assert!(stderr(&coil).contains("test result: FAILED. 2 passed; 2 failed; 4 total"), "{}", stderr(&coil));
}

/// `coil test --coverage` counts the lines a case runs, also of a case that
/// panics; a file with no case and no `main` runs its static initializers;
/// a doc example passes, fails or panics as its fence says.
#[test]
fn coil_test_covers_lines_statics_and_doc_examples() {
    let (dir, _) = source("coil_test_parts", "fn main() {}\n");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::create_dir_all(project.join("tests")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
    write(
        "src/m.coil",
        "/// ```\n/// use m::part;\n/// let _ = part(4);\n/// ```\n/// ```should_panic\n/// use m::part;\n/// let _ = part(0);\n/// ```\n/// ```\n/// use m::part;\n/// let _ = part(0);\n/// ```\n\
         #[inline(never)]\nfn part(int n) -> int {\n    if n > 100 {\n        return 1;\n    }\n    return 100 / n;\n}\n",
    );
    write("tests/ok.coil", "use m::part;\n\ntest(\"parts\") {\n    if part(4) != 25 { raise \"wrong\"; }\n}\n\ntest(\"panics\") {\n    let _ = part(0);\n}\n");
    write("tests/statics.coil", "static let fine: int = 5;\n");
    write("tests/bad_static.coil", "use m::part;\n\nstatic let bad: int = part(0);\n");
    let mut cmd = coil();
    cmd.arg("test");
    let out = roots(&mut cmd).args(["--coverage", "--no-shuffle", "--root", "src", "tests"]).current_dir(&project).output().expect("run coil test");
    let said = stderr(&out);
    let lcov = std::fs::read_to_string(project.join("target/coverage/lcov.info")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let hits = |line: u32| lcov.lines().find_map(|l| l.strip_prefix(&format!("DA:{line},"))?.parse::<u64>().ok());
    // Both cases reach line 15 and 18, and none line 16.
    assert!(hits(15) >= Some(2) && hits(16) == Some(0) && hits(18) >= Some(2), "{lcov}\n{said}");
    // Passing: `parts`, `statics.coil`, the first two examples.
    assert!(said.contains("4 passed; 3 failed; 7 total"), "{said}");
    assert!(said.contains("bad_static.coil") && said.contains("division by zero"), "{said}");
}

/// A thread's copy of the statics runs no `drop` of the spawner's objects,
/// whose `drop` would close a handle the spawner still uses (#3681); what
/// the thread itself makes and puts there does.
#[test]
fn a_thread_does_not_drop_the_spawners_statics() {
    let out = run("thread_statics", "use io::sync::println;\nuse string::format;\nuse thread::{join, spawn};\n\nclass Res {\n    pub id: int,\n}\n\nimpl Res {\n    fn drop() {\n        let _ = println(format(\"drop %i\", self.id));\n    }\n}\n\nenum Held {\n    Empty,\n    One(Res),\n}\n\nstatic let held: Vec<Res> = Vec::new();\n\nstatic let own: Vec<Held> = Vec::new();\n\nfn job(int n) -> int {\n    own.push(Held::One(new Res(n)));\n    return own.len();\n}\n\nfn main() {\n    held.push(new Res(7));\n    match spawn(job, 2) {\n        Result::Ok(t) => {\n            let _ = join(t);\n        },\n        Result::Err(_) => {},\n    }\n    let _ = println(\"thread ended\");\n}\n", &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "drop 2\nthread ended\ndrop 7\n");
}
