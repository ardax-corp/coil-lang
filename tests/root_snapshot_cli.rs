//! Root snapshots (docs/internals/memory.md, "Root snapshots"): at every
//! collection of `tests/mem/root_snapshot.coil` the root set Coil enumerates
//! from the host's validated snapshot (`mem_slab::root_set`) equals the
//! collector's own, on each engine and strategy that collects, and a
//! snapshot cut short keeps every object without changing the output. The
//! counting cycle collector takes its roots from the snapshot
//! (`source=snapshot`), MarkSweep from its own walk (`source=walk`); with
//! the snapshot cut short `tests/mem/cycle_roots.coil` frees no cycle.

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
    cmd.env("COIL_ROOT_PARITY", "report");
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
        let source = if args.contains(&"gc") { " source=walk " } else { " source=snapshot " };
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
fn marksweep_still_walks_when_the_shadow_snapshot_is_incomplete() {
    for args in [&["--memory", "gc"][..], &["--memory", "gc", "--mir"][..]] {
        let (lines, _) = reports(&run(PROGRAM, args, &[("COIL_ROOT_SNAPSHOT_MAX", "0")]), &expected(PROGRAM), "marksweep");
        assert!(lines.iter().any(|l| l.contains(" incomplete ")), "{lines:#?}");
        for line in lines {
            assert!(line.contains(" source=walk "), "{line}");
            if line.contains(" incomplete ") {
                assert!(line.ends_with("parity=skipped"), "{line}");
            }
        }
    }
}
