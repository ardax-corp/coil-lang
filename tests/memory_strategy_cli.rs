//! `--memory rc|arena|gc|none` (docs/internals/memory-strategy.md, steps 0,
//! 4a and 5a): the
//! strategy's capabilities decide which ownership events the compiler
//! lowers, the archive records the strategy, and the runtime runs the
//! program under it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
        let release: &[&str] = match coil.parent().and_then(Path::file_name) {
            Some(dir) if dir == "release" => &["--release"],
            _ => &[],
        };
        let status = Command::new("cargo")
            .args(["build", "-q", "-p", "coil-dissect"])
            .args(release)
            .status()
            .expect("spawn cargo build -p coil-dissect");
        assert!(status.success() && helper.is_file(), "coil-dissect missing at {}", helper.display());
    });
}

/// A directory of this test's own, holding the program.
fn program(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("coil-memory-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("memory_strategy.coil");
    std::fs::write(&file, include_str!("memory_strategy.coil.in")).expect("write source");
    file
}

fn coil(args: &[&std::ffi::OsStr]) -> Output {
    coil_in(&mut Command::new(coil_bin()), args)
}

fn coil_in(cmd: &mut Command, args: &[&std::ffi::OsStr]) -> Output {
    cmd.args(args).arg("--no-build-cache");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.output().expect("spawn coil")
}

fn ok(out: Output, what: &str) -> String {
    assert!(out.status.success(), "{what}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `rc.inc` / `rc.dec` lines `coil dissect` prints for `flags`.
fn count_ops(file: &Path, flags: &[&str]) -> usize {
    let mut args: Vec<&std::ffi::OsStr> = vec!["dissect".as_ref()];
    args.extend(flags.iter().map(std::ffi::OsStr::new));
    args.push(file.as_os_str());
    let text = ok(coil(&args), &format!("dissect {flags:?}"));
    text.lines().filter(|l| l.contains("= rc.inc") || l.contains("= rc.dec")).count()
}

#[test]
fn count_ops_follow_the_strategy() {
    ensure_coil_dissect();
    let file = program("dissect");
    assert!(count_ops(&file, &[]) > 0, "counting is the default");
    assert!(count_ops(&file, &["--memory", "rc"]) > 0);
    assert_eq!(count_ops(&file, &["--memory", "none"]), 0, "none counts nothing");
}

#[test]
fn none_prints_what_rc_prints() {
    let file = program("run");
    let file = file.as_os_str();
    let rc = ok(coil(&[file]), "rc");
    assert!(rc.contains("open 1\ndrop 1\nopen 2\ndrop 2\ndrops 2\n"), "{rc}");
    for flags in [&["--memory", "none"][..], &["--memory", "none", "-O0"], &["--memory", "none", "--mir"]] {
        let mut args: Vec<&std::ffi::OsStr> = flags.iter().map(std::ffi::OsStr::new).collect();
        args.push(file);
        assert_eq!(ok(coil(&args), &format!("{flags:?}")), rc, "{flags:?}");
    }
}

#[test]
fn arena_prints_what_rc_prints() {
    ensure_coil_dissect();
    let file = program("arena");
    assert!(count_ops(&file, &["--memory", "arena"]) > 0, "the arena counts resource objects");
    let file = file.as_os_str();
    let rc = ok(coil(&[file]), "rc");
    for flags in [&["--memory", "arena"][..], &["--memory", "arena", "-O0"], &["--memory", "arena", "--mir"]] {
        let mut args: Vec<&std::ffi::OsStr> = flags.iter().map(std::ffi::OsStr::new).collect();
        args.push(file);
        assert_eq!(ok(coil(&args), &format!("{flags:?}")), rc, "{flags:?}");
    }
    let attr = program_with("arena-attr", "Arena");
    assert_eq!(ok(coil(&[attr.as_os_str()]), "#[memory(Arena)]"), rc);
}

#[test]
fn gc_prints_what_rc_prints() {
    ensure_coil_dissect();
    let file = program("gc");
    assert!(count_ops(&file, &["--memory", "gc"]) > 0, "the tracing collector counts resource objects");
    let file = file.as_os_str();
    let rc = ok(coil(&[file]), "rc");
    for flags in [&["--memory", "gc"][..], &["--memory", "gc", "-O0"], &["--memory", "gc", "--mir"]] {
        let mut args: Vec<&std::ffi::OsStr> = flags.iter().map(std::ffi::OsStr::new).collect();
        args.push(file);
        assert_eq!(ok(coil(&args), &format!("{flags:?}")), rc, "{flags:?}");
    }
    let attr = program_with("gc-attr", "MarkSweep");
    assert_eq!(ok(coil(&[attr.as_os_str()]), "#[memory(MarkSweep)]"), rc);
}

#[test]
fn a_library_captures_only_its_selected_count_hooks() {
    use compiler::MemoryStrategy::{Arena, Counting, MarkSweep, NoFree};
    let file = program("library-hooks");
    std::fs::write(&file, "extern fn total(int x) -> int { return x + 1; }\n").unwrap();
    let archive = file.with_extension("ccoil");
    for (name, memory) in [("rc", Counting), ("none", NoFree), ("arena", Arena), ("gc", MarkSweep)] {
        ok(coil(&["compile".as_ref(), "--memory".as_ref(), name.as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), name);
        let bytes = std::fs::read(&archive).unwrap();
        let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode {name} archive"));
        assert_eq!(loaded.memory, memory);
        let (bodies, _) = compiler::native_mir::archive::decode(&loaded.native_mir).unwrap();
        let selected = compiler::macros::memory_hooks(memory);
        for family in [Counting, Arena, MarkSweep] {
            for hook in compiler::macros::memory_hooks(family) {
                assert_eq!(bodies.iter().filter(|b| b.name == hook).count(), usize::from(selected.contains(&hook)), "{name} {hook}");
            }
        }
        for hook in compiler::macros::STACK_HOOKS.into_iter().chain(compiler::macros::SLAB_HOOKS) {
            assert!(bodies.iter().any(|b| b.name == hook), "{name} missing {hook}");
        }
    }
}

#[test]
fn a_gc_archive_carries_the_gc_hooks() {
    let file = program("gc-archive");
    let rc = ok(coil(&[file.as_os_str()]), "rc");
    let archive = file.with_extension("ccoil");
    let compile: [&std::ffi::OsStr; 6] =
        ["compile".as_ref(), "--memory".as_ref(), "gc".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()];
    ok(coil(&compile), "compile --memory gc");
    let bytes = std::fs::read(&archive).expect("read archive");
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    assert_eq!(loaded.memory, compiler::MemoryStrategy::MarkSweep);
    let (bodies, _) = compiler::native_mir::archive::decode(&loaded.native_mir).expect("decode the MIR section");
    for hook in compiler::macros::MEM_GC_HOOKS {
        assert!(bodies.iter().any(|b| b.name == hook), "the archive carries `{hook}`");
    }
    let others = compiler::macros::MEM_RC_HOOKS.iter().chain(&compiler::macros::MEM_ARENA_HOOKS);
    for hook in others {
        assert!(!bodies.iter().any(|b| b.name == *hook), "and not `{hook}`");
    }
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "run"), rc);
}

#[test]
fn an_arena_archive_carries_the_arena_hooks() {
    let file = program("arena-archive");
    let rc = ok(coil(&[file.as_os_str()]), "rc");
    let archive = file.with_extension("ccoil");
    let compile: [&std::ffi::OsStr; 6] =
        ["compile".as_ref(), "--memory".as_ref(), "arena".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()];
    ok(coil(&compile), "compile --memory arena");
    let bytes = std::fs::read(&archive).expect("read archive");
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    assert_eq!(loaded.memory, compiler::MemoryStrategy::Arena);
    let (bodies, _) = compiler::native_mir::archive::decode(&loaded.native_mir).expect("decode the MIR section");
    for hook in compiler::macros::MEM_ARENA_HOOKS {
        assert!(bodies.iter().any(|b| b.name == hook), "the archive carries `{hook}`");
    }
    assert!(!bodies.iter().any(|b| compiler::macros::MEM_RC_HOOKS.contains(&b.name.as_str())), "and not the counting hooks");
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "run"), rc);
}

#[test]
fn an_archive_runs_under_its_strategy() {
    let file = program("archive");
    let rc = ok(coil(&[file.as_os_str()]), "rc");
    let archive = file.with_extension("ccoil");
    let compile: [&std::ffi::OsStr; 6] =
        ["compile".as_ref(), "--memory".as_ref(), "none".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()];
    ok(coil(&compile), "compile --memory none");
    let bytes = std::fs::read(&archive).expect("read archive");
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    assert_eq!(loaded.memory, compiler::MemoryStrategy::NoFree);
    // `coil run` takes no `--root`: the archive holds every module.
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "run"), rc);
}

#[test]
fn memory_rejects_other_values() {
    let file = program("reject");
    let out = coil(&["--memory".as_ref(), "marksweep".as_ref(), file.as_os_str()]);
    assert!(!out.status.success(), "--memory marksweep must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--memory"), "stderr={err}");
}

/// The program, with `#[memory(name)]` on its `fn main` (plan step 2).
fn program_with(name: &str, strategy: &str) -> PathBuf {
    let file = program(name);
    let src = std::fs::read_to_string(&file).expect("read source");
    let src = src.replacen("fn main() {", &format!("#[memory({strategy})]\nfn main() {{"), 1);
    std::fs::write(&file, src).expect("write source");
    file
}

#[test]
fn main_chooses_the_strategy() {
    ensure_coil_dissect();
    let none = program_with("attr-none", "NoFree");
    assert_eq!(count_ops(&none, &[]), 0, "#[memory(NoFree)] counts nothing");
    assert_eq!(count_ops(&none, &["--memory", "none"]), 0, "the flag may name the same strategy");
    let rc = program_with("attr-rc", "Counting");
    assert!(count_ops(&rc, &[]) > 0);
    let plain = program("attr-plain");
    assert_eq!(ok(coil(&[none.as_os_str()]), "NoFree"), ok(coil(&[plain.as_os_str()]), "rc"));
}

#[test]
fn main_and_flag_must_agree() {
    let file = program_with("attr-conflict", "NoFree");
    let out = coil(&["--memory".as_ref(), "rc".as_ref(), file.as_os_str()]);
    assert!(!out.status.success(), "a disagreeing flag must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("E0416") && err.contains("--memory rc"), "stderr={err}");
}

#[test]
fn main_names_a_known_strategy() {
    let file = program_with("attr-unknown", "Tracing");
    let out = coil(&[file.as_os_str()]);
    assert!(!out.status.success(), "an unknown strategy must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("E0416") && err.contains("Tracing"), "stderr={err}");
}

/// A library module whose `region { }` names its strategy (plan step 2,
/// decision 3), and an entry module that calls it.
fn library_region(name: &str) -> PathBuf {
    let file = program(name);
    let dir = file.parent().expect("program dir");
    std::fs::write(
        dir.join("pool.coil"),
        "fn fill(int n) -> int {\n    let total = 0;\n    #[memory(Counting)]\n    region {\n        let xs: Vec<int> = [n, n, n];\n        for x in xs {\n            total = total + x;\n        }\n    }\n    return total;\n}\n",
    )
    .expect("write library");
    std::fs::write(
        &file,
        "use pool::fill;\nuse io::sync::println;\n\nfn main() {\n    let _ = println(fill(2).show());\n}\n",
    )
    .expect("write source");
    file
}

#[test]
fn library_regions_need_the_grant() {
    let file = library_region("region-grant");
    let root = file.parent().expect("program dir").as_os_str();
    let denied = coil(&["--root".as_ref(), root, file.as_os_str()]);
    assert!(!denied.status.success(), "a library region without the grant must fail");
    let err = String::from_utf8_lossy(&denied.stderr);
    assert!(err.contains("E0414") && err.contains("--allow-memory=pool"), "stderr={err}");
    let other = coil(&["--allow-memory=other".as_ref(), "--root".as_ref(), root, file.as_os_str()]);
    assert!(!other.status.success(), "a grant for another module does not cover `pool`");
    for grant in ["--allow-memory=pool", "--allow-memory"] {
        let out = coil(&[grant.as_ref(), "--root".as_ref(), root, file.as_os_str()]);
        assert_eq!(ok(out, grant).trim(), "6");
    }
}

/// Native code counts through the hooks written in Coil (plan step 3): a
/// compile keeps them for native code, and an archive carries them, so
/// `coil run` of one prints what a run from source prints.
#[test]
fn an_archive_carries_the_counting_hooks() {
    let file = program("hooks");
    let source = ok(coil(&[file.as_os_str()]), "from source");
    assert!(source.contains("drops 2"), "{source}");
    let archive = file.with_extension("ccoil");
    ok(coil(&["compile".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "compile");
    let bytes = std::fs::read(&archive).expect("read archive");
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    let (bodies, _) = compiler::native_mir::archive::decode(&loaded.native_mir).expect("decode the MIR section");
    for hook in compiler::macros::MEM_RC_HOOKS {
        assert!(bodies.iter().any(|b| b.name == hook), "the archive carries `{hook}`");
    }
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "run"), source);
}

/// A program whose arena region reports how many of the heap's region
/// cursors have a chunk to bump, inside the region and after it.
const REGION_CURSORS: &str = r#"
use mem::raw::heap;
use mem::raw::layout;
use mem::raw::load64;
use io::sync::print;

class Node {
    pub v: int,
    pub next: Option<Node>,
}

fn sum(Option<Node> n) -> int {
    let s = 0;
    let cur = n;
    while let Option::Some(x) = cur {
        s = s + x.v;
        cur = x.next;
    }
    return s;
}

// Layout 17 is the heap's region cursors, 15 a cursor's size, 12 its next
// slot.
fn cursors() -> int {
    let bumps = load64(heap() + layout(17));
    let n = 0;
    for c in 0..32 {
        if load64(bumps + c * layout(15) + layout(12)) != 0 {
            n = n + 1;
        }
    }
    return n;
}

fn main() {
    let seen = 0;
    let t = 0;
    #[memory(Arena)]
    region {
        let list: Option<Node> = Option::None;
        for k in 0..100 {
            list = Option::Some(new Node(k, list));
        }
        t = sum(list);
        seen = cursors();
    }
    let _ = print(t.show() + " " + (seen > 0).show() + " " + cursors().show() + "\n");
}
"#;

/// Native code makes an arena region's objects in the region's chunks,
/// from source and from an archive (which records the region's
/// allocations in its MIR section, step 4c).
/// The cursors are the Rust runtime's: the runtime written in Coil makes a
/// region's objects in its own chunks (`region_slot` in `rt.coil`) and
/// leaves the heap's cursors spent, so this runs on the Rust side of the JIT
/// (`COIL_JIT_RUNTIME=rust`).
#[test]
fn native_code_bumps_a_regions_objects_into_its_chunks() {
    let dir = std::env::temp_dir().join(format!("coil-memory-{}-region", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("region.coil");
    std::fs::write(&file, REGION_CURSORS).expect("write source");
    let rust = || {
        let mut cmd = Command::new(coil_bin());
        cmd.env("COIL_JIT_RUNTIME", "rust");
        cmd
    };
    let out = ok(coil_in(&mut rust(), &["--allow-memory".as_ref(), file.as_os_str()]), "run");
    assert_eq!(out.trim(), "4950 true 0");
    let archive = file.with_extension("ccoil");
    let compile: [&std::ffi::OsStr; 5] = ["compile".as_ref(), "--allow-memory".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()];
    ok(coil(&compile), "compile");
    let run = rust().arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "run").trim(), "4950 true 0");
}

// The generic example runner deliberately lacks the memory grant.
#[test]
fn memory_examples_require_a_grant_and_print_their_output() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    for (name, expected) in [("host_allocator.coil", "42\n"), ("memory_policy.coil", "two\n")] {
        let file = examples.join(name);
        let denied = coil(&[file.as_os_str()]);
        assert!(!denied.status.success(), "{name}");
        assert!(String::from_utf8_lossy(&denied.stderr).contains("E0414"), "{name}");
        let out = coil(&["--allow-memory".as_ref(), file.as_os_str()]);
        assert_eq!(ok(out, name), expected, "{name}");
    }
}

#[test]
fn user_policy_is_folded_and_travels_with_the_archive() {
    let file = program("user-policy");
    let source = include_str!("../examples/memory_policy.coil").replace("return true;", "return 2 + 2 == 4;");
    std::fs::write(&file, source).unwrap();
    let denied = coil(&[file.as_os_str()]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("E0414"));
    let archive = file.with_extension("ccoil");
    ok(coil(&["compile".as_ref(), "--allow-memory".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "compile user policy");
    let bytes = std::fs::read(&archive).unwrap();
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    assert_eq!(loaded.memory, compiler::MemoryStrategy::Arena);
    assert_eq!(loaded.strategy_type, "Batch");
    assert_eq!(loaded.memory_options.capacity, 1048576);
    let (bodies, _) = compiler::native_mir::archive::decode(&loaded.native_mir).unwrap();
    assert!(bodies.iter().any(|b| b.name == "mem_arena::alloc"));
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().expect("spawn coil run");
    assert_eq!(ok(run, "archived user policy").trim(), "two");
}

#[test]
fn user_policy_requires_constant_no_alloc_capabilities() {
    let file = program("bad-policy");
    let src = include_str!("../examples/memory_policy.coil");
    for (from, to, expected) in [
        ("return true;", "return Batch::traces();", "compile-time constant"),
        ("#[no_alloc]", "", "#[no_alloc]"),
        ("static fn counts()", "static fn counts(int x)", "counts()"),
        ("fn traces", "fn other", "other"),
    ] {
        std::fs::write(&file, src.replacen(from, to, 1)).unwrap();
        let out = coil(&["--allow-memory".as_ref(), file.as_os_str()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("E0416") && err.contains(expected), "{err}");
    }
}

#[test]
fn user_policy_records_the_defining_module_through_an_alias() {
    let file = program("import-policy");
    let (definition, main) = include_str!("../examples/memory_policy.coil").split_once("#[allocator(Batch, size = 2, arena_size = 1048576)]").unwrap();
    let main = main.replace("Batch::size", "2");
    let dir = file.parent().unwrap();
    std::fs::write(dir.join("policy.coil"), definition.replace("use io::sync::println;", "")).unwrap();
    std::fs::write(&file, format!("use io::sync::println;\nuse policy::Batch as Local;\n#[allocator(Local)]{main}")).unwrap();
    let archive = file.with_extension("ccoil");
    let denied = coil(&["--root".as_ref(), dir.as_os_str(), "--allow-memory=other".as_ref(), file.as_os_str()]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("E0414"));
    ok(coil(&["compile".as_ref(), "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
        file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "compile imported policy");
    let bytes = std::fs::read(&archive).unwrap();
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    assert_eq!(loaded.strategy_type, "policy::Batch");
}

#[test]
fn allocator_flag_selects_a_global_name_without_importing_the_class() {
    let file = program("registered-policy");
    let (definition, main) = include_str!("../examples/memory_policy.coil").split_once("#[allocator(Batch, size = 2, arena_size = 1048576)]").unwrap();
    let main = main.replace("Batch::size", "2");
    let dir = file.parent().unwrap();
    std::fs::write(dir.join("policy.coil"), definition.replace("use io::sync::println;", "")).unwrap();
    std::fs::write(&file, format!("mod policy;\nuse io::sync::println;\n{main}")).unwrap();
    let archive = file.with_extension("ccoil");
    for selection in ["batch", "policy::Batch"] {
        ok(coil(&["compile".as_ref(), "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
            "--memory".as_ref(), selection.as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "select global allocator");
        let bytes = std::fs::read(&archive).unwrap();
        let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
        assert_eq!(loaded.memory, compiler::MemoryStrategy::Arena);
        assert_eq!(loaded.strategy_type, "policy::Batch");
    }
}

#[test]
fn allocator_names_are_unique_and_the_flag_must_match_the_selected_class() {
    let file = program("conflict-policy");
    let src = include_str!("../examples/memory_policy.coil");
    let (definition, _) = src.split_once("#[allocator(Batch, size = 2, arena_size = 1048576)]").unwrap();
    let extra = &definition[definition.find("#[memory_strategy(").unwrap()..];
    for (source, flag, expected) in [
        (src.to_owned(), "arena", "disagrees"),
        (src.replace("memory_strategy(batch)", "memory_strategy(gc)"), "gc", "reserved"),
        (format!("{src}\n{}", extra.replace("Batch", "Second")), "batch", "duplicate allocator"),
        (src.replace("class Batch {", "class Other {}\nclass Batch {"), "batch", "needs an impl"),
    ] {
        std::fs::write(&file, source).unwrap();
        let out = coil(&["--allow-memory".as_ref(), "--memory".as_ref(), flag.as_ref(), file.as_os_str()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("E0416") && err.contains(expected), "{err}");
    }
}

#[test]
fn allocator_settings_are_typed_and_strategy_specific() {
    let file = program("options");
    let source = include_str!("../examples/memory_policy.coil");
    for (args, expected) in [
        ("size = true", "expects `int`"),
        ("size = 1, size = 2", "duplicate"),
        ("unknown = 2", "unknown allocator argument"),
        ("capacity = 1, arena_size = 1", "duplicate"),
        ("arena_size = 0", "integer >= 1"),
        ("max_depth = 3", "unknown allocator argument"),
    ] {
        std::fs::write(&file, source.replace("size = 2, arena_size = 1048576", args)).unwrap();
        let out = coil(&["--allow-memory".as_ref(), file.as_os_str()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("E0416") && err.contains(expected), "{args}: {err}");
    }
    for args in ["size = read()", "size = n"] {
        std::fs::write(&file, source.replace("size = 2, arena_size = 1048576", args)).unwrap();
        assert!(!coil(&["--allow-memory".as_ref(), file.as_os_str()]).status.success());
    }
}

#[test]
fn allocator_fields_are_chosen_by_the_class_and_survive_archiving() {
    let file = program("allocator-fields");
    let src = include_str!("../examples/memory_policy.coil");
    let (definition, _) = src.split_once("#[allocator(").unwrap();
    let dir = file.parent().unwrap();
    let definition = definition.replace("use io::sync::println;", "").replace("pub static size: int = 1,",
        "pub static label: string = \"default\", pub static verbose: bool = false, pub static limit: int = 1, pub static load: float = 0.1,");
    std::fs::write(dir.join("policy.coil"), definition).unwrap();
    std::fs::write(&file, r#"use policy::Batch as Pool;
use io::sync::println;
#[allocator(Pool, label = "configured", verbose = true, limit = 9, load = 0.75)]
fn main() {
    if Pool::verbose && Pool::limit == 9 && Pool::load == 0.75 {
        let _ = println(Pool::label);
    }
}
"#).unwrap();
    let archive = file.with_extension("ccoil");
    ok(coil(&["compile".as_ref(), "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
        file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "compile configured class");
    let run = Command::new(coil_bin()).arg("run").arg(&archive).output().unwrap();
    assert_eq!(ok(run, "run configured class").trim(), "configured");
}

#[test]
fn builtin_collector_settings_travel_with_the_archive() {
    let file = program("counting-options");
    let archive = file.with_extension("ccoil");
    std::fs::write(&file, "#[allocator(Counting, max_depth = 4, gc_threshold = 8192, growth_factor = 3)]\nfn main() {}").unwrap();
    ok(coil(&["compile".as_ref(), file.as_os_str(), "-o".as_ref(), archive.as_os_str()]), "compile configured rc");
    let bytes = std::fs::read(&archive).unwrap();
    let loaded = coil_cli::load_archive_bytes(&bytes).unwrap_or_else(|_| panic!("decode the archive"));
    let options = loaded.memory_options;
    assert_eq!((options.max_depth, options.gc_threshold, options.growth_factor), (4, 8192, 3));
}

#[test]
fn independent_cycle_policy_retains_a_shared_ring_until_its_extra_edge_goes() {
    let file = program("fan-in");
    let dir = file.parent().unwrap();
    let policy = dir.join("policy.coil");
    let definition = include_str!("../examples/collector/policy.coil");
    let main = include_str!("../examples/collector/main.coil");
    std::fs::write(&policy, definition).unwrap();
    std::fs::write(&file, main).unwrap();
    let run = |key: &str| coil(&[
        "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
        "--memory".as_ref(), key.as_ref(), file.as_os_str(),
    ]);
    assert_eq!(ok(run("fan_in"), "configured fan-in"), "2\n4\n");
    // A depth frontier protects both discarded rings regardless of the predicate.
    std::fs::write(&file, main.replace("minimum = 2", "minimum = 2, max_depth = 1")).unwrap();
    assert_eq!(ok(run("fan_in"), "depth frontier"), "0\n0\n");
    // Selecting just the name uses the field default of three.
    std::fs::write(&file, main.replace("#[allocator(FanIn, minimum = 2)]", "")).unwrap();
    assert_eq!(ok(run("fan_in"), "default fan-in"), "4\n4\n");
    assert_eq!(ok(run("rc"), "unselected policy"), "4\n4\n");
    // Removing the optional method must leave ordinary Counting semantics.
    std::fs::write(&policy, definition.split_once("impl FanIn {").unwrap().0).unwrap();
    assert_eq!(ok(run("fan_in"), "no predicate"), "4\n4\n");
}

#[test]
fn cycle_walk_external_strategy_controls_traversal_and_preserves_owned_rings() {
    let file = program("cycle-walk");
    let dir = file.parent().unwrap();
    let policy = dir.join("policy.coil");
    let definition = include_str!("../examples/graph_collector/policy.coil");
    let main = include_str!("../examples/graph_collector/main.coil");
    let run = |key: &str| coil(&[
        "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
        "--memory".as_ref(), key.as_ref(), file.as_os_str(),
    ]);
    std::fs::write(&policy, definition).unwrap();
    std::fs::write(&file, main).unwrap();
    // Two unrooted rings with identical per-node counts. Only walking
    // the edges distinguishes them. A reachable short ring survives both.
    assert_eq!(ok(run("long_cycles"), "DFS"), "2\ncut\n8\n10\n");
    let plain = main.replace("#[allocator(LongCycles, minimum = 5)]", "");
    std::fs::write(&file, plain).unwrap();
    assert_eq!(ok(run("rc"), "default Counting"), "8\ngone\n8\n10\n");
    assert_eq!(ok(run("long_cycles"), "class default"), "8\ngone\n8\n10\n");
    // A client may skip every subtree. Even with the small threshold
    // it then encounters no back edges and contributes no seeds.
    std::fs::write(&file, main).unwrap();
    std::fs::write(&policy, definition.replace("return ENTER;", "return NEXT;")).unwrap();
    assert_eq!(ok(run("long_cycles"), "skip subtrees"), "8\ngone\n8\n10\n");
}

#[test]
fn cycle_walk_reuses_discovery_storage_for_counts_labels_and_deep_frames() {
    let file = program("cycle-scratch");
    let dir = file.parent().unwrap();
    // Discovery has little pending work on a chain. A full walk needs
    // hundreds of active frames, and each incoming count starts nonzero.
    let main = include_str!("../examples/graph_collector/main.coil").replace("ring(6)", "ring(512)");
    let policy = include_str!("../examples/graph_collector/policy.coil").replace(
        "impl LongCycles {",
        r#"impl LongCycles {
    #[no_alloc]
    pub static fn cycle_keep(int owners, int incoming) -> bool {
        return incoming >= 2;
    }"#,
    );
    std::fs::write(&file, main).unwrap();
    std::fs::write(dir.join("policy.coil"), policy).unwrap();
    let out = coil(&["--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(), file.as_os_str()]);
    assert_eq!(ok(out, "combined walk and fan-in"), "2\ncut\n514\n516\n");
}

#[test]
fn cycle_walk_rejects_non_scalar_and_unbounded_methods() {
    let file = program("cycle-walk-types");
    let src = include_str!("../examples/graph_collector/policy.coil");
    let prefix = src.split_once("impl LongCycles {").unwrap().0;
    for method in [
        "#[no_alloc] pub static fn cycle_walk(int a, int b) -> bool { return true; }",
        "#[no_alloc] pub static fn cycle_walk(int a, int b) -> int { if available() { return 1; } return 0; }",
        "#[no_alloc] pub static fn cycle_walk(int a, int b) -> int { while b > 0 { b = b >> 1; } return b; }",
    ] {
        std::fs::write(&file, format!("use mem::host::available;\n{prefix}\nimpl LongCycles {{ {method} }}\n#[allocator(LongCycles)]\nfn main() {{}}")).unwrap();
        let out = coil(&["--allow-memory".as_ref(), file.as_os_str()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("E0416") && err.contains("cycle_walk"), "{err}");
    }
}

#[test]
fn cycle_walk_incomplete_protocol_keeps_the_batch() {
    let file = program("cycle-walk-incomplete");
    let policy = file.parent().unwrap().join("policy.coil");
    let definition = include_str!("../examples/graph_collector/policy.coil");
    let prefix = definition.split_once("impl LongCycles {").unwrap().0;
    let main = include_str!("../examples/graph_collector/main.coil").replace("let _ = println(cut(handle));", "");
    std::fs::write(&file, main).unwrap();
    // Enter without a selected target, or ask for Next after exhaustion.
    // Neither can authorize a partial classification or stall the heap.
    for command in ["ENTER", "NEXT"] {
        let method = format!("{prefix}impl LongCycles {{ #[no_alloc] pub static fn cycle_walk(int a, int b) -> int {{ return {command}; }} }}");
        std::fs::write(&policy, method).unwrap();
        let out = coil(&["--root".as_ref(), file.parent().unwrap().as_os_str(), "--allow-memory=policy".as_ref(), file.as_os_str()]);
        assert_eq!(ok(out, command), "0\n0\n0\n");
    }
}

#[test]
fn cycle_walk_external_classifier_closes_over_owned_paths() {
    let file = program("closed-walk");
    let dir = file.parent().unwrap();
    let policy = dir.join("policy.coil");
    let definition = include_str!("../examples/closed_collector/policy.coil");
    let main = include_str!("../examples/closed_collector/main.coil");
    let run = || coil(&[
        "--root".as_ref(), dir.as_os_str(), "--allow-memory=policy".as_ref(),
        "--memory".as_ref(), "root_dfs".as_ref(), file.as_os_str(),
    ]);
    std::fs::write(&file, main).unwrap();
    std::fs::write(&policy, definition).unwrap();
    assert_eq!(ok(run(), "root DFS"), "8\ngone\n8\n10\n");

    // A user retention predicate adds a start. Its whole ring survives
    // until the duplicate edge goes away. A frontier remains mandatory.
    let combined = definition.replace("impl RootDfs {", r#"impl RootDfs {
    #[no_alloc]
    pub static fn cycle_keep(int owners, int incoming) -> bool {
        return incoming >= 2;
    }"#);
    let fan = include_str!("../examples/collector/main.coil")
        .replace("FanIn, minimum = 2", "RootDfs")
        .replace("use policy::FanIn;", "use policy::RootDfs;");
    std::fs::write(&policy, combined).unwrap();
    std::fs::write(&file, &fan).unwrap();
    assert_eq!(ok(run(), "seeded DFS"), "2\n4\n");
    std::fs::write(&file, fan.replace("allocator(RootDfs)", "allocator(RootDfs, max_depth = 1)")).unwrap();
    assert_eq!(ok(run(), "frontier"), "0\n0\n");

    // Omitting the mandatory start cannot release either ring. The
    // rooted control is disconnected only after the second observation.
    let partial = definition.replace("return ENTER;", "return 0;");
    std::fs::write(&policy, partial).unwrap();
    let unchanged = main.replace("let _ = println(cut(handle));", "");
    std::fs::write(&file, unchanged).unwrap();
    assert_eq!(ok(run(), "omitted root"), "0\n0\n10\n");
}
