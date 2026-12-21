//! Integration tests for `coil dissect`.

use std::path::PathBuf;
use std::process::Command;

fn coil_bin() -> String {
    std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)")
}

fn ensure_coil_dissect() {
    // Once per test binary: tests run in parallel, and a second
    // `cargo build` can relink the helper while another test runs it
    // (#2116).
    static BUILT: std::sync::Once = std::sync::Once::new();
    BUILT.call_once(|| {
        let coil = PathBuf::from(coil_bin());
        let helper = coil_cli::sibling_bin(&coil, "coil-dissect");
        // Build even when present: a helper left from other sources is one
        // `coil` refuses to run (#1598), and cargo makes a fresh one a no-op.
        let status = Command::new("cargo")
            .args(["build", "-q", "-p", "coil-dissect"])
            .args(release_flag(&coil))
            .status()
            .expect("spawn cargo build -p coil-dissect");
        assert!(
            status.success() && helper.is_file(),
            "coil-dissect missing at {}",
            helper.display()
        );
    });
}

fn fib_entry() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/fib.coil")
}

fn apply_workspace_roots(cmd: &mut Command) {
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
}

fn coil_dissect(bin: &str, cwd: Option<&std::path::Path>, entry: &std::path::Path) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.arg("dissect");
    apply_workspace_roots(&mut cmd);
    cmd.arg(entry);
    cmd
}

#[test]
fn dissect_fib_fn_prints_mir_without_out_ccoil() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let entry = fib_entry();
    let cwd = std::env::temp_dir().join(format!("coil_dissect_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");

    let out = coil_dissect(&bin, Some(&cwd), &entry)
        .args(["--fn", "fib"])
        .output()
        .expect("spawn coil dissect");
    assert!(
        out.status.success(),
        "dissect failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(";; fn fib"),
        "expected fib header, stdout={stdout}"
    );
    assert!(
        stdout.contains("call."),
        "expected recursive call, stdout={stdout}"
    );
    assert!(
        !cwd.join("out.ccoil").exists(),
        "dissect must not write out.ccoil"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn dissect_fn_miss_exits_nonzero() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let entry = fib_entry();

    let out = coil_dissect(&bin, None, &entry)
        .args(["--fn", "nope"])
        .output()
        .expect("spawn coil dissect");
    assert!(
        !out.status.success(),
        "expected non-zero exit for unknown --fn"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no functions matching") || err.contains("E0902"),
        "stderr={err}"
    );
}

#[test]
fn dissect_fib_mir_and_ast_sections() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let entry = fib_entry();
    let cwd = std::env::temp_dir().join(format!("coil_dissect_ast_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");

    let out = coil_dissect(&bin, Some(&cwd), &entry)
        .args(["--fn", "fib", "--ast"])
        .output()
        .expect("spawn coil dissect --ast");
    assert!(
        out.status.success(),
        "dissect --ast failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("=== mir ==="),
        "missing mir section, stdout={stdout}"
    );
    assert!(
        stdout.contains("=== ast ==="),
        "missing ast section, stdout={stdout}"
    );
    assert!(
        stdout.to_ascii_lowercase().contains("fib"),
        "expected fib in MIR/AST output, stdout={stdout}"
    );
    assert!(
        !cwd.join("out.ccoil").exists(),
        "dissect --ast must not write out.ccoil"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

fn write_exit_entry(dir: &std::path::Path) -> PathBuf {
    let entry = dir.join("exit.coil");
    std::fs::write(
        &entry,
        "use env::exit;\nfn main() { exit(0); }\n",
    )
    .expect("write exit.coil");
    entry
}

#[test]
fn dissect_exit_fails_without_grant_and_succeeds_with_flag() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let cwd = std::env::temp_dir().join(format!("coil_dissect_grant_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("temp cwd");
    let entry = write_exit_entry(&cwd);

    let denied = coil_dissect(&bin, Some(&cwd), &entry)
        .output()
        .expect("spawn coil dissect exit (denied)");
    assert!(
        !denied.status.success(),
        "expected typecheck failure without --allow-exit"
    );
    let err = String::from_utf8_lossy(&denied.stderr);
    assert!(
        err.contains("allow-exit") || err.contains("E0407"),
        "stderr={err}"
    );

    let granted = coil_dissect(&bin, Some(&cwd), &entry)
        .arg("--allow-exit")
        .output()
        .expect("spawn coil dissect --allow-exit");
    assert!(
        granted.status.success(),
        "dissect --allow-exit failed: {}",
        String::from_utf8_lossy(&granted.stderr)
    );
    let stdout = String::from_utf8_lossy(&granted.stdout);
    assert!(
        stdout.contains("=== mir ==="),
        "expected a MIR dump, stdout={stdout}"
    );
    assert!(
        !cwd.join("out.ccoil").exists(),
        "dissect must not write out.ccoil"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn dissect_help_lists_host_grant_flags() {
    ensure_coil_dissect();
    let coil = PathBuf::from(coil_bin());
    let helper = coil_cli::sibling_bin(&coil, "coil-dissect");
    let out = Command::new(&helper)
        .arg("--help")
        .output()
        .expect("spawn coil-dissect --help");
    assert!(out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for flag in [
        "--allow-exit",
        "--allow-ffi-exec",
        "--allow-dload",
        "--ffi-search-path",
    ] {
        assert!(text.contains(flag), "help missing {flag}: {text}");
    }
}

/// Source lines interleave with the IL; `-O`, `--il-post` and `--mir`
/// are accepted and print their sections; `--ast` prints real source.
#[test]
fn dissect_views_opt_mir_ast() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let dir = std::env::temp_dir().join(format!("coil_dissect_views_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let entry = dir.join("loop.coil");
    std::fs::write(
        &entry,
        "fn total(int n) -> int {\n    let t = 0;\n    let i = 0;\n    while i < n {\n        t = t + i;\n        i = i + 1;\n    }\n    return t;\n}\n\nfn main() {\n    let r = total(10);\n}\n",
    )
    .unwrap();
    let out = coil_dissect(&bin, Some(&dir), &entry)
        .args(["--fn", "total", "-O", "basic", "--mir", "--ast"])
        .output()
        .expect("spawn coil dissect");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("=== mir ==="), "{stdout}");
    assert!(stdout.contains("    let t = 0;"), "--ast prints source: {stdout}");
    assert!(!stdout.contains("<unhandled"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--hir` prints each body's typed, desugared tree; `while` is a `loop`.
#[test]
fn dissect_hir_prints_typed_bodies() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let dir = std::env::temp_dir().join(format!("coil_dissect_hir_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let entry = dir.join("loop.coil");
    std::fs::write(
        &entry,
        "fn total(int n) -> int {\n    let t = 0;\n    let i = 0;\n    while i < n {\n        t += i;\n        i = i + 1;\n    }\n    return t;\n}\n\nfn main() {\n    let r = total(10);\n}\n",
    )
    .unwrap();
    let out = coil_dissect(&bin, Some(&dir), &entry)
        .args(["--fn", "total", "--hir"])
        .output()
        .expect("spawn coil dissect --hir");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("=== hir ==="), "{stdout}");
    assert!(stdout.contains("Function total(n%0: int) -> int"), "{stdout}");
    assert!(stdout.contains("loop : unit"), "{stdout}");
    assert!(stdout.contains("bin IntAdd : int"), "{stdout}");
    assert!(!stdout.contains("hir problem"), "{stdout}");
    assert!(!stdout.contains("Function main"), "--fn filters bodies: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A compiled `.ccoil` archive dumps its IL without recompiling.
#[test]
fn dissect_reads_an_archive() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let dir = std::env::temp_dir().join(format!("coil_dissect_hyc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("p.coil"), "fn main() {\n    let x = 41 + 1;\n}\n").unwrap();
    let st = Command::new(&bin)
        .current_dir(&dir)
        .args(["compile", "p.coil", "-o", "p.ccoil"])
        .output()
        .expect("compile");
    assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
    let out = Command::new(&bin)
        .current_dir(&dir)
        .args(["dissect", "p.ccoil"])
        .output()
        .expect("dissect hyc");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("=== mir ===") && stdout.contains("func @main"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dissect_expand_prints_macro_output() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/macros/attr_macro.coil");
    let out = coil_dissect(&bin, Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))), &entry)
        .arg("--expand")
        .output()
        .expect("spawn coil dissect --expand");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("pub fn describe() -> string"), "{stdout}");
    assert!(stdout.contains("pub fn get_twice() -> int"), "{stdout}");
    assert!(!stdout.contains("#[twice]"), "{stdout}");
}

/// `--expand` names where generated and `comptime` items came from, and
/// `--opt-stats` reports compile-time work (comptime step 12).
#[test]
fn dissect_expand_and_opt_stats_show_comptime() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let dir = std::env::temp_dir().join(format!("coil_dissect_comptime_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("p.coil"),
        "use macro::{Code, raw};\n\ncomptime {\n    return raw(\"fn seven() -> int {\\n    return 7;\\n}\\n\");\n}\n\nfn main() {\n    let x = comptime { return 6 * 7; };\n    let y = comptime seven();\n}\n",
    )
    .unwrap();
    let entry = dir.join("p.coil");
    let out = coil_dissect(&bin, Some(&dir), &entry).arg("--expand").output().expect("dissect --expand");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let shown = "p.coil";
    assert!(stdout.contains(&format!("// generated by a `comptime` block at {shown}:3:1\nfn seven()")), "{stdout}");
    assert!(stdout.contains(&format!("// the `comptime` block at {shown}:8:13, run while compiling\n")), "{stdout}");
    assert!(stdout.contains(&format!("// the value of the `comptime` at {shown}:9:13, computed while compiling\n")), "{stdout}");

    let out = coil_dissect(&bin, Some(&dir), &entry).arg("--opt-stats").output().expect("dissect --opt-stats");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("  comptime: "), "{stderr}");
    assert!(stderr.contains("macros and blocks: 1 run"), "{stderr}");
    assert!(stderr.contains("consts: 2 computed"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The scalar result stays in two words. Neither the old Option-returning
/// host call nor an enum allocation should survive lowering.
#[test]
fn dissect_vec_pop_and_remove_keep_unboxed_options_on_mir() {
    ensure_coil_dissect();
    let bin = coil_bin();
    let dir = std::env::temp_dir().join(format!("coil_dissect_vec_pop_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let entry = dir.join("pop.coil");
    std::fs::write(
        &entry,
        r#"fn main() {
    let v: Vec<int> = Vec::new();
    v.push(1);
    v.push(2);
    let x = v.remove(0);
    let y = v.pop();
    if x != Some(1) || y != Some(2) {
        panic "bad vector results";
    }
}
"#,
    )
    .unwrap();
    let out = coil_dissect(&bin, Some(&dir), &entry)
        .args(["--fn", "main"])
        .output()
        .expect("spawn coil dissect");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let body = stdout.split(";; fn main").nth(1).expect("main body");
    let body = body.split(";; fn ").next().unwrap_or(body);
    assert!(!body.contains("host.vec_pop"), "{stdout}");
    assert!(!body.contains("host.vec_remove"), "{stdout}");
    assert!(!body.contains("alloc.enum"), "scalar vector result was boxed: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--release` when `coil` is a release build, so the helper matches it.
fn release_flag(coil: &std::path::Path) -> &'static [&'static str] {
    match coil.parent().and_then(std::path::Path::file_name) {
        Some(dir) if dir == "release" => &["--release"],
        _ => &[],
    }
}

/// Cross-module inlining: `total` calls another module's generic class
/// methods at `int` (`Bag::at_or`, `Bag::has`), whose clones are spliced
/// into it, so its code calls neither.
#[test]
fn dissect_cross_module_clones_are_spliced() {
    ensure_coil_dissect();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/modules/cross_module_clone_inline.coil");
    let out = coil_dissect(&coil_bin(), None, &entry).args(["-A", "--no-build-cache", "--fn", "total"]).output().expect("run coil dissect");
    assert!(out.status.success(), "dissect failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    // Dissect prints a call as `call.<ty> <id>`, and the id names no symbol of this dump, so the test checks
    // the body itself: `total` makes no call, and the spliced `Bag::at_or` / `Bag::has` read the array.
    let body: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("func @total(")).take_while(|l| *l != "}").collect();
    assert!(!body.is_empty(), "no `total` in the dump:\n{text}");
    let calls: Vec<&&str> = body.iter().filter(|l| l.contains(" call.")).collect();
    assert!(calls.is_empty(), "`total` still calls the clones: {calls:?}\n{text}");
    assert!(body.iter().any(|l| l.contains(" arraylen ")), "`total` has no spliced `arraylen`:\n{text}");
}

/// Cross-module inlining of another module's non-generic methods
/// (`Tally::add`, `Atomic::add`) and of a bounded generic class's clones
/// whose bodies call `T::m()` (`SharedBuffer<float>::set` / `get`, #3072):
/// their bodies' ops are in `sum`, which calls none of them.
#[test]
fn dissect_cross_module_plain_methods_are_spliced() {
    ensure_coil_dissect();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/modules/cross_module_plain_inline.coil");
    let out = coil_dissect(&coil_bin(), None, &entry).args(["-A", "--no-build-cache", "--fn", "sum"]).output().expect("run coil dissect");
    assert!(out.status.success(), "dissect failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let body: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("func @sum(")).take_while(|l| *l != "}").collect();
    assert!(!body.is_empty(), "no `sum` in the dump:\n{text}");
    for op in ["heapsetfield", "host.thread_atomic_add", "host.thread_buffer_set", "host.thread_buffer_get"] {
        assert!(body.iter().any(|l| l.contains(op)), "`sum` has no `{op}`: the method was not spliced:\n{}", body.join("\n"));
    }
}

/// A module's own call of its trait instance method, which is also kept
/// for other modules to splice, is spliced with the instance's layouts as
/// before it was kept (#3090): `count_hits` neither calls `hit_in` for an
/// `Option<Hit>` nor makes a `Hit` per match.
#[test]
fn dissect_same_module_kept_method_is_spliced() {
    ensure_coil_dissect();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/modules/same_module_kept_inline.coil");
    let out = coil_dissect(&coil_bin(), None, &entry).args(["-A", "--no-build-cache", "--fn", "count_hits"]).output().expect("run coil dissect");
    assert!(out.status.success(), "dissect failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let body: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("func @xm_span::count_hits(")).take_while(|l| *l != "}").collect();
    assert!(!body.is_empty(), "no `count_hits` in the dump:\n{text}");
    for op in ["call.niche_opt", "alloc.object"] {
        assert!(!body.iter().any(|l| l.contains(op)), "`count_hits` has `{op}`: `hit_in` was not spliced:\n{}", body.join("\n"));
    }
}
