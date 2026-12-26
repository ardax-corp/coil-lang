//! Root snapshots (docs/internals/memory.md, "Root snapshots"): at every
//! collection of `tests/mem/root_snapshot.coil` the root set Coil enumerates
//! from the host's validated snapshot (`mem::slab::root_set`) equals the
//! collector's own, on each engine and strategy that collects, and a
//! snapshot cut short keeps every object without changing the output. Both
//! collectors require a complete snapshot for explicit roots. With
//! the snapshot cut short `tests/mem/cycle_roots.coil` frees no cycle. A
//! library the program loads (`examples/sum.c`) is a pinned root.

use std::process::{Command, Output};

const PROGRAM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mem/root_snapshot.coil");
const CYCLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mem/cycle_roots.coil");

fn expected(program: &str) -> String {
    let src = std::fs::read_to_string(program).expect("read program");
    let header = src.lines().next().and_then(|l| l.strip_prefix("// @output ")).expect("@output header");
    header.replace("\\n", "\n")
}

fn run(program: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let mut cmd = Command::new(bin);
    cmd.arg(program).args(args).arg("--no-build-cache");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    // The snapshot is the Rust runtime's (`COIL_JIT_RUNTIME=rust`; the
    // runtime written in Coil scans its own roots).
    cmd.env("COIL_ROOT_PARITY", "report").env("COIL_JIT_RUNTIME", "rust");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn coil")
}

/// The report lines, and the sources any of them saw a root word from.
fn reports(out: &Output, stdout: &str, what: &str) -> (Vec<String>, Vec<String>) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{what}: {stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{what}");
    let lines: Vec<String> = stderr.lines().filter(|l| l.starts_with("coil roots: ")).map(str::to_owned).collect();
    let mut seen = Vec::new();
    for line in &lines {
        for field in line.split_whitespace() {
            if let Some((name, n)) = field.split_once('=')
                && ["host", "static", "task", "library", "ffiarg", "due"].contains(&name)
                && n != "0"
                && !seen.iter().any(|s| s == name)
            {
                seen.push(name.to_owned());
            }
        }
    }
    (lines, seen)
}

#[test]
fn coil_enumerates_the_collectors_roots() {
    for (what, args, env) in [
        ("native", &[][..], &[][..]),
        ("mir", &["--mir"][..], &[][..]),
        ("native O0", &["-O0"][..], &[][..]),
        ("code image", &[][..], &[("COIL_CODE_IMAGE_CHECK", "1")][..]),
        ("marksweep", &["--memory", "gc"][..], &[][..]),
        ("marksweep mir", &["--memory", "gc", "--mir"][..], &[][..]),
    ] {
        let (lines, seen) = reports(&run(PROGRAM, args, env), &expected(PROGRAM), what);
        assert!(lines.len() >= 8, "{what}: too few collections: {lines:#?}");
        let source = " source=snapshot ";
        for line in &lines {
            assert!(line.contains(" complete ") && line.contains(source) && line.ends_with("parity=ok"), "{what}: {line}");
        }
        for source in ["host", "static", "task", "ffiarg"] {
            assert!(seen.iter().any(|s| s == source), "{what}: no {source} root seen: {lines:#?}");
        }
    }
}

#[test]
fn an_incomplete_snapshot_keeps_everything() {
    for (what, args) in [("native", &[][..]), ("mir", &["--mir"][..])] {
        let (lines, _) = reports(&run(PROGRAM, args, &[("COIL_ROOT_SNAPSHOT_MAX", "1")]), &expected(PROGRAM), what);
        assert!(!lines.is_empty());
        assert!(lines.iter().any(|l| l.contains(" incomplete ")), "{what}: {lines:#?}");
        for line in &lines {
            let complete = line.contains(" complete ");
            assert!(line.contains(" source=snapshot "), "{what}: {line}");
            assert!(complete && line.ends_with("parity=ok") || !complete && line.ends_with("retain-all"), "{what}: {line}");
        }
    }
}

/// The counting cycle collector frees by the snapshot's roots: a ring a
/// waiting task's generator names survives, lost rings go. A snapshot cut
/// short keeps every object for the pass, so no ring's drops run.
#[test]
fn the_cycle_collector_frees_nothing_without_a_complete_snapshot() {
    for (what, args) in [("native", &[][..]), ("mir", &["--mir"][..])] {
        let (lines, _) = reports(&run(CYCLES, args, &[]), &expected(CYCLES), what);
        assert!(!lines.is_empty() && lines.iter().all(|l| l.contains(" complete source=snapshot ") && l.ends_with("parity=ok")), "{what}: {lines:#?}");
        let (lines, _) = reports(&run(CYCLES, args, &[("COIL_ROOT_SNAPSHOT_MAX", "0")]), "held 15\ndrops 0\n", what);
        assert!(!lines.is_empty() && lines.iter().all(|l| l.contains(" incomplete source=snapshot ") && l.ends_with("retain-all")), "{what}: {lines:#?}");
    }
}

#[test]
fn marksweep_retains_everything_when_the_snapshot_is_incomplete() {
    for args in [&["--memory", "gc"][..], &["--memory", "gc", "--mir"][..]] {
        let (lines, _) = reports(&run(PROGRAM, args, &[("COIL_ROOT_SNAPSHOT_MAX", "0")]), &expected(PROGRAM), "marksweep");
        assert!(lines.iter().any(|l| l.contains(" incomplete ")), "{lines:#?}");
        for line in lines {
            assert!(line.contains(" source=snapshot "), "{line}");
            if line.contains(" incomplete ") {
                assert!(line.ends_with("retain-all"), "{line}");
            }
        }
    }
}

/// A loaded library is a root of its own (`userland_libraries`, pinned):
/// a collection keeps it, and calls through it work after one.
#[test]
fn a_loaded_library_is_a_pinned_root() {
    let tmp = std::env::temp_dir().join(format!("coil_root_library_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let so = tmp.join(machine::platform_shared_lib_filename("sum"));
    let mut cc = Command::new("cc");
    if cfg!(target_os = "macos") {
        cc.arg("-dynamiclib");
    } else {
        cc.args(["-shared", "-fPIC"]);
    }
    let sum_c = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/sum.c");
    let status = cc.arg("-O2").arg("-o").arg(&so).arg(sum_c).status().expect("cc");
    assert!(status.success(), "failed to build {}", so.display());
    let program = tmp.join("main.coil");
    std::fs::write(
        &program,
        r#"use gc::collect;
use io::sync::println;
use string::format;

extern "sum" {
    fn sum(int a, int b) -> int;
}

static let drops: int = 0;

class Link {
    pub next: Option<Link>,
    pub n: int,
}

impl Link {
    fn drop() {
        drops = drops + 1;
    }
}

#[inline(never)]
fn ring() {
    let first = new Link(Option::None, 1);
    let last = new Link(Option::Some(first), 2);
    first.next = Option::Some(last);
}

fn main() {
    let n = sum(40, 2);
    ring();
    collect();
    let _ = println(format("sum %i drops %i", sum(n, 1), drops));
}
"#,
    )
    .unwrap();
    let dir = tmp.to_str().unwrap();
    let grants = ["--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-search-path", dir];
    for (what, extra, stdout) in [
        ("native", &[][..], "sum 43 drops 2\n"),
        ("mir", &["--mir"][..], "sum 43 drops 2\n"),
        ("marksweep", &["--memory", "gc"][..], ""),
    ] {
        let args: Vec<&str> = grants.iter().chain(extra).copied().collect();
        let out = run(program.to_str().unwrap(), &args, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{what}: {stderr}");
        let got = String::from_utf8_lossy(&out.stdout);
        // MarkSweep's stack scan may keep the ring; only the call matters there.
        assert!(if stdout.is_empty() { got.starts_with("sum 43 ") } else { got == stdout }, "{what}: {got}");
        let (lines, seen) = reports(&out, &got, what);
        assert!(!lines.is_empty() && lines.iter().all(|l| l.contains(" complete ") && l.ends_with("parity=ok")), "{what}: {lines:#?}");
        assert!(seen.iter().any(|s| s == "library"), "{what}: no library root seen: {lines:#?}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
