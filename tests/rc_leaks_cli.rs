//! `COIL_RC_LEAKS=1`: a heap that goes away names on stderr what counts left
//! in it. These programs leave nothing.

use std::process::Command;

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

/// Run `main.coil` (with the other `files` beside it) with the leak report
/// on; its stderr.
fn run_with_leak_report(test: &str, files: &[(&str, &str)]) -> String {
    run_with_leak_report_flags(test, files, &[], &[])
}

/// [`run_with_leak_report`] with `flags` before the file and `env` set.
fn run_with_leak_report_flags(test: &str, files: &[(&str, &str)], flags: &[&str], env: &[(&str, &str)]) -> String {
    let dir = std::env::temp_dir().join(format!("coil_rc_leaks_{test}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    for (name, text) in files {
        std::fs::write(dir.join(name), text).expect("write source");
    }
    let out = Command::new(coil_bin())
        .env("COIL_RC_LEAKS", "1")
        .envs(env.iter().copied())
        .args(flags)
        .arg("--root")
        .arg(&dir)
        .arg("-A")
        .arg(dir.join("main.coil"))
        .output()
        .expect("spawn coil");
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "coil failed: {stderr}");
    stderr
}

/// A macro call runs `fn(string input) -> string` on a compile-time
/// isolate: the input the host made and the text it read back are freed.
#[test]
fn a_macro_expansion_frees_its_input_and_output() {
    let stderr = run_with_leak_report("macro", &[
        (
            "mm.coil",
            "use macro::{Code, Expr};\nmacro m(Expr c) -> Code {\n    return quote expr { ${c} };\n}\n",
        ),
        ("main.coil", "use mm::m;\nfn main() { let x = m!(3); }\n"),
    ]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A value stored into a place of its own object is its old value (#2880),
/// also where the local is not read again (#3534): the store must not move
/// the object into itself, which made a cycle the counts never freed.
#[test]
fn a_value_stored_into_its_own_object_is_freed() {
    let stderr = run_with_leak_report("own_object", &[(
        "main.coil",
        "class Node {\n    pub v: int,\n    pub next: Option<Node>,\n}\n\n\
         class Holder {\n    pub items: Vec<Holder>,\n    pub n: int,\n}\n\n\
         fn field() {\n    let a = new Node(1, Option::None);\n    a.next = Option::Some(a);\n}\n\n\
         fn branch() {\n    let a = new Node(1, Option::None);\n    a.next = if a.v > 0 { Option::Some(a) } else { Option::None };\n}\n\n\
         fn element() {\n    let h = new Holder(Vec::new(), 1);\n    h.items.push(new Holder(Vec::new(), 2));\n    h.items[0] = h;\n}\n\n\
         fn main() {\n    field();\n    branch();\n    element();\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A generic Result may carry an object on the error path. Its scalar
/// success value must survive MIR return without an object count operation.
#[test]
fn scalar_thread_results_return_through_mir() {
    for (name, source) in [
        ("blocking_arg", include_str!("tasks/blocking_with_boxed_arg.coil")),
        ("thread_float", include_str!("tasks/thread_float_values.coil")),
    ] {
        let stderr = run_with_leak_report_flags(name, &[("main.coil", source)], &["test", "--engine", "wasm"], &[]);
        assert!(!stderr.contains("coil rc-leaks"), "{name}: {stderr}");
    }
}

/// A fork-join auto-par makes on the wasm engine runs its arms in a steal
/// epoch, which logs counts: an object born there whose logged changes
/// sum to nothing (a spawn's result, read and dropped) is freed at the
/// epoch's end.
#[test]
fn auto_par_forks_free_what_their_epochs_made() {
    let stderr = run_with_leak_report_flags(
        "auto_par",
        &[(
            "main.coil",
            "fn fib(int n) -> int {\n    if n < 2 {\n        return n;\n    }\n    return fib(n - 1) + fib(n - 2);\n}\n\
             fn main() { let x = fib(22); }\n",
        )],
        &["--engine", "wasm", "--auto-par", "on"],
        &[("COIL_MAX_WORKER_THREADS", "4")],
    );
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// Comptime call folding runs a call with constant arguments on a
/// compile-time isolate: the string it returns is freed once its text is
/// read.
#[test]
fn a_folded_call_frees_the_string_it_returns() {
    let stderr = run_with_leak_report("fold", &[(
        "main.coil",
        "fn label(int n) -> string {\n    let s = \"n\";\n    return s + \"!\";\n}\n\
         #[inline(never)]\nfn check() -> bool {\n    return label(4) == \"n!\";\n}\n\
         fn main() { let x = check(); }\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// What a static holds when the program ends is the program's for its
/// whole life: the report leaves it out.
#[test]
fn what_statics_hold_at_exit_is_not_a_leak() {
    let stderr = run_with_leak_report("statics", &[(
        "main.coil",
        "static let items: Vec<string> = Vec::new();\n\
         fn main() {\n    for i in 0..3 {\n        items.push(\"x\" + \"y\");\n    }\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A generator owns the arguments its coroutine was made with, also one
/// its body never reads: that one is released as the body starts.
#[test]
fn a_generator_releases_an_argument_it_never_reads() {
    let stderr = run_with_leak_report("gen_unread", &[(
        "main.coil",
        "class Box {\n    pub n: int,\n}\n\ngen fn one(Box b) {\n    yield 1;\n}\n\n\
         fn main() {\n    let t = 0;\n    for v in one(new Box(1)) {\n        t += v;\n    }\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A call through a function value whose result moves as two words, to a
/// callee with no two-word twin, gets the result's box and reads the two
/// words from it: the box is freed after.
#[test]
fn a_value_call_frees_the_box_it_reads_two_words_from() {
    let stderr = run_with_leak_report("unpair", &[(
        "main.coil",
        "fn keep<T>(T x) -> T {\n    return x;\n}\n\n\
         fn main() {\n    let k: fn((int, int)) -> (int, int) = keep;\n    let (a, b) = k((5, 6));\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A root pins its value until `unroot`; the handle it leaves empty goes
/// with its last owner.
#[test]
fn an_unrooted_root_is_freed() {
    let stderr = run_with_leak_report("unroot", &[(
        "main.coil",
        "use gc::{root, get, unroot};\n\nclass Box {\n    pub n: int,\n}\n\n\
         fn main() {\n    let r = root(new Box(1));\n    let _ = get(r);\n    let _ = unroot(r);\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A partial application of a partial is a new function value the call
/// hands back owned, and freed with its last owner.
#[test]
fn a_partial_of_a_partial_is_freed() {
    let stderr = run_with_leak_report("partial", &[(
        "main.coil",
        "fn add3(int a, int b, int c) -> int {\n    return a + b + c;\n}\n\n\
         fn main() {\n    let p = add3(1);\n    let q = p(2);\n    let x = q(3);\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// Over-application calls the function the declared arguments return
/// with the rest: that function is freed after.
#[test]
fn over_application_frees_the_function_in_between() {
    let stderr = run_with_leak_report("over_app", &[(
        "main.coil",
        "fn curried() -> int -> int -> int {\n    return fn (int a) => fn (int b) use (a) => a * 10 + b;\n}\n\n\
         #[inline(never)]\nfn at2(int -> int -> int f) -> int {\n    return f(1, 2);\n}\n\n\
         fn main() {\n    let x = at2(curried());\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A static's value from the compile-time snapshot lives as long as the
/// program, and so does what a test job writes into it.
#[test]
fn what_a_test_writes_into_a_snapshot_static_is_not_a_leak() {
    let stderr = run_with_leak_report_flags(
        "snapshot_static",
        &[(
            "main.coil",
            "use tests::assert;\n\nclass Node {\n    pub v: int,\n}\n\nstatic let nodes: Vec<Node> = Vec::new();\n\n\
             test(\"push\") {\n    nodes.push(new Node(1));\n    assert!(nodes.len() == 1);\n}\n",
        )],
        &["test"],
        &[],
    );
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A `defer use (mut s)` keeps `s` in a home where the cleanup pad finds
/// it: the home owns each word written to it until the next write, and the
/// last until the frame ends, by a return or after its pad's `defer`s.
#[test]
fn a_defer_home_releases_the_words_written_to_it() {
    let stderr = run_with_leak_report_flags(
        "defer_home",
        &[(
            "main.coil",
            "use tests::assert;\nuse task::{scope, Scope};\n\n\
             fn nested() -> string {\n    let s = \"\";\n    {\n        defer use (mut s) {\n            s = s + \"inner,\";\n        }\n    }\n    return s;\n}\n\n\
             fn unwinds() -> int {\n    let s = \"a\";\n    {\n        defer use (mut s) {\n            s = s + \"b\";\n        }\n        s = s + \"c\";\n        if s.len() > 0 {\n            panic \"unwinds\";\n        }\n    }\n    return s.len();\n}\n\n\
             test(\"returns\") {\n    assert!(nested() == \"inner,\");\n}\n\n\
             test(\"unwinds\") {\n    let r = scope(fn (Scope sc) {\n        let _ = sc.spawn(unwinds);\n        0\n    });\n    assert!(r.is_err());\n}\n",
        )],
        &["test"],
        &[],
    );
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// Even when the join reports a panic, the worker owes its own
/// argument counts after the callback and deferred sends have unwound.
#[test]
fn panicking_workers_release_their_argument_handles() {
    for (name, source) in [
        ("panic_mutex", include_str!("tasks/lock_callbacks_release.coil")),
        ("panic_sender", include_str!("tasks/thread_worker_panic_runs_defer.coil")),
    ] {
        let stderr = run_with_leak_report_flags(name, &[("main.coil", source)], &["test"], &[]);
        assert!(!stderr.contains("coil rc-leaks"), "{name}: {stderr}");
    }
}

/// A coroutine hands its resumer each word it yields, and the one it
/// returns, with an owner: the resumer's.
#[test]
fn a_resumer_owns_what_a_generator_yields_and_returns() {
    let stderr = run_with_leak_report("gen_handover", &[(
        "main.coil",
        "fn half(int n) -> Result<int, string> {\n    if n % 2 != 0 {\n        return Result::Err(\"odd\");\n    }\n    return Result::Ok(n / 2);\n}\n\n\
         gen fn q(int n) -> coroutine<unit, unit, Result<int, string>> {\n    let h = half(n)?;\n    return h + 100;\n}\n\n\
         gen fn words() {\n    yield \"a\" + \"b\";\n    yield \"c\" + \"d\";\n}\n\n\
         fn main() {\n    let h = q(8);\n    let r = (resume h).expect_return();\n    let n = 0;\n    for w in words() {\n        n += w.len();\n    }\n}\n",
    )]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// A program with a resource, strings and rings of its own leaves nothing.
#[test]
fn a_clean_program_leaves_nothing() {
    let main = "use gc::collect;\n\nstatic let closed: int = 0;\n\n\
                class File {\n    pub fd: int,\n}\n\n\
                impl File {\n    fn drop() {\n        closed = closed + 1;\n    }\n}\n\n\
                class Holder {\n    pub file: File,\n}\n\n\
                class Node {\n    pub next: Option<Node>,\n    pub n: int,\n}\n\n\
                #[inline(never)]\nfn litter(int n) -> int {\n    let total = 0;\n    let i = 0;\n    while i < n {\n        \
                let h = new Holder(new File(i));\n        let s = \"item \" + i.show();\n        \
                let node = new Node(Option::Some(new Node(Option::None, i)), i);\n        \
                total = total + h.file.fd + s.len() + node.n;\n        i += 1;\n    }\n    return total;\n}\n\n\
                fn main() {\n    let t = litter(500);\n    collect();\n    let kept = [new Node(Option::None, t)];\n}\n";
    let stderr = run_with_leak_report("clean", &[("main.coil", main)]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// The child cannot unwind after root panic. Its helper and entry each
/// own counted scalar instances. Shutdown runs their callbacks before
/// discarding the stopped stack and its scheduler record.
#[test]
fn blocked_native_child_releases_finalized_homes_on_root_panic() {
    for notify in [false, true] {
        stopped_child(notify);
    }
}

fn stopped_child(notify: bool) {
    let dir = std::env::temp_dir().join(format!("coil_blocked_main_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.coil");
    let source = include_str!("stopped_child.coil.in");
    let signal = if notify { "task_cond_notify(key); collect();" } else { "" };
    std::fs::write(&file, source.replace("// SIGNAL", signal)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coil"));
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.env("COIL_RC_LEAKS", "1").arg("--no-build-cache").arg(&file).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("panic: main stopped"), "{err}");
    assert!(!err.contains("coil rc-leaks"), "{err}");
    let mut ids = String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, ["1", "10", "100"]);
}

/// A second name for an object a `mut` borrow writes in place is a copy the
/// share makes (the borrow pins the object), and the frame owns that copy:
/// one only read, or never read, is freed (#3618).
#[test]
fn a_share_of_a_pinned_object_frees_its_copy() {
    let programs = [
        (
            "dead_names",
            "fn main() {\n    let a: Vec<int> = [1, 2];\n    let b = mut a;\n    let c = a;\n    let d = b;\n}\n",
        ),
        (
            "read_borrow",
            "fn main() {\n    let a: Vec<int> = [1, 2];\n    let b = mut a;\n    let c = a;\n    let n = b.len();\n}\n",
        ),
        (
            "read_copy",
            "fn main() {\n    let a: Vec<int> = [1, 2];\n    let b = mut a;\n    let c = a;\n    let n = c.len();\n    b.push(3);\n}\n",
        ),
        (
            "through_call",
            "fn id(Vec<int> v) -> Vec<int> {\n    return v;\n}\n\n\
             fn main() {\n    let a: Vec<int> = [1, 2];\n    let b = mut a;\n    let c = id(a);\n    let d = b;\n}\n",
        ),
    ];
    for (name, source) in programs {
        for flags in [&[][..], &["-O0"][..], &["--engine", "wasm"][..]] {
            let stderr = run_with_leak_report_flags(name, &[("main.coil", source)], flags, &[]);
            assert!(!stderr.contains("coil rc-leaks"), "{name} {flags:?}: {stderr}");
        }
    }
}

/// A folded call that panics (here an overflow inside a generic call in a
/// loop) is dropped with the compile-time isolate it ran on: what it made
/// before it stopped is not a leak (#3633).
#[test]
fn a_folded_call_that_panics_leaves_nothing_counted() {
    let source = "class P {\n    pub a: int,\n    pub v: Vec<int>,\n}\n\n\
                  trait Weigh<S> {\n    fn weight(S x) -> int;\n}\n\n\
                  impl Weigh for P {\n    pub fn weight(P p) -> int {\n        return p.a - 9223372036854775807;\n    }\n}\n\n\
                  fn wmax<T: Weigh>(T a, T b) -> T {\n    if a.weight() >= b.weight() {\n        return a;\n    }\n    return b;\n}\n\n\
                  fn f0() -> int {\n    let i = 0;\n    while i < 2 {\n        i += 1;\n        let _ = wmax(new P(-i, [0]), new P(0, [0]));\n    }\n    return 0;\n}\n\n\
                  fn f2(Vec<int> a0) -> int {\n    return f0();\n}\n\n\
                  fn main() {\n    for k in steps(0, 0) {\n        let v = f2([0]);\n    }\n}\n\n\
                  gen fn steps(int lo, int n) {\n    let i = 0;\n    while i < n {\n        yield lo + i;\n        i += 1;\n    }\n}\n";
    let stderr = run_with_leak_report("fold_panics", &[("main.coil", source)]);
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}

/// Each program ends with nothing left: what an array drops with its
/// elements, a caught panic's message, the objects beside a number in a
/// result, and what a literal replaces in a static.
#[test]
fn what_a_program_let_go_is_freed() {
    let cases: [(&str, &str); 4] = [
        (
            "array_elements",
            "class Node {\n    pub v: int,\n}\n\nfn main() {\n    let xs: Vec<Node> = [];\n    let i = 0;\n    while i < 40 {\n        xs.push(new Node(i));\n        i += 1;\n    }\n    let _ = xs.pop();\n    let _ = xs.remove(3);\n    xs.clear();\n}\n",
        ),
        (
            "panic_message",
            "use task::{scope, Scope};\n\nfn at(int i) -> int {\n    let xs: Vec<int> = [1, 2];\n    xs.insert(i, 3);\n    return xs[0];\n}\n\nfn main() {\n    let n = [1, 2].len();\n    let _ = scope(fn (Scope s) use (n) {\n        let _ = s.spawn(fn () use (n) => at(n + 3));\n        0\n    });\n}\n",
        ),
        (
            "number_and_objects",
            "enum Tree {\n    Leaf,\n    Node(int, Tree, Tree),\n}\n\nfn sum(Tree t) -> int {\n    return match t {\n        Tree::Leaf => 0,\n        Tree::Node(v, l, r) => v + sum(l) + sum(r),\n    };\n}\n\nfn tree(int k) -> Tree {\n    return Tree::Node(k, Tree::Node(k + 1, Tree::Leaf, Tree::Leaf), Tree::Node(k * 2, Tree::Leaf, Tree::Leaf));\n}\n\nfn main() {\n    if sum(tree(5)) != 21 {\n        panic(\"bad\");\n    }\n}\n",
        ),
        (
            "static_replaced",
            "use string::format;\n\nenum State {\n    Idle,\n    Busy(string),\n}\n\nstatic let state: State = State::Idle;\n\nstatic let last: Result<int, string> = Ok(0);\n\nfn set(int i) {\n    state = State::Busy(format(\"b%i\", i));\n    last = Err(format(\"e%i\", i));\n}\n\nfn main() {\n    set(1);\n    state = State::Idle;\n    last = Ok(3);\n}\n",
        ),
    ];
    for (name, text) in cases {
        for flags in [&["-O0"][..], &["--fold-calls", "off"]] {
            let stderr = run_with_leak_report_flags(name, &[("main.coil", text)], flags, &[]);
            assert!(!stderr.contains("coil rc-leaks"), "{name} {flags:?}: {stderr}");
        }
    }
}

/// The tuple a generic body of another module hands back in one word goes
/// once its two words are read.
#[test]
fn a_tuple_from_a_generic_call_is_freed() {
    let stderr = run_with_leak_report_flags(
        "generic_tuple",
        &[
            ("slots.coil", "class Slot<K, V> { pub keys: Vec<K>, pub vals: Vec<V>, }\nimpl Slot<K: Eq, V> {\n    pub fn find(K k) -> int { let i = 0; while i < self.keys.len() { if self.keys[i] == k { return i; } i += 1; } return -1; }\n    pub fn get_or(K k, V other) -> V {\n        let i = self.find(k);\n        if i >= 0 { return self.vals[i]; }\n        return other;\n    }\n}\n"),
            ("main.coil", "use slots::Slot;\nfn kept((int, float) x) -> (int, float) {\n    let s: Slot<string, (int, float)> = new Slot([], []);\n    s.keys.push(\"k\"); s.vals.push(x);\n    return s.get_or(\"k\", x);\n}\nfn main() { let (a, _) = kept((1, 2.5)); if a != 1 { panic(\"bad\"); } }\n"),
        ],
        &["-O0"],
        &[],
    );
    assert!(!stderr.contains("coil rc-leaks"), "{stderr}");
}
