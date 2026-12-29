//! A panic in a callee that HIR inlining spliced into its caller still has
//! a frame of its own (#2578): every opt level prints the `-O0` backtrace,
//! on native code and on the wasm engine, from source and from a
//! `.ccoil` archive. Each op's location names the inline scope it came
//! from (callee, call site, parent scope), and the report expands it.

use std::path::{Path, PathBuf};
use std::process::Command;

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn coil() -> Command {
    let mut cmd = Command::new(coil_bin());
    // An explicit `panic` prints its frames only with this.
    cmd.env("COIL_BACKTRACE", "1");
    cmd
}

fn with_roots(cmd: &mut Command) -> &mut Command {
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil-inline-frames-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The panic report in `stderr`: its `panic:` line and the frames after it.
fn report(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let start = text.find("panic:").unwrap_or_else(|| panic!("no panic in:\n{text}"));
    text[start..].lines().take_while(|l| l.starts_with("panic:") || l.starts_with("  ")).collect::<Vec<_>>().join("\n")
}

/// `file` run from source at `-O opt`, on the wasm engine when `wasm`.
fn run_source(file: &Path, opt: &str, wasm: bool) -> String {
    let mut cmd = coil();
    cmd.args(["-O", opt, "--fold-calls", "off", "--auto-par", "off", "--no-build-cache"]);
    if wasm {
        cmd.args(["--engine", "wasm"]);
    }
    let out = with_roots(&mut cmd).arg(file).output().expect("spawn coil");
    assert!(!out.status.success(), "{} -O{opt} wasm={wasm}: expected a panic", file.display());
    report(&out.stderr)
}

/// `file` compiled to a `.ccoil` at `-O opt`, then run.
fn run_archive(file: &Path, opt: &str) -> String {
    let archive = file.with_extension(format!("O{opt}.ccoil"));
    let mut compile = coil();
    compile.args(["compile", "-O", opt, "--fold-calls", "off", "--auto-par", "off"]);
    let out = with_roots(&mut compile).arg(file).arg("-o").arg(&archive).output().expect("spawn coil compile");
    assert!(out.status.success(), "compile -O{opt}: {}", String::from_utf8_lossy(&out.stderr));
    let out = coil().arg("run").arg(&archive).output().expect("spawn coil run");
    assert!(!out.status.success(), "{} -O{opt}: expected a panic", archive.display());
    report(&out.stderr)
}

/// Every level, engine and the archive print the `-O0` report, which
/// names each of `frames` (innermost first) with a location.
fn same_trace_everywhere(name: &str, src: &str, frames: &[&str]) {
    let dir = scratch(name);
    let file = dir.join(format!("{name}.coil"));
    std::fs::write(&file, src).expect("write source");
    let want = run_source(&file, "0", false);
    let names: Vec<&str> = want.lines().skip(1).map(|l| l.trim_start().trim_start_matches("in ").split(" at ").next().unwrap_or("")).collect();
    assert_eq!(names, frames, "{name} -O0:\n{want}");
    assert!(want.lines().skip(1).all(|l| l.contains(" at ")), "{name} -O0 has a frame with no location:\n{want}");
    for opt in ["0", "1", "2", "3"] {
        for wasm in [false, true] {
            assert_eq!(run_source(&file, opt, wasm), want, "{name} -O{opt} wasm={wasm}");
        }
    }
    for opt in ["0", "2"] {
        assert_eq!(run_archive(&file, opt), want, "{name} archive -O{opt}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const LANETRAP: &str = "use io::{stdout, write};
use string::to_bytes;

fn boom(int i) -> int {
    return 100 / (i - 1000);
}

fn run(int a, int b) -> int {
    let total = 0;
    for i in a..b {
        total = total ^ boom(i);
    }
    return total;
}

fn main() {
    let r = run(0, 5000);
    let _ = write(stdout(), to_bytes(r.show()));
}
";

/// The issue's program: `boom` is inlined into `run`'s loop from `-O1` on.
#[test]
fn an_inlined_callee_has_its_frame() {
    let dir = scratch("lanetrap");
    let file = dir.join("lanetrap.coil");
    std::fs::write(&file, LANETRAP).expect("write source");
    let want = "panic: division by zero at lanetrap.coil:5:11
  in boom at lanetrap.coil:5:11
  in run at lanetrap.coil:11:24
  in main at lanetrap.coil:17:12";
    for opt in ["0", "1", "2", "3"] {
        for wasm in [false, true] {
            let got = run_source(&file, opt, wasm);
            assert_eq!(got.replace(&format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR), ""), want, "-O{opt} wasm={wasm}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nested_inlined_callees_have_nested_frames() {
    same_trace_everywhere(
        "nested",
        "use io::{stdout, write};
use string::to_bytes;

fn d(int i) -> int {
    return 100 / (i - 1000);
}

fn c(int i) -> int {
    return d(i + 1) + 1;
}

fn b(int i) -> int {
    return c(i * 1) + 2;
}

fn run(int n) -> int {
    let total = 0;
    for i in 0..n {
        total = total ^ b(i);
    }
    return total;
}

fn main() {
    let _ = write(stdout(), to_bytes(run(5000).show()));
}
",
        &["d", "c", "b", "run", "main"],
    );
}

#[test]
fn an_inlined_method_has_its_frame() {
    same_trace_everywhere(
        "method",
        "use io::{stdout, write};
use string::to_bytes;

class Table {
    pub cells: Vec<int>,
}

impl Table {
    pub fn at(int i) -> int {
        return self.cells[i];
    }
}

fn sum(Table t, int n) -> int {
    let s = 0;
    for i in 0..n {
        s = s + t.at(i);
    }
    return s;
}

fn main() {
    let t = new Table(cells: [1, 2, 3]);
    let _ = write(stdout(), to_bytes(sum(t, 5).show()));
}
",
        &["Table::at", "sum", "main"],
    );
}

#[test]
fn an_inlined_lambda_has_its_frame() {
    same_trace_everywhere(
        "lambda",
        "use io::{stdout, write};
use string::to_bytes;

fn run(int n) -> int {
    let f = fn (int x) => 100 / (x - 7);
    let s = 0;
    for i in 0..n {
        s = s + f(i);
    }
    return s;
}

fn main() {
    let _ = write(stdout(), to_bytes(run(10).show()));
}
",
        &["run::<lambda@83>", "run", "main"],
    );
}

/// A loop of four trips the optimizer unrolls.
#[test]
fn an_inlined_callee_in_an_unrolled_loop_has_its_frame() {
    same_trace_everywhere(
        "unrolled",
        "use io::{stdout, write};
use string::to_bytes;

fn step(int i) -> int {
    return 12 / (3 - i);
}

fn run() -> int {
    let s = 0;
    for i in 0..4 {
        s = s + step(i);
    }
    return s;
}

fn main() {
    let _ = write(stdout(), to_bytes(run().show()));
}
",
        &["step", "run", "main"],
    );
}

/// A `while` loop the optimizer rotates, an index out of bounds.
#[test]
fn an_inlined_index_out_of_bounds_has_its_frame() {
    same_trace_everywhere(
        "bounds",
        "use io::{stdout, write};
use string::to_bytes;

fn get(Vec<int> v, int i) -> int {
    return v[i] * 2;
}

fn run(Vec<int> v) -> int {
    let s = 0;
    let i = 0;
    while i <= v.len() {
        s = s + get(v, i);
        i = i + 1;
    }
    return s;
}

fn main() {
    let _ = write(stdout(), to_bytes(run([1, 2, 3]).show()));
}
",
        &["get", "run", "main"],
    );
}

/// Two splices of one method at two calls: the panic names the call that
/// panicked, not the first one (#2868; the wasm engine shared one site per
/// span and lost the second splice's scope).
#[test]
fn a_method_inlined_at_two_calls_names_the_second_call() {
    same_trace_everywhere(
        "twocalls",
        "use io::sync::println;

class Ring {
    items: Vec<int>,
}

impl Ring {
    pub fn strict(int i) -> int {
        return self.items[i];
    }
}

fn main() {
    let r = new Ring([1, 2]);
    let _ = println(r.strict(1).show());
    let _ = println(r.strict(5).show());
}
",
        &["Ring::strict", "main"],
    );
}

/// An index out of bounds inside a call's argument reports the index's
/// own column at every level, as a division does (#2858).
#[test]
fn an_index_in_a_call_argument_reports_its_own_column() {
    let dir = scratch("oobcol");
    let file = dir.join("oobcol.coil");
    std::fs::write(&file, "use io::sync::println;\nuse string::format;\n\nfn main() {\n    let v = [1, 2, 3];\n    let k = v.len();\n    let _ = println(format(\"%i\", v[k]));\n}\n").expect("write source");
    for opt in ["0", "2"] {
        for wasm in [false, true] {
            let got = run_source(&file, opt, wasm);
            assert!(got.starts_with("panic: index out of bounds at ") && got.lines().next().unwrap().ends_with("oobcol.coil:7:33"), "-O{opt} wasm={wasm}:\n{got}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A resume of a finished generator inside a call's argument reports the
/// `resume`'s column at every level (#2858).
#[test]
fn a_resume_in_a_call_argument_reports_its_own_column() {
    let dir = scratch("resumecol");
    let file = dir.join("resumecol.coil");
    std::fs::write(&file, "use io::sync::println;\nuse string::format;\n\ngen fn g(int n) -> coroutine<int> {\n    yield n;\n}\n\nfn main() {\n    let h = g(3);\n    let _ = println(format(\"%i\", (resume h).expect_yield()));\n    let _ = resume h;\n    let _ = println(format(\"%i\", (resume h).expect_yield()));\n}\n").expect("write source");
    for opt in ["0", "2"] {
        for wasm in [false, true] {
            let got = run_source(&file, opt, wasm);
            assert!(got.lines().next().unwrap().ends_with("resumecol.coil:12:34"), "-O{opt} wasm={wasm}:\n{got}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A generic's per-type clone is named by its source item in the trace,
/// at every level (#2867: `-O0` printed `nth$mono$84$0`).
#[test]
fn a_generic_clone_frame_has_its_source_name() {
    same_trace_everywhere(
        "clonename",
        "use io::sync::println;

fn nth<T>(Vec<T> xs, int i) -> T {
    return xs[i];
}

fn main() {
    let _ = println(nth([1, 2], 1).show());
    let _ = println(nth([1, 2], 5).show());
}
",
        &["nth", "main"],
    );
}

/// Another module's generic method at a type that module does not know
/// runs through a stub that calls the shared body: the trace has one frame
/// for it, named as written, the trace `--clone-budget 0` prints (#2867).
#[test]
fn a_clone_stub_adds_no_frame() {
    let dir = scratch("stub");
    std::fs::write(
        dir.join("s3m_r.coil"),
        "class Ring<T> {
    items: Vec<T>,
}

impl Ring<T> {
    pub static fn of(Vec<T> xs) -> Ring<T> {
        return new Ring(xs);
    }

    pub fn strict(int i) -> T {
        return self.items[i];
    }
}
",
    )
    .expect("write module");
    let file = dir.join("stub.coil");
    std::fs::write(
        &file,
        "use io::sync::println;
use s3m_r::Ring;

class Loc {
    pub k: int,
}

fn main() {
    let r = Ring::of([new Loc(1), new Loc(2)]);
    let _ = println(r.strict(1).k.show());
    let _ = println(r.strict(5).k.show());
}
",
    )
    .expect("write main");
    let run = |extra: &[&str]| {
        let mut cmd = coil();
        cmd.args(["--no-build-cache", "--root"]).arg(&dir).args(extra);
        let out = with_roots(&mut cmd).arg(&file).output().expect("spawn coil");
        report(&out.stderr).replace(&format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR), "")
    };
    let want = run(&["--clone-budget", "0"]);
    assert_eq!(want.lines().skip(1).map(|l| l.trim_start().split(" at ").next().unwrap_or("")).collect::<Vec<_>>(), ["in s3m_r::Ring::strict", "in main"], "{want}");
    for extra in [&[][..], &["--engine", "wasm"], &["-O", "0"]] {
        assert_eq!(run(extra), want, "{extra:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_explicit_panic_in_a_callee_has_its_frame() {
    same_trace_everywhere(
        "explicit",
        "use io::{stdout, write};
use string::to_bytes;

fn check(int i) -> int {
    if i == 3 {
        panic(\"three\");
    }
    return i * 2;
}

fn run(int n) -> int {
    let s = 0;
    for i in 0..n {
        s = s + check(i);
    }
    return s;
}

fn main() {
    let _ = write(stdout(), to_bytes(run(5).show()));
}
",
        &["check", "run", "main"],
    );
}

/// Partial inlining: the panicking arm is cut out of `check` into a cold
/// helper and the rest of `check` is spliced into `run`. The helper's
/// frame is `check`'s.
#[test]
fn a_panic_in_a_cold_arm_cut_out_of_an_inlined_callee_has_its_frame() {
    same_trace_everywhere(
        "cold",
        "use io::{stdout, write};
use string::to_bytes;

fn check(int i) -> int {
    if i == 3 {
        let k = i * 7 + 1;
        panic(\"bad \" + k.show());
    }
    return i * 2;
}

fn run(int n) -> int {
    let s = 0;
    for i in 0..n {
        s = s + check(i);
    }
    return s;
}

fn main() {
    let _ = write(stdout(), to_bytes(run(5).show()));
}
",
        &["check", "run", "main"],
    );
}

/// Another module's callees: a function, a generic function's clone and
/// a generic class's method clone. Their spliced code takes the call's span
/// for the planner, and keeps its own place, in its own file, for the
/// report (#2666): every level prints the `-O0` report.
#[test]
fn inlined_callees_of_another_module_have_their_lines() {
    let dir = scratch("module");
    std::fs::write(
        dir.join("helper.coil"),
        "fn boom(int i) -> int {
    return 100 / (i - 1000);
}

fn pick<T>(Vec<T> v, int i) -> T {
    return v[i];
}

class Cell<T> {
    pub items: Vec<T>,
}

impl Cell<T> {
    pub fn get(int i) -> T {
        return self.items[i];
    }
}

trait Each<V> {
    type Item;

    fn sum_of(V xs, int from, Item -> int f) -> int {}
}

impl Each for Vec<T> {
    type Item = T;

    pub fn sum_of(Vec<T> xs, int from, T -> int f) -> int {
        let sum = 0;
        let i = 0;
        while i < 3 {
            sum = sum + f(xs[from + i]);
            i = i + 1;
        }
        return sum;
    }
}
",
    )
    .expect("write helper");
    let main = |body: &str| {
        format!(
            "use io::{{stdout, write}};
use string::to_bytes;
use helper::{{boom, pick, Cell, Each}};

fn run(Vec<int> v, Cell<int> c, int n) -> int {{
    let total = 0;
    for i in 0..n {{
        total = total ^ {body};
    }}
    return total;
}}

fn main() {{
    let c = new Cell(items: [1, 2]);
    let v: Vec<int> = [1, 2, 3];
    let _ = write(stdout(), to_bytes(run(v, c, 5000).show()));
}}
"
        )
    };
    let run = |file: &Path, opt: &str, wasm: bool| {
        let mut cmd = coil();
        cmd.args(["-O", opt, "--fold-calls", "off", "--auto-par", "off", "--no-build-cache", "--root"]).arg(&dir);
        if wasm {
            cmd.args(["--engine", "wasm"]);
        }
        let out = with_roots(&mut cmd).arg(file).output().expect("spawn coil");
        report(&out.stderr).replace(&format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR), "")
    };
    for (name, body, callee) in [
        ("function", "boom(i)", "in helper::boom at helper.coil:2:11"),
        ("clone", "pick(v, i)", "in helper::pick at helper.coil:6:11"),
        ("method", "c.get(i)", "in helper::Cell::get at helper.coil:15:15"),
        // A method that takes a lambda, spliced with it (#3727): a trap in
        // the method's loop, and one in the lambda, in this file.
        ("callback", "v.sum_of(i, fn (int x) => x + 1)", "in Each__Vec<T>__sum_of at helper.coil:32:26"),
        ("lambda", "v.sum_of(0, fn (int x) => 6 / (x - 2))", "in run::<lambda@209> at lambda.coil:8:50"),
    ] {
        let file = dir.join(format!("{name}.coil"));
        std::fs::write(&file, main(body)).expect("write main");
        let want = run(&file, "0", false);
        assert_eq!(want.lines().nth(1), Some(format!("  {callee}").as_str()), "{name} -O0:\n{want}");
        for opt in ["1", "2", "3"] {
            for wasm in [false, true] {
                assert_eq!(run(&file, opt, wasm), want, "{name} -O{opt} wasm={wasm}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A method whose body is one index, inlined in place as a host call's
/// argument: the index node keeps the method's frame (#2887).
#[test]
fn a_method_inlined_in_place_keeps_its_frame() {
    same_trace_everywhere(
        "in_place",
        "use io::{stdout, write};
use string::to_bytes;

class Ring {
    items: Vec<int>,
}

impl Ring {
    pub fn strict(int i) -> int {
        return self.items[i];
    }
}

fn main() {
    let r = new Ring([1, 2]);
    let _ = write(stdout(), to_bytes(r.strict(5).show()));
}
",
        &["Ring::strict", "main"],
    );
}
