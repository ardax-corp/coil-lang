//! Integration tests for `coil package` (requires the real CLI binary, not the test harness).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Cargo's output directory name for the profile the `coil` under test was built in
/// (`debug`, `release`, or a custom profile's name), read from its path.
fn coil_profile_dir(coil_bin: &Path) -> String {
    coil_bin
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("debug")
        .to_string()
}

/// `profile_dir` is cargo's output directory name; `debug` is the default `dev` profile.
fn coil_embed_build_args(target_dir: &Path, profile_dir: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "build".into(),
        "-q".into(),
        "-p".into(),
        "coil-embed".into(),
        "--no-default-features".into(),
        "--target-dir".into(),
        target_dir.display().to_string(),
    ];
    if profile_dir != "debug" {
        args.push("--profile".into());
        args.push(profile_dir.into());
    }
    args
}

/// Build `coil-embed` with the same optional features as this `coil` so HostInvoke ids match,
/// and in the same profile, so size checks against `coil` compare like with like (#1821).
///
/// Uses a private `--target-dir` so a nested `cargo build` cannot deadlock on the
/// parent `cargo test` target lock.
///
/// Built once per test process: cargo re-links a fresh binary into the profile
/// directory on every build, so a second build racing another test's read of the
/// runner could leave it briefly missing (#2303).
fn build_matching_coil_embed(coil_bin: &Path) -> PathBuf {
    static EMBED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    EMBED.get_or_init(|| build_coil_embed_once(coil_bin)).clone()
}

fn build_coil_embed_once(coil_bin: &Path) -> PathBuf {
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/package-cli-embed");
    let profile_dir = coil_profile_dir(coil_bin);
    let args = coil_embed_build_args(&target_dir, &profile_dir);
    let status = Command::new("cargo")
        .args(&args)
        .status()
        .expect("spawn cargo build -p coil-embed");
    let embed = target_dir
        .join(&profile_dir)
        .join(format!("coil-embed{}", std::env::consts::EXE_SUFFIX));
    assert!(
        status.success() && embed.is_file(),
        "coil-embed missing at {} (build it with `cargo {}`)",
        embed.display(),
        args.join(" ")
    );
    embed
}

/// `cc` `source` into the shared library for stem `stem` in `dir`, by this
/// host's name and flags (`libsum.so`, `libsum.dylib`, `sum.dll`).
fn build_shared_library(source: &Path, dir: &Path, stem: &str) -> PathBuf {
    let lib = dir.join(machine::platform_shared_lib_filename(stem));
    let flags: &[&str] = if cfg!(target_os = "macos") { &["-dynamiclib"] } else { &["-shared", "-fPIC"] };
    let cc = Command::new("cc").args(flags).arg("-O2").arg("-o").arg(&lib).arg(source).output().expect("spawn cc");
    assert!(cc.status.success(), "cc: {}", String::from_utf8_lossy(&cc.stderr));
    assert!(lib.is_file(), "cc left no {}", lib.display());
    lib
}

/// How long a packaged app may run before the test calls it hung. A debug
/// `coil-embed` compiles the program at start, and under the rest of the
/// workspace suite a run that takes 1.5 s alone took up to 11 s on a
/// Windows runner: 30 s was too close (#3068). A real hang still fails.
const RUN_SECS: u64 = 120;

/// Run `cmd` to its end, or kill it after `secs`. A hang panics with what
/// the process printed until then and how long it ran, so a log tells a
/// hang at startup (nothing printed) from one at exit (the output is all
/// there, #3068).
fn run_command_with_timeout(mut cmd: Command, secs: u64) -> std::process::Output {
    use std::io::Read;
    use std::sync::{Arc, Mutex};
    let started = std::time::Instant::now();
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run packaged binary");
    // Each pipe is read as it fills, so the child never blocks on a full
    // pipe and a hang still shows what came out.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&buf);
        let reader = thread::spawn(move || {
            let Some(mut pipe) = pipe else { return };
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                into.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        (buf, reader)
    };
    let (stdout, out_reader) = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let (stderr, err_reader) = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Duration::from_secs(secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => break None,
            Err(e) => panic!("run packaged binary: {e}"),
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        // A process the child started may still hold the pipes: read what
        // came so far and leave the readers.
        thread::sleep(Duration::from_millis(100));
        drop((out_reader, err_reader));
        let text = |b: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap()).into_owned();
        panic!(
            "packaged app hung for {secs}s (killed after {:.1}s)\n--- stdout so far ---\n{}\n--- stderr so far ---\n{}",
            started.elapsed().as_secs_f64(),
            text(&stdout),
            text(&stderr)
        );
    };
    let _ = out_reader.join();
    let _ = err_reader.join();
    let take = |b: Arc<Mutex<Vec<u8>>>| std::mem::take(&mut *b.lock().unwrap());
    std::process::Output { status, stdout: take(stdout), stderr: take(stderr) }
}

fn run_with_timeout(bin: &Path, secs: u64) -> std::process::Output {
    run_command_with_timeout(Command::new(bin), secs)
}

#[test]
fn coil_embed_build_args_mirrors_optional_features() {
    let target_dir = Path::new("/tmp/coil-package-cli-embed-args");
    let args = coil_embed_build_args(target_dir, "debug");
    assert_eq!(
        &args[..5],
        ["build", "-q", "-p", "coil-embed", "--no-default-features"]
    );
    assert_eq!(args[5], "--target-dir");
    assert_eq!(args[6], target_dir.display().to_string());
    assert!(
        !args.iter().any(|a| a == "--features"),
        "embed build must omit --features, got {args:?}"
    );
    assert_eq!(args.len(), 7);
}

#[test]
fn coil_embed_build_matches_coil_profile() {
    let target_dir = Path::new("/tmp/coil-package-cli-embed-args");
    for profile in ["debug", "release", "branch_misses"] {
        let coil = PathBuf::from(format!(
            "/x/target/{profile}/coil{}",
            std::env::consts::EXE_SUFFIX
        ));
        assert_eq!(coil_profile_dir(&coil), profile);
    }
    let args = coil_embed_build_args(target_dir, "release");
    assert_eq!(&args[7..], ["--profile", "release"]);
}

#[cfg(unix)]
#[test]
fn run_with_timeout_returns_fast_process_output() {
    let out = run_command_with_timeout(Command::new("true"), 5);
    assert!(out.status.success(), "true should exit 0");
}

#[cfg(unix)]
#[test]
#[should_panic(expected = "packaged app hung")]
fn run_with_timeout_kills_hung_process() {
    let mut cmd = Command::new("sleep");
    cmd.arg("30");
    let _ = run_command_with_timeout(cmd, 1);
}

/// A hung process's panic carries what it printed before the timeout.
#[cfg(unix)]
#[test]
#[should_panic(expected = "printed before the hang")]
fn run_with_timeout_reports_output_before_a_hang() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo printed before the hang; sleep 30"]);
    let _ = run_command_with_timeout(cmd, 1);
}

#[test]
fn package_fib_embedded_run_prints_55() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entry = manifest.join("examples/fib.coil");
    let out = std::env::temp_dir().join(format!(
        "coil_fib_pack_{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    let _ = std::fs::remove_file(&out);

    let mut package = Command::new(&bin);
    package.args(["package"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        package.arg("--root").arg(root);
    }
    package.args([
            entry.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--runner",
            embed.to_str().unwrap(),
        ]);
    let status = package
        .status()
        .expect("spawn coil package");
    assert!(status.success(), "package failed");

    let run = run_with_timeout(&out, RUN_SECS);
    assert!(
        run.status.success(),
        "packaged app failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains("2178309"),
        "expected fib(32)=2178309, stdout={stdout}"
    );

    let coil_size = std::fs::metadata(&bin).map(|m| m.len()).unwrap_or(0);
    let packaged_size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    assert!(
        packaged_size < coil_size,
        "expected packaged ({packaged_size}) < full coil ({coil_size}); is coil-embed the runner?"
    );

    let _ = std::fs::remove_file(&out);
}

/// Only `coil-embed` can run a package: the full `coil` never reads an
/// embedded program, so packaging with it as the runner must fail.
#[test]
fn package_rejects_coil_as_runner() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entry = manifest.join("examples/fib.coil");
    let out = std::env::temp_dir().join(format!(
        "coil_fib_pack_full_{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    let _ = std::fs::remove_file(&out);

    let mut package = Command::new(&bin);
    package.args(["package"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        package.arg("--root").arg(root);
    }
    package.args([
        entry.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--runner",
        &bin,
    ]);
    let output = package.output().expect("spawn coil package");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "package with coil as runner succeeded");
    assert!(stderr.contains("coil-embed"), "stderr={stderr}");
    assert!(!out.exists(), "no packaged output expected");
}

#[test]
fn package_ffi_without_native_inventory_fails() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entry = manifest.join("examples/ffi_sum.coil");
    let out = std::env::temp_dir().join(format!(
        "coil_sum_pack_fail_{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    let _ = std::fs::remove_file(&out);

    let mut cmd = Command::new(&bin);
    cmd.args(["package"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.args([
            entry.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--runner",
            embed.to_str().unwrap(),
        ])
        .current_dir(&manifest);
    let status = cmd
        .status()
        .expect("spawn coil package");
    assert!(
        !status.success(),
        "expected package to fail without --ffi-native for sum"
    );
    let _ = std::fs::remove_file(&out);
}

#[test]
fn package_with_native_lock_finds_library_in_cache_or_beside_exe() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let tmp = std::env::temp_dir().join(format!("coil_native_pack_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("native")).unwrap();
    std::fs::create_dir_all(tmp.join("src")).unwrap();

    let so = build_shared_library(&manifest_dir.join("examples/sum.c"), &tmp.join("native"), "sum");
    let lib_name = machine::platform_shared_lib_filename("sum");

    std::fs::write(
        tmp.join("src/main.coil"),
        r#"
extern "sum" {
    fn sum(int a, int b) -> int;
}

fn main() {
    let n = sum(40, 2);
    if n != 42 {
        panic "sum failed";
    }
}
"#,
    )
    .unwrap();

    let out = tmp.join(format!("sum-app{}", std::env::consts::EXE_SUFFIX));
    let packaged = Command::new(&bin)
        .args([
            "package",
            "--allow-dload",
            "sum",
            "--ffi-search-path",
            "./native",
            "src/main.coil",
            "-o",
            out.to_str().unwrap(),
            "--runner",
            embed.to_str().unwrap(),
            "--ffi-native",
            "name=sum,version=0.0.1,path=./native",
        ])
        .current_dir(&tmp)
        .output()
        .expect("package");
    assert!(
        packaged.status.success(),
        "package with --ffi-native should succeed: {}",
        String::from_utf8_lossy(&packaged.stderr)
    );

    let dump = Command::new(&bin)
        .args(["natives", "dump", "--tsv", out.to_str().unwrap()])
        .output()
        .expect("natives dump");
    assert!(dump.status.success(), "natives dump failed");
    let tsv = String::from_utf8_lossy(&dump.stdout);
    assert!(
        tsv.contains(&format!("sum\t0.0.1\t{lib_name}")),
        "tsv={tsv}"
    );
    assert!(tsv.contains("# os="), "missing os comment");

    // The natives cache is `~/.coil/natives`: run with a scratch `HOME`.
    let home = tmp.join("home");
    let natives_root = home.join(".coil").join("natives");
    let run_missing = run_command_with_timeout(
        {
            let mut c = Command::new(&out);
            c.env("HOME", &home);
            c
        },
        15,
    );
    assert!(
        !run_missing.status.success(),
        "expected the dload to fail with the library nowhere"
    );
    let err = String::from_utf8_lossy(&run_missing.stderr);
    assert!(
        err.contains("sum"),
        "stderr={err}"
    );

    // Parse sha from dump JSON for cache path.
    let dump_json = Command::new(&bin)
        .args(["natives", "dump", out.to_str().unwrap()])
        .output()
        .expect("natives dump json");
    assert!(dump_json.status.success());
    let json = String::from_utf8_lossy(&dump_json.stdout);
    let sha = json
        .split("\"sha256\": \"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("sha256 in json");
    let hash16: String = sha.chars().take(16).collect();
    let dest_dir = natives_root
        .join("cache")
        .join("sum")
        .join("0.0.1")
        .join(&hash16);
    std::fs::create_dir_all(&dest_dir).unwrap();
    std::fs::copy(&so, dest_dir.join(&lib_name)).unwrap();

    let run_ok = run_command_with_timeout(
        {
            let mut c = Command::new(&out);
            c.env("HOME", &home);
            c
        },
        15,
    );
    assert!(
        run_ok.status.success(),
        "packaged app failed after cache fill: {}",
        String::from_utf8_lossy(&run_ok.stderr)
    );

    // Beside the executable works too (no cache).
    std::fs::remove_dir_all(&natives_root).unwrap();
    std::fs::copy(&so, out.with_file_name(&lib_name)).unwrap();
    let run_beside = run_command_with_timeout(
        {
            let mut c = Command::new(&out);
            c.env("HOME", &home);
            c
        },
        15,
    );
    assert!(
        run_beside.status.success(),
        "packaged app failed with the library beside it: {}",
        String::from_utf8_lossy(&run_beside.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// A packaged binary keeps `fn_symbols` so its backtraces name functions;
/// `--strip-debug` drops them along with the line table (coil-lang#1490).
#[test]
fn package_backtrace_names_functions_unless_stripped() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_pack_backtrace_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("panic.coil");
    std::fs::write(
        &entry,
        "fn inner(int x) -> int {
    if x > 2 {
        panic(\"boom: x too large\");
    }
    return x;
}

fn main() {
    let v: Vec<int> = [1, 2, 3];
    let i = inner(v[2]);
}
",
    )
    .unwrap();
    for strip in [false, true] {
        let out = dir.join(format!("panic_{strip}{}", std::env::consts::EXE_SUFFIX));
        let mut package = Command::new(&bin);
        package.args(["package", "-O", "0"]);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            package.arg("--root").arg(root);
        }
        if strip {
            package.arg("--strip-debug");
        }
        package.arg(&entry).arg("-o").arg(&out).arg("--runner").arg(&embed);
        assert!(package.status().expect("spawn coil package").success(), "package failed");

        let mut cmd = Command::new(&out);
        cmd.env("COIL_BACKTRACE", "1");
        let run = run_command_with_timeout(cmd, RUN_SECS);
        assert!(!run.status.success(), "strip={strip}: expected a panic");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("boom: x too large"), "strip={strip}: {stderr}");
        if strip {
            assert!(!stderr.contains("in inner"), "strip-debug kept names: {stderr}");
        } else {
            assert!(stderr.contains("in inner at"), "{stderr}");
            assert!(stderr.contains("in main at"), "{stderr}");
            assert!(!stderr.contains("<unknown>"), "{stderr}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `coil package` defaults to `-g1` (names and lines, no byte spans):
/// smaller than `-g2` with the same backtrace. `-g0` keeps nothing
/// (coil-lang#1491).
#[test]
fn package_debug_levels() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_pack_debug_level_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("panic.coil"),
        "fn inner(int x) -> int {
    if x > 2 {
        panic(\"boom: x too large\");
    }
    return x;
}

fn main() {
    let v: Vec<int> = [1, 2, 3];
    let i = inner(v[2]);
}
",
    )
    .unwrap();
    let full = "panic: boom: x too large at panic.coil:3:8
  in inner at panic.coil:3:8
  in main at panic.coil:10:12";
    let bare = "panic: boom: x too large
  in <unknown>
  ... repeated 1 more times";
    let mut sizes = Vec::new();
    for (tag, flag, want) in [("default", None, full), ("g2", Some("-g2"), full), ("g1", Some("-g1"), full), ("g0", Some("-g0"), bare)] {
        let out = dir.join(format!("panic_{tag}{}", std::env::consts::EXE_SUFFIX));
        let mut package = Command::new(&bin);
        package.current_dir(&dir).args(["package", "-O", "0"]);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            package.arg("--root").arg(root);
        }
        package.args(flag);
        package.arg("panic.coil").arg("-o").arg(&out).arg("--runner").arg(&embed);
        assert!(package.status().expect("spawn coil package").success(), "{tag}: package failed");
        sizes.push(std::fs::metadata(&out).unwrap().len());

        let mut cmd = Command::new(&out);
        cmd.current_dir(&dir).env("COIL_BACKTRACE", "1");
        let run = run_command_with_timeout(cmd, RUN_SECS);
        assert!(!run.status.success(), "{tag}: expected a panic");
        assert_eq!(String::from_utf8_lossy(&run.stderr).trim_end(), want, "{tag}");
    }
    let [default, g2, g1, g0] = sizes[..] else { unreachable!() };
    assert_eq!(default, g1, "package defaults to -g1");
    // The runner's native code finds a panic by byte span, so `-g1` keeps them.
    assert!(g0 < g1 && g1 == g2, "sizes -g0 {g0}, -g1 {g1}, -g2 {g2}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build `libcoil.a` in the same private target directory and profile
/// as [`build_matching_coil_embed`], for AOT packages (`COIL_RT_LIB`). Built
/// once per test process, like the runner (#2303).
fn build_matching_coil_rt(coil_bin: &Path) -> PathBuf {
    static RT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    RT.get_or_init(|| build_coil_rt_once(coil_bin)).clone()
}

fn build_coil_rt_once(coil_bin: &Path) -> PathBuf {
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/package-cli-embed");
    let profile_dir = coil_profile_dir(coil_bin);
    let mut args = coil_embed_build_args(&target_dir, &profile_dir);
    let at = args.iter().position(|a| a == "coil-embed").expect("package arg");
    args[at] = "coil-rt".into();
    let mut cargo = Command::new("cargo");
    cargo.args(&args);
    // A section per function, as `scripts/build_runtime.sh` builds it there:
    // the windows-gnu target has none.
    let mut output = target_dir;
    if cfg!(all(windows, target_env = "gnu")) {
        // An explicit target keeps RUSTFLAGS off host build scripts. The
        // compiler linked into machine's slab builder overflows MinGW
        // relocations when every function gets its own section.
        let host = Command::new("rustc").args(["--print", "host-tuple"]).output().expect("rustc host");
        assert!(host.status.success());
        let triple = std::str::from_utf8(&host.stdout).unwrap().trim();
        cargo.args(["--target", triple]).env("RUSTC_BOOTSTRAP", "1").env("RUSTFLAGS", "-Zfunction-sections=yes");
        output.push(triple);
    }
    let status = cargo.status().expect("spawn cargo build -p coil-rt");
    let lib = output.join(&profile_dir).join("libcoil.a");
    assert!(status.success() && lib.is_file(), "libcoil.a missing at {}", lib.display());
    lib
}

/// `libcoil_load.a` built for the profile `coil_bin` was built with: the
/// runtime library of a host that loads `.ccoil` programs.
fn build_matching_coil_load(coil_bin: &Path) -> PathBuf {
    static LOAD: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    LOAD.get_or_init(|| {
        let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/package-cli-embed");
        let profile_dir = coil_profile_dir(coil_bin);
        let mut args = coil_embed_build_args(&target_dir, &profile_dir);
        let at = args.iter().position(|a| a == "coil-embed").expect("package arg");
        args[at] = "coil-load".into();
        let status = Command::new("cargo").args(&args).status().expect("spawn cargo build -p coil-load");
        let lib = target_dir.join(&profile_dir).join("libcoil_load.a");
        assert!(status.success() && lib.is_file(), "libcoil_load.a missing at {}", lib.display());
        lib
    })
    .clone()
}

/// `coil package` that fell back to the JIT runner still succeeds, so a test
/// of an AOT executable has to say it wants one.
fn assert_linked_native_code(package: &std::process::Output) {
    let said = String::from_utf8_lossy(&package.stderr);
    assert!(package.status.success(), "package failed: {said}");
    assert!(!said.contains("packaging the JIT runner"), "fell back to the JIT runner: {said}");
}

/// `coil package` links native code by default (an AOT executable): its
/// output, panic and exit status match the JIT runner's (`coil-embed`) package of the same
/// program, and its calls run natively.
#[test]
fn aot_package_matches_the_jit_runner() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_pack_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = r#"use io::sync::println;
use string::format;
use task::{scope, Scope, Channel};
fn fib(int n) -> int { if n < 2 { return n; } return fib(n - 1) + fib(n - 2); }
gen fn squares(int n) { let i = 0; while i < n { yield i * i; i = i + 1; } }
#[inline(never)]
fn words(int n) -> string { let parts: Vec<string> = []; let i = 0; while i < n { parts.push(format("w%i", i)); i = i + 1; } return parts[n - 1]; }
#[inline(never)]
fn drain(int n) -> int { let g = squares(n); let t = 0; for x in g { t = t + x; } return t; }
#[inline(never)]
fn put(Channel<int> ch, int v) { match ch.send(v) { Result::Ok(_) => {}, Result::Err(_) => panic "closed", } }
#[inline(never)]
fn last(Vec<int> xs, int i) -> int { return xs[i]; }
fn main() {
  let ch: Channel<int> = task::channel(1);
  let r = scope(fn (Scope s) use (ch) { s.spawn(fn () use (ch) { let i = 0; while i < 10 { put(ch, i); i = i + 1; } ch.close(); 0 }); let t = 0; let done = false;
    while !done { match ch.recv() { Result::Ok(v) => { t = t + v; }, Result::Err(_) => { done = true; }, } } return t; });
  let _ = println(format("%i %s %i %i", fib(25), words(40), drain(10), match r { Result::Ok(v) => v, Result::Err(_) => -1 }));
  let _ = println(format("%i", last([1, 2, 3], 3)));
}
"#;
    let entry = dir.join("app.coil");
    std::fs::write(&entry, src).unwrap();
    let package = |out: &Path, extra: &[&str]| {
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(out).args(extra).env("COIL_RT_LIB", &rt);
        let o = cmd.output().expect("spawn coil package");
        assert!(o.status.success(), "package failed: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    let jit = dir.join("app-jit");
    let aot = dir.join("app-aot");
    let _ = package(&jit, &["--runner", embed.to_str().unwrap()]);
    let said = package(&aot, &[]);
    assert!(said.contains("native code for"), "not an AOT package: {said}");
    let jit_run = run_with_timeout(&jit, RUN_SECS);
    let aot_run = run_with_timeout(&aot, RUN_SECS);
    assert_eq!(String::from_utf8_lossy(&jit_run.stdout), String::from_utf8_lossy(&aot_run.stdout));
    assert_eq!(String::from_utf8_lossy(&jit_run.stderr), String::from_utf8_lossy(&aot_run.stderr));
    assert_eq!(jit_run.status.code(), aot_run.status.code());
    assert!(String::from_utf8_lossy(&aot_run.stderr).contains("index out of bounds"));
    // The Rust runtime does the same, and tells of the native code it ran.
    let _ = package(&aot, &["--runtime", "rust"]);
    let mut stats = Command::new(&aot);
    stats.env("COIL_NATIVE_STATS", "1");
    let stats = run_command_with_timeout(stats, RUN_SECS);
    let err = String::from_utf8_lossy(&stats.stderr);
    // Every body compiled: the driver runs the whole program.
    assert!(err.lines().any(|l| l == "native: the driver ran the program"), "stats: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every action of the cancellation state machine (dropping a task that
/// never started, leaving a finished one, holding a cancel for a `shield`,
/// waking a task out of a task-channel or a thread wait) does in an AOT
/// executable what `tests/tasks/cancel_actions.coil` says it does.
#[test]
fn aot_package_runs_task_cancellation() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_cancel_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tasks/cancel_actions.coil");
    let src = std::fs::read_to_string(&entry).unwrap();
    let expected = src
        .lines()
        .find_map(|l| l.strip_prefix("// @output "))
        .expect("an `// @output` header")
        .replace("\\n", "\n");
    let exe = dir.join("cancel");
    let mut cmd = Command::new(&bin);
    cmd.arg("package");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let package = cmd.arg(&entry).arg("-o").arg(&exe).env("COIL_RT_LIB", &rt).output().expect("spawn coil package");
    assert_linked_native_code(&package);
    let run = run_with_timeout(&exe, RUN_SECS);
    assert!(run.status.success(), "stderr: {}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"), expected);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `signal::on` handler runs in an AOT executable as under the JIT: a
/// `Continue` handler keeps the program going, an `Exit` one unwinds `main`
/// with its `defer` and ends the process with the handler's code (#3281:
/// the job runner was linked only with the thread natives, so the
/// handler's call was refused and the signal's default action ended it).
#[cfg(unix)]
#[test]
fn aot_package_runs_signal_handlers() {
    use std::io::{BufRead, BufReader, Read};
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_signals_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = r#"use signal::{Signal, Action, on};
use io::sync::println;
use clock::sleep_ms;

fn main() {
    let _ = on(Signal::Hangup, fn (Signal s) {
        let _ = println("hup");
        return Action::Continue;
    });
    let _ = on(Signal::Terminate, fn (Signal s) => Action::Exit(7));
    defer {
        let _ = println("deferred");
    }
    let _ = println("ready");
    let i = 0;
    while i < 3000 {
        sleep_ms(10);
        i = i + 1;
    }
    let _ = println("not stopped");
}
"#;
    let entry = dir.join("sig.coil");
    std::fs::write(&entry, src).unwrap();
    let exe = dir.join("sig");
    let mut cmd = Command::new(&bin);
    cmd.arg("package");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.arg(&entry).arg("-o").arg(&exe).env("COIL_RT_LIB", &rt);
    let package = cmd.output().expect("spawn coil package");
    assert_linked_native_code(&package);
    let mut child = Command::new(&exe)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the package");
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    assert_eq!(first.trim(), "ready", "the program did not start");
    let pid = child.id().to_string();
    for sig in ["HUP", "TERM"] {
        let sent = Command::new("kill").args(["-s", sig, &pid]).status().expect("kill");
        assert!(sent.success());
        thread::sleep(Duration::from_millis(300));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(RUN_SECS);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("the program did not stop");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let mut rest = String::new();
    out.read_to_string(&mut rest).unwrap();
    let mut err = String::new();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert_eq!(rest, "hup\ndeferred\n", "stderr: {err}");
    assert_eq!(err, "");
    assert_eq!(status.code(), Some(7), "{status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fresh compiles of one program with one `coil` give the same
/// executable: nothing between MIR and the object file follows a map's
/// random order (#3189: instruction counts swung by 2% between compiles).
#[test]
fn aot_package_is_the_same_on_every_compile() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_same_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/perf/elem_grid_hot.coil");
    let build = |k: usize| {
        // One file name in its own folder: a linker may record the name.
        let sub = dir.join(k.to_string());
        std::fs::create_dir_all(&sub).unwrap();
        let out = sub.join("app");
        let mut cmd = Command::new(&bin);
        cmd.arg("package").arg("--no-build-cache").args(["--fold-calls", "off", "--auto-par", "off"]);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(&out).env("COIL_RT_LIB", &rt);
        let o = cmd.output().expect("spawn coil package");
        assert_linked_native_code(&o);
        without_link_time_stamp(std::fs::read(&out).unwrap())
    };
    let first = build(0);
    for k in 1..4 {
        assert!(build(k) == first, "compile {k} differs from the first");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PE image records when it was linked (`TimeDateStamp`) and a
/// checksum over the whole file; zero both so two links compare by code.
/// ELF and Mach-O images record neither.
fn without_link_time_stamp(mut image: Vec<u8>) -> Vec<u8> {
    if image.starts_with(b"MZ") && image.len() >= 0x40 {
        let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
        if image.len() >= pe + 24 + 68 && image[pe..pe + 4] == *b"PE\0\0" {
            image[pe + 8..pe + 12].fill(0);
            image[pe + 24 + 64..pe + 24 + 68].fill(0);
        }
    }
    image
}

/// An AOT executable starts in its own `__start`: statics, consts restored
/// from a snapshot and module setup run in order before `main`, as on the
/// JIT runner, and a panic's backtrace (in `main` or in a static's
/// initializer) names no frame of its own.
#[test]
fn aot_package_starts_as_the_jit_runner_does() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_start_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let programs = [
        ("ok", r#"use io::sync::println;
use string::format;
fn forty() -> int { return 40; }
const VERSION = forty() + 2;
const NAMES: Vec<string> = ["a", "bc", "def"];
static let count: int = forty();
static let greeting: string = format("hi %i", count + 1);
fn main() {
  count = count + 1;
  let _ = println(format("%i %i %s %s", VERSION, count, greeting, NAMES[2]));
}
"#),
        ("main_panics", r#"#[inline(never)]
fn inner(int x) -> int { if x > 2 { panic("boom"); } return x; }
static let limit: int = 3;
fn main() { let _ = inner(limit); }
"#),
        ("static_panics", r#"#[inline(never)]
fn check(int x) -> int { if x > 2 { panic("bad static"); } return x; }
static let a: int = check(5);
fn main() { let _ = a; }
"#),
    ];
    for (name, src) in programs {
        let entry = dir.join(format!("{name}.coil"));
        std::fs::write(&entry, src).unwrap();
        let package = |out: &Path, extra: &[&str]| {
            let mut cmd = Command::new(&bin);
            cmd.arg("package");
            for root in compiler::Pipeline::workspace_language_extra_roots() {
                cmd.arg("--root").arg(root);
            }
            cmd.arg(&entry).arg("-o").arg(out).args(extra).env("COIL_RT_LIB", &rt);
            let o = cmd.output().expect("spawn coil package");
            assert!(o.status.success(), "{name}: package failed: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stderr).into_owned()
        };
        let jit = dir.join(format!("{name}-jit"));
        let aot = dir.join(format!("{name}-aot"));
        let _ = package(&jit, &["--runner", embed.to_str().unwrap()]);
        let said = package(&aot, &[]);
        assert!(said.contains("native code for"), "{name}: not an AOT package: {said}");
        let run = |exe: &Path| {
            let mut cmd = Command::new(exe);
            cmd.env("COIL_BACKTRACE", "1");
            run_command_with_timeout(cmd, RUN_SECS)
        };
        let (jit_run, aot_run) = (run(&jit), run(&aot));
        assert_eq!(String::from_utf8_lossy(&jit_run.stdout), String::from_utf8_lossy(&aot_run.stdout), "{name}");
        assert_eq!(String::from_utf8_lossy(&jit_run.stderr), String::from_utf8_lossy(&aot_run.stderr), "{name}");
        assert_eq!(jit_run.status.code(), aot_run.status.code(), "{name}");
        assert!(!String::from_utf8_lossy(&aot_run.stderr).contains("__start"), "{name}");
        if name == "ok" {
            assert_eq!(String::from_utf8_lossy(&aot_run.stdout), "42 41 hi 41 def\n");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `coil-embed` is a runner with no interpreter, and a stripped binary cannot show it:
/// its own build resolves `machine` without the feature. A workspace build
/// unifies it back, so releases build it alone.
#[test]
fn coil_embed_resolves_no_vm() {
    let out = Command::new("cargo")
        .args(["tree", "--offline", "-p", "coil-embed", "-e", "features", "-i", "machine"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("spawn cargo tree");
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(tree.contains("coil-embed"), "{tree}");
    assert!(!tree.contains("feature \"vm\""), "{tree}");
}

/// More parameters than registers need no interpreter: both kinds of executable run
/// such a body.
#[test]
fn a_package_runs_a_body_of_many_parameters() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_many_params_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let params: Vec<String> = (0..17).map(|i| format!("int a{i}")).collect();
    let sum: Vec<String> = (0..17).map(|i| format!("a{i}")).collect();
    let args: Vec<String> = (1..=17).map(|i| i.to_string()).collect();
    let src = format!(
        "use io::sync::println;\nuse string::format;\n#[inline(never)]\nfn wide({}) -> int {{ return {}; }}\nfn main() {{ let _ = println(format(\"%i\", wide({}))); }}\n",
        params.join(", "),
        sum.join(" + "),
        args.join(", ")
    );
    let entry = dir.join("app.coil");
    std::fs::write(&entry, src).unwrap();
    let out = dir.join("app");
    for extra in [&[][..], &["--no-aot".as_ref(), "--runner".as_ref(), embed.as_os_str()]] {
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        let made = cmd.arg(&entry).arg("-o").arg(&out).args(extra).env("COIL_RT_LIB", &rt).output().expect("spawn coil package");
        assert!(made.status.success(), "{extra:?}: {}", String::from_utf8_lossy(&made.stderr));
        let run = run_with_timeout(&out, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "153\n", "{extra:?}");
        assert_eq!(run.status.code(), Some(0), "{extra:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An AOT executable's `env::args()` is its own argv, program name first
/// (#3145: on musl std never saw it, as the runtime's `main` is C's).
#[test]
fn aot_package_sees_its_arguments() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_argv_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("app.coil");
    std::fs::write(
        &entry,
        "use env::args;\nuse io::sync::println;\nfn main() {\n    let argv = match args() {\n        Result::Ok(a) => a,\n        Result::Err(_) => Vec::new(),\n    };\n    let i = 1;\n    while i < argv.len() {\n        let _ = println(argv[i]);\n        i = i + 1;\n    }\n}\n",
    )
    .unwrap();
    let out = dir.join("app");
    let mut cmd = Command::new(&bin);
    cmd.arg("package");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    cmd.arg(&entry).arg("-o").arg(&out).env("COIL_RT_LIB", &rt);
    let o = cmd.output().expect("spawn coil package");
    assert_linked_native_code(&o);
    let mut run = Command::new(&out);
    run.args(["--version", "two words"]);
    let run = run_command_with_timeout(run, RUN_SECS);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "--version\ntwo words\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--strip-symbols` sets what the AOT executable keeps: `none` is the
/// largest, the default (`debug`) drops debug info, `all` also the symbol
/// table. Each runs the same.
#[test]
fn aot_package_strips_symbols_as_asked() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_strip_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("app.coil");
    std::fs::write(&entry, "use io::sync::println;\nfn main() {\n    let _ = println(\"stripped\");\n}\n").unwrap();
    let mut sizes = Vec::new();
    for extra in [&["--strip-symbols", "none"][..], &[], &["--strip-symbols", "all"]] {
        let out = dir.join(format!("app{}", sizes.len()));
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(&out).args(extra).env("COIL_RT_LIB", &rt);
        let o = cmd.output().expect("spawn coil package");
        assert_linked_native_code(&o);
        let run = run_with_timeout(&out, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "stripped\n", "{extra:?}");
        sizes.push(std::fs::metadata(&out).unwrap().len());
    }
    let [none, debug, all] = sizes[..] else { unreachable!() };
    assert!(none > debug && debug > all, "none {none}, debug {debug}, all {all}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--target-cpu` picks the CPUs the AOT code runs on: the default
/// (`baseline`) and `native` both run here and print the same, and a name
/// that is no CPU of the target is refused before anything compiles
/// (#3156).
#[test]
fn aot_package_takes_a_target_cpu() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_target_cpu_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("app.coil");
    std::fs::write(
        &entry,
        "use io::sync::println;\nuse string::format;\n\nfn main() {\n    let v = [1.5, 2.5, 3.5];\n    let _ = println(format(\"%f\", v[0] * v[1] + v[2]));\n}\n",
    )
    .unwrap();
    let package = |extra: &[&str], out: &Path| {
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(out).args(extra).env("COIL_RT_LIB", &rt);
        cmd.output().expect("spawn coil package")
    };
    for extra in [&[][..], &["--target-cpu", "baseline"], &["--target-cpu", "native"]] {
        let out = dir.join("app");
        let o = package(extra, &out);
        assert_linked_native_code(&o);
        let run = run_with_timeout(&out, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "7.25\n", "{extra:?}");
    }
    let o = package(&["--target-cpu", "no-such-cpu"], &dir.join("bad"));
    assert!(!o.status.success());
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("--target-cpu no-such-cpu"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A program with no FFI call links none of the Rust runtime's FFI code: the
/// link drops the functions nothing reaches. On windows-gnu that takes lld
/// and a runtime built with a section per function (`--gc-sections` under
/// GNU ld keeps every function there: it keeps every `.pdata` entry).
#[test]
fn aot_package_drops_unreached_runtime_code() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_gc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("app.coil");
    std::fs::write(&entry, "use io::sync::println;\nfn main() {\n    let _ = println(\"no ffi\");\n}\n").unwrap();
    let out = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(&bin);
    cmd.arg("package");
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    // The default keeps the symbol table, which names every function the
    // executable keeps, and drops the debug info, which names the rest too.
    cmd.arg(&entry).arg("-o").arg(&out).args(["--runtime", "rust"]).env("COIL_RT_LIB", &rt);
    assert_linked_native_code(&cmd.output().expect("spawn coil package"));
    let run = run_with_timeout(&out, RUN_SECS);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "no ffi\n");
    let image = std::fs::read(&out).unwrap();
    // `machine::ffi::call::prepare_cif`: reached only through `coil_ffi_link`.
    assert!(!image.windows(11).any(|w| w == b"prepare_cif"), "a program with no FFI call links the runtime's FFI code");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--link-static` links an `extern` block's library into the AOT
/// executable: it runs with no shared library anywhere, and the interpreter runner
/// cannot take one. Every library linked and every call direct (a
/// variadic one with more integers than registers and a sized integer
/// too), the executable links no libffi, on windows-gnu too.
#[test]
fn aot_package_links_extern_libraries_statically() {
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_static_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let obj = dir.join("sum.o");
    let cc = Command::new("cc").args(["-c", "-fPIC", "-o"]).arg(&obj).arg(manifest.join("examples/sum.c")).status();
    if !cc.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no C compiler");
        return;
    }
    let lib = dir.join("libsum.a");
    assert!(Command::new("ar").arg("rcs").arg(&lib).arg(&obj).status().expect("spawn ar").success());
    let entry = dir.join("app.coil");
    std::fs::write(
        &entry,
        "use io::sync::println;\nuse string::format;\nextern \"sum\" {\n    fn sum(int a, int b) -> int;\n    fn va_mix(string kinds, ...) -> float;\n    fn trunc32(int x) -> int32;\n}\n\
         fn main() {\n    let _ = println(format(\"%i\", sum(40, 2)));\n    \
         let _ = println(format(\"%f %i\", va_mix(\"iiiiiiid\", 1, 2, 3, 4, 5, 6, 7, 0.5), trunc32(4294967297)));\n}\n",
    )
    .unwrap();
    let package = |out: &Path, extra: &[&str]| {
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(out).args(["--allow-dload", "sum", "--dload-trusted", "sum"]).args(extra).env("COIL_RT_LIB", &rt);
        cmd.output().expect("spawn coil package")
    };
    let exe = dir.join("app");
    let out = package(&exe, &["--link-static", lib.to_str().unwrap()]);
    assert_linked_native_code(&out);
    // Run where no `libsum` can be found.
    let mut run = Command::new(&exe);
    run.current_dir(std::env::temp_dir());
    let run = run_command_with_timeout(run, RUN_SECS);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n144.0 1\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(run.status.code(), Some(0));
    // `ffi_prep_cif_machdep` is libffi's own (every port defines it, and
    // `ffi_prep_cif` calls it); the runtime never names it, so neither do
    // the stubs a windows-gnu executable gets in libffi's place (#2907).
    let image = std::fs::read(&exe).unwrap();
    assert!(!image.windows(20).any(|w| w == b"ffi_prep_cif_machdep"), "a program of direct calls to linked libraries links libffi");
    let jit = package(&dir.join("app-jit"), &["--no-aot", "--link-static", lib.to_str().unwrap()]);
    assert!(!jit.status.success());
    assert!(String::from_utf8_lossy(&jit.stderr).contains("--link-static"), "{}", String::from_utf8_lossy(&jit.stderr));
    let _ = std::fs::remove_dir_all(&dir);
}

mod linked {
    use super::*;

    /// `coil package` of `src` with `args`, for the tests of what it writes.
    fn package_to(dir: &Path, out: &Path, src: &str, args: &[&str]) -> std::process::Output {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let rt = build_matching_coil_rt(Path::new(&bin));
        let entry = dir.join("app.coil");
        std::fs::write(&entry, src).unwrap();
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(out).args(args).env("COIL_RT_LIB", &rt);
        cmd.output().expect("spawn coil package")
    }

    /// Run `test` with the flags of each runtime a program links: the one
    /// written in Coil, which is the default, and the Rust one.
    fn on_each_runtime(test: fn(&[&str])) {
        test(&[]);
        test(&["--runtime", "rust"]);
    }

    /// The C host of a loaded `.ccoil`, for the same program linked in.
    fn linked_host(c: &str) -> String {
        c.replace("coil_runtime_load(const char *path)", "coil_runtime_new(void)")
            .replace("coil_runtime_load(argv[1])", "coil_runtime_new()")
            .replace("coil_runtime_lookup(coil_runtime *rt, const char *name)", "coil_export_lookup(const char *name)")
            .replace("coil_runtime_lookup(rt, ", "coil_export_lookup(")
    }

    /// `cc INPUTS -o OUT` with the libraries the runtime needs, as `coil package`
    /// says to link.
    fn link(inputs: &[&Path], out: &Path) {
        let libs: &[&str] = if cfg!(target_os = "macos") {
            &["-liconv", "-lSystem", "-lc", "-lm"]
        } else if cfg!(windows) {
            &["-lkernel32", "-lntdll", "-luserenv", "-lws2_32", "-ldbghelp", "-lbcrypt", "-lsynchronization"]
        } else {
            &["-ldl", "-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-lc"]
        };
        let o = Command::new("cc").args(inputs).arg("-o").arg(out).args(libs).output().expect("spawn cc");
        assert!(o.status.success(), "cc: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// A C host's stdout, with Windows' text-mode `\r\n` as `\n`.
    fn c_stdout(run: &std::process::Output) -> String {
        String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n")
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coil_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const HELLO: &str = "use io::sync::println;\nfn main() { let _ = println(\"hello\"); }\n";

    #[test]
    fn counted_library_releases_rows_between_host_calls() {
        on_each_runtime(counted_library_releases_rows_between_host_calls_on);
    }

    fn counted_library_releases_rows_between_host_calls_on(runtime: &[&str]) {
        let dir = temp_dir("embed_counted_rows");
        let lib = dir.join("librows.a");
        let src = r#"
use gc::{weak, upgrade, collect};
shared class Row { pub key: int, pub label: string, }

#[inline(never)]
fn build(int key) {
    let rows: Vec<Row> = [];
    for i in 0..8 {
        rows.push(new Row(i, "record"));
    }
    return weak(rows[key]);
}

extern fn survivors() -> int {
    let count = 0;
    for i in 0..8 {
        let w = build(i);
        collect();
        count += match upgrade(w) {
            Option::Some(_) => 1,
            Option::None => 0,
        };
    }
    return count;
}
"#;
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib", "--memory", "rc", "-O2"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, r#"
#include "rows.h"
#include <stdio.h>
int main(void) {
    coil_runtime *rt = coil_runtime_new();
    if (!rt) return 1;
    for (int i = 0; i < 4; ++i) {
        long long live = survivors();
        if (coil_runtime_panicked(rt) || !coil_runtime_collect(rt)) return 2;
        coil_stats stats = {0};
        coil_runtime_stats(rt, &stats);
        if (stats.handles) return 3;
        printf("%lld\n", live);
    }
    coil_runtime_free(rt);
    return 0;
}
"#).unwrap();
        let exe = dir.join("host");
        link(&[&c, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(c_stdout(&run), "0\n0\n0\n0\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The program is in the image: the executable need not read its own file.
    #[cfg(unix)]
    #[test]
    fn an_aot_executable_carries_its_program_in_the_image() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("aot_image");
        let exe = dir.join("app");
        let o = package_to(&dir, &exe, HELLO, &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(common::read_package_trailer(&std::fs::read(&exe).unwrap()).is_none(), "nothing is appended");
        // Execute only: no reading the file back.
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o111)).unwrap();
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n", "{}", String::from_utf8_lossy(&run.stderr));
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_package_is_found_inside_an_aot_executable() {
        let dir = temp_dir("aot_find");
        let exe = dir.join("app");
        let o = package_to(&dir, &exe, HELLO, &["--runtime", "rust"]);
        assert_linked_native_code(&o);
        let data = std::fs::read(&exe).unwrap();
        let package = common::find_linked_package(&data).expect("a linked package");
        let trailer = common::read_package_trailer(package).expect("its trailer");
        assert!(trailer.is_linked());
        assert!(common::embedded_archive_slice(package, trailer).is_some_and(|a| !a.is_empty()));
        // The runtime written in Coil runs without the archive, so the
        // executable has only what `coil natives dump` reads.
        let o = package_to(&dir, &exe, HELLO, &[]);
        assert_linked_native_code(&o);
        let data = std::fs::read(&exe).unwrap();
        let package = common::find_linked_package(&data).expect("a linked package");
        let trailer = common::read_package_trailer(package).expect("its trailer");
        assert!(trailer.is_linked());
        assert!(common::embedded_archive_slice(package, trailer).is_none_or(<[u8]>::is_empty));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_object_links_with_the_runtime_into_a_program() {
        on_each_runtime(an_object_links_with_the_runtime_into_a_program_on);
    }

    fn an_object_links_with_the_runtime_into_a_program_on(runtime: &[&str]) {
        let dir = temp_dir("emit_obj");
        let obj = dir.join("app.o");
        let o = package_to(&dir, &obj, HELLO, &[&["--emit", "obj"], runtime].concat());
        let said = String::from_utf8_lossy(&o.stderr);
        assert!(o.status.success(), "{said}");
        assert!(said.contains("link it with: cc"), "{said}");
        let bin = std::env::var("CARGO_BIN_EXE_coil").unwrap();
        let rt = build_matching_coil_rt(Path::new(&bin));
        let exe = dir.join("app");
        // The runtime written in Coil is in the object.
        if runtime.contains(&"rust") {
            link(&[&obj, &rt], &exe);
        } else {
            link(&[&obj], &exe);
        }
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n", "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--emit shared`: a shared library a host opens at run time, with the
    /// program's `extern fn`s and the embedding API exported and the
    /// runtime's own symbols hidden.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_opens_a_shared_library_and_calls_its_extern_fns() {
        let dir = temp_dir("emit_shared");
        let lib = dir.join("libgame.so");
        let src = "use io::sync::println;\nuse string::format;\nstatic let total: int = 0;\n\
                   extern fn update(int frame) -> int {\n    total = total + frame;\n    return total;\n}\n\
                   extern fn greet(string name) {\n    let _ = println(format(\"hello, %s\", name));\n}\n";
        let o = package_to(&dir, &lib, src, &["--emit", "shared"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <dlfcn.h>\n#include <stdint.h>\n#include <stdio.h>\n\
             int main(int argc, char **argv) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 void *h = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);\n    if (!h) { printf(\"dlopen: %s\\n\", dlerror()); return 1; }\n\
                 void *(*rt_new)(void) = (void *(*)(void))dlsym(h, \"coil_runtime_new\");\n\
                 int64_t (*update)(int64_t) = (int64_t (*)(int64_t))dlsym(h, \"update\");\n\
                 void (*greet)(const char *) = (void (*)(const char *))dlsym(h, \"greet\");\n\
                 if (!rt_new || !update || !greet) { printf(\"missing export\\n\"); return 1; }\n\
                 if (!rt_new()) { printf(\"no runtime\\n\"); return 1; }\n\
                 int64_t t = 0;\n    for (int f = 0; f < 4; f++) t = update(f);\n    printf(\"total %lld\\n\", (long long)t);\n\
                 greet(\"host\");\n\
                 printf(\"hidden %d\\n\", dlsym(h, \"coil_strategy_alloc\") == NULL);\n    return 0;\n}\n",
        )
        .unwrap();
        let exe = dir.join("host");
        let cc = Command::new("cc").arg(&c).arg("-o").arg(&exe).arg("-ldl").output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let mut cmd = Command::new(&exe);
        cmd.arg(&lib);
        let run = run_command_with_timeout(cmd, RUN_SECS);
        assert_eq!(c_stdout(&run), "total 6\nhello, host\nhidden 1\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program with both `main` and an `extern fn` defines both: the
    /// desktop runs `main`, a host calls the export (#3512).
    #[test]
    fn an_object_defines_main_and_extern_fns() {
        on_each_runtime(an_object_defines_main_and_extern_fns_on);
    }

    fn an_object_defines_main_and_extern_fns_on(runtime: &[&str]) {
        let dir = temp_dir("emit_obj_main_export");
        let obj = dir.join("app.o");
        let src = "use io::sync::println;\nuse string::format;\n\
                   extern fn frame(int n) -> int {\n    return n + 1;\n}\n\
                   extern fn unused(int n) -> int {\n    return n * 3;\n}\n\
                   fn main() {\n    let _ = println(format(\"frame %i\", frame(1)));\n}\n";
        let o = package_to(&dir, &obj, src, &[&["--emit", "obj"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        if cfg!(unix) {
            let nm = Command::new("nm").arg("-g").arg("--defined-only").arg(&obj).output().expect("spawn nm");
            let syms = String::from_utf8_lossy(&nm.stdout);
            for want in ["main", "frame", "unused"] {
                let mangled = if cfg!(target_os = "macos") { format!("_{want}") } else { want.to_string() };
                assert!(syms.lines().any(|l| l.split_whitespace().last() == Some(mangled.as_str())), "`{want}` not defined in:\n{syms}");
            }
        }
        let bin = std::env::var("CARGO_BIN_EXE_coil").unwrap();
        let rt = build_matching_coil_rt(Path::new(&bin));
        let exe = dir.join("app");
        if runtime.contains(&"rust") {
            link(&[&obj, &rt], &exe);
        } else {
            link(&[&obj], &exe);
        }
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), "frame 2\n", "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An object for the host's link carries DWARF for its code: the line
    /// table names the source file, and each function has its Coil name
    /// (docs/internals/embedding.md, phase 6). It still links and runs.
    #[test]
    fn an_object_carries_dwarf_for_its_functions() {
        let dir = temp_dir("emit_obj_dwarf");
        let obj = dir.join("app.o");
        let src = "use io::sync::println;\nuse string::format;\n\nfn twice_it(int x) -> int {\n    return x * 2;\n}\n\nfn main() {\n    let f = twice_it;\n    let _ = println(format(\"%i\", f(21)));\n}\n";
        let o = package_to(&dir, &obj, src, &["--emit", "obj"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let bytes = std::fs::read(&obj).unwrap();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"debug_line") && has(b"debug_info"), "no DWARF sections");
        assert!(has(b"app.coil"), "the line table does not name app.coil");
        assert!(has(b"twice_it\0"), "no subprogram for twice_it");
        let exe = dir.join("app");
        link(&[&obj], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n", "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An executable that keeps its debug info describes each function's
    /// named locals with their types, so a native debugger prints them: an
    /// `int` as a number, a class instance as a pointer to its class
    /// (docs/internals/embedding.md, phase 6). With gdb installed, the
    /// test stops in `show` and reads them. Not on macOS, whose linker
    /// leaves DWARF in the objects.
    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn dwarf_describes_locals_and_their_types() {
        let dir = temp_dir("dwarf_locals");
        let exe = dir.join("app");
        let src = "use io::sync::println;\nuse string::format;\n\nclass Point {\n    pub x: int,\n    pub y: int,\n}\n\n\
                   fn show(Point p, string label) -> int {\n    let total = p.x + p.y;\n    let _ = println(format(\"%s %i\", label, total));\n    return total;\n}\n\n\
                   fn main() {\n    let p = new Point(3, 4);\n    let _ = show(p, \"pt\");\n}\n";
        let o = package_to(&dir, &exe, src, &["-O", "g", "--strip-symbols", "none"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let bytes = std::fs::read(&exe).unwrap();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        for name in [&b"total\0"[..], b"label\0", b"Point\0", b"string\0"] {
            assert!(has(name), "no DWARF entry named {}", String::from_utf8_lossy(name));
        }
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "pt 7\n", "{}", String::from_utf8_lossy(&run.stderr));
        let gdb = Command::new("gdb")
            .args(["-q", "-batch", "-ex", "break app.coil:11", "-ex", "run", "-ex", "info locals", "-ex", "ptype p"])
            .arg(&exe)
            .output();
        match gdb {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(text.contains("show (") && text.contains("total = 7"), "gdb:\n{text}");
                assert!(text.contains("struct Point"), "gdb:\n{text}");
            }
            _ => eprintln!("gdb not available: the DWARF was not read back"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_static_library_links_alone_into_a_program() {
        on_each_runtime(a_static_library_links_alone_into_a_program_on);
    }

    fn a_static_library_links_alone_into_a_program_on(runtime: &[&str]) {
        let dir = temp_dir("emit_lib");
        let lib = dir.join("libapp.a");
        let o = package_to(&dir, &lib, HELLO, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let exe = dir.join("app");
        link(&[&lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n", "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host application owns `main` and calls the program's `extern fn`s
    /// each frame (docs/internals/embedding.md): statics live across calls, a
    /// panic is reported and stops calls until cleared, and the header
    /// `--emit` writes declares it all.
    #[test]
    fn a_host_main_calls_extern_fns() {
        on_each_runtime(a_host_main_calls_extern_fns_on);
    }

    fn a_host_main_calls_extern_fns_on(runtime: &[&str]) {
        let dir = temp_dir("embed_host");
        let lib = dir.join("libgame.a");
        let src = "use io::sync::println;\nuse string::format;\nstatic let total: int = 0;\n\
                   extern fn update(float dt, int frame) -> int {\n    total = total + frame;\n    return total;\n}\n\
                   extern fn greet(string name) {\n    let _ = println(format(\"hello, %s\", name));\n}\n\
                   extern fn boom(int x) -> int {\n    if x > 2 {\n        panic \"boom\";\n    }\n    return x;\n}\n";
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let header = std::fs::read_to_string(dir.join("game.h")).expect("game.h beside libgame.a");
        for decl in ["coil_runtime *coil_runtime_new(void);", "int64_t update(double, int64_t);", "void greet(const char *);", "int64_t boom(int64_t);"] {
            assert!(header.contains(decl), "{decl} not in:\n{header}");
        }
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include \"game.h\"\n\
             int main(void) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 coil_runtime *rt = coil_runtime_new();\n    if (!rt) { printf(\"no runtime: %s\\n\", coil_last_error()); return 1; }\n\
                 int64_t t = 0;\n    for (int f = 0; f < 4; f++) t = update(0.016, f);\n    printf(\"total %lld\\n\", (long long)t);\n\
                 greet(\"host\");\n\
                 int64_t b = boom(5);\n    printf(\"boom %lld %d\\n\", (long long)b, coil_runtime_panicked(rt));\n\
                 printf(\"blocked %lld\\n\", (long long)update(0.0, 1));\n\
                 coil_runtime_clear_panic(rt);\n    printf(\"cleared %lld\\n\", (long long)update(0.0, 10));\n\
                 coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        let stdout = c_stdout(&run);
        assert_eq!(stdout, "total 6\nhello, host\nboom 0 1\nblocked 0\ncleared 16\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        assert!(String::from_utf8_lossy(&run.stderr).contains("panic: boom"), "{}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(run.status.code(), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Objects cross to the host as handles, strings come back as C
    /// strings, an `extern fn` takes more than a callback's 5 parameters,
    /// and the host finds one by name (docs/internals/embedding.md, phase 2).
    #[test]
    fn extern_fns_pass_objects_as_handles_and_return_strings() {
        on_each_runtime(extern_fns_pass_objects_as_handles_and_return_strings_on);
    }

    fn extern_fns_pass_objects_as_handles_and_return_strings_on(runtime: &[&str]) {
        let dir = temp_dir("embed_handles");
        let lib = dir.join("libgame.a");
        let src = "use io::sync::println;\nuse string::format;\n\
                   class Player {\n    pub name: string,\n    pub hp: int,\n}\n\
                   impl Player {\n    fn drop() {\n        let _ = println(format(\"drop %s\", self.name));\n    }\n}\n\
                   extern fn spawn(string name, int hp) -> Player {\n    return new Player(name, hp);\n}\n\
                   extern fn hit(Player p, int dmg) -> int {\n    p.hp = p.hp - dmg;\n    return p.hp;\n}\n\
                   extern fn describe(Player p) -> string {\n    return format(\"%s has %i hp\", p.name, p.hp);\n}\n\
                   extern fn mix(int a, float b, int c, float d, int e, float f, int g, float h, int i, bool j) -> float {\n\
                       let n = a + c + e + g + i;\n    if j {\n        n = n + 1;\n    }\n    return (n as float) + b + d + f + h;\n}\n";
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let header = std::fs::read_to_string(dir.join("game.h")).expect("game.h beside libgame.a");
        for decl in [
            "typedef uint64_t coil_handle;",
            "coil_handle spawn(const char *, int64_t);",
            "int64_t hit(coil_handle, int64_t);",
            "const char * describe(coil_handle);",
            "double mix(int64_t, double, int64_t, double, int64_t, double, int64_t, double, int64_t, bool);",
        ] {
            assert!(header.contains(decl), "{decl} not in:\n{header}");
        }
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include \"game.h\"\n\
             typedef int64_t (*hit_fn)(coil_handle, int64_t);\n\
             int main(void) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n    coil_runtime *rt = coil_runtime_new();\n\
                 coil_handle p = spawn(\"ana\", 10);\n    printf(\"hp %lld\\n\", (long long)hit(p, 3));\n\
                 printf(\"%s\\n\", describe(p));\n\
                 printf(\"mix %.1f\\n\", mix(1, 0.5, 2, 0.5, 3, 0.5, 4, 0.5, 5, true));\n\
                 hit_fn f = (hit_fn)coil_export_lookup(\"hit\");\n\
                 printf(\"lookup %lld %d\\n\", (long long)f(p, 2), coil_export_lookup(\"nope\") == NULL);\n\
                 int r = coil_handle_release(p);\n    printf(\"released %d\\n\", r);\n\
                 long long stale = hit(p, 1);\n    printf(\"stale %lld %d %d\\n\", stale, coil_last_error() != NULL, coil_handle_release(p));\n\
                 coil_handle q = spawn(\"bo\", 5);\n    printf(\"q %d\\n\", q != 0 && q != p);\n\
                 coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(
            c_stdout(&run),
            "hp 7\nana has 7 hp\nmix 18.0\nlookup 5 1\ndrop ana\nreleased 1\nstale 0 1 0\nq 1\ndrop bo\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.status.code(), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An extern struct crosses by pointer: a parameter is `const T *`, a
    /// result goes through a trailing `T *out`, and the header lays the
    /// struct out as the runtime does (docs/internals/embedding.md, phase 2b).
    #[test]
    fn extern_fns_take_and_return_extern_structs_by_pointer() {
        on_each_runtime(extern_fns_take_and_return_extern_structs_by_pointer_on);
    }

    fn extern_fns_take_and_return_extern_structs_by_pointer_on(runtime: &[&str]) {
        let dir = temp_dir("embed_structs");
        let lib = dir.join("libgame.a");
        let src = "extern struct Vec2 {\n    x: float,\n    y: float,\n};\n\
                   extern struct Body {\n    at: Vec2,\n    mass: int32,\n    alive: bool,\n    w: float32,\n    m: [float32; 4],\n};\n\
                   extern fn step(Body b, float dt) -> Body {\n\
                       return { at: { x: b.at.x + dt, y: b.at.y * 2.0 }, mass: b.mass + 1, alive: !b.alive, w: b.w * 2.0, m: [b.m[3], b.m[2], b.m[1], b.m[0]] };\n}\n\
                   extern fn mass(Body b) -> int {\n    return b.mass;\n}\n";
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let header = std::fs::read_to_string(dir.join("game.h")).expect("game.h beside libgame.a");
        for decl in ["typedef struct Vec2 {", "    Vec2 at;", "    int32_t mass;", "    float w;", "    float m[4];", "void step(const Body *, double, Body *out);", "int64_t mass(const Body *);"] {
            assert!(header.contains(decl), "{decl} not in:\n{header}");
        }
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include \"game.h\"\n\
             int main(void) {\n    coil_runtime *rt = coil_runtime_new();\n\
                 Body b = {{1.5, 2.0}, 7, true, 0.5f, {1, 2, 3, 4}};\n    Body o = {{0, 0}, 0, true, 0, {0}};\n    step(&b, 0.5, &o);\n\
                 printf(\"%.1f %.1f %d %d %.1f %.0f%.0f%.0f%.0f\\n\", o.at.x, o.at.y, o.mass, o.alive, o.w, o.m[0], o.m[1], o.m[2], o.m[3]);\n\
                 printf(\"mass %lld\\n\", (long long)mass(&b));\n\
                 long long m = mass(NULL);\n    printf(\"null %lld %d\\n\", m, coil_last_error() != NULL);\n\
                 coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), "2.0 4.0 8 0 1.0 4321\nmass 7\nnull 0 1\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process may start several runtimes of the program: each has its own
    /// statics and handles, a freed one takes its objects with it, and a
    /// heap limit stops a call that outgrows it (docs/internals/embedding.md,
    /// phase 3).
    #[test]
    fn several_runtimes_keep_their_own_state() {
        on_each_runtime(several_runtimes_keep_their_own_state_on);
    }

    fn several_runtimes_keep_their_own_state_on(runtime: &[&str]) {
        let dir = temp_dir("embed_runtimes");
        let lib = dir.join("libgame.a");
        let src = "use io::sync::println;\nuse string::format;\nstatic let total: int = 0;\n\
                   class Tag {\n    pub name: string,\n}\n\
                   impl Tag {\n    fn drop() {\n        let _ = println(format(\"drop %s\", self.name));\n    }\n}\n\
                   extern fn add(int n) -> int {\n    total = total + n;\n    return total;\n}\n\
                   extern fn tag(string name) -> Tag {\n    return new Tag(name);\n}\n\
                   extern fn name(Tag t) -> string {\n    return t.name;\n}\n\
                   extern fn hog(int n) -> int {\n    let v = Vec::new();\n    let i = 0;\n    while i < n {\n\
                           v.push(format(\"item %i of many many many\", i));\n        i += 1;\n    }\n    return v.len();\n}\n";
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include \"game.h\"\n\
             int main(void) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 coil_runtime *a = coil_runtime_new();\n    coil_runtime *b = coil_runtime_new();\n\
                 coil_thread_attach(a);\n    add(5);\n    coil_handle ta = tag(\"a1\");\n\
                 coil_thread_attach(b);\n    long long tb = add(1);\n    printf(\"b %lld\\n\", tb);\n\
                 const char *other = name(ta);\n    printf(\"other %d %d\\n\", other == NULL, coil_last_error() != NULL);\n\
                 coil_handle tb1 = tag(\"b1\");\n    printf(\"%s\\n\", name(tb1));\n\
                 coil_thread_attach(a);\n    printf(\"a %lld %s\\n\", (long long)add(0), name(ta));\n\
                 coil_runtime_free(a);\n\
                 coil_thread_attach(b);\n    printf(\"b still %lld %s\\n\", (long long)add(0), name(tb1));\n\
                 coil_runtime_set_heap_limit(b, 1 << 20);\n\
                 long long h = hog(1000000);\n    printf(\"hog %lld %d\\n\", h, coil_runtime_panicked(b));\n\
                 coil_runtime_free(b);\n\
                 coil_runtime *c = coil_runtime_new();\n    printf(\"c %lld\\n\", (long long)add(2));\n    coil_runtime_free(c);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(
            c_stdout(&run),
            "b 1\nother 1 1\nb1\na 5 a1\ndrop a1\nb still 1 b1\nhog 0 1\ndrop b1\nc 2\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stderr).contains("heap limit exceeded"), "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host loads a `.ccoil` on the JIT, finds its `extern fn`s by name,
    /// and reloads a new build in place: the runtime keeps its address and
    /// the new program its own statics (docs/internals/embedding.md, phase 4).
    #[test]
    fn a_host_loads_and_reloads_a_ccoil() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_load");
        let v1 = "static let total: int = 0;\n\
                  extern fn add(int n) -> int {\n    total = total + n;\n    return total;\n}\n\
                  extern fn version() -> int {\n    return 1;\n}\n";
        let v2 = v1.replace("total + n;", "total + n * 10;").replace("return 1;", "return 2;");
        for (name, src) in [("v1", v1.to_string()), ("v2", v2)] {
            let entry = dir.join(format!("{name}.coil"));
            std::fs::write(&entry, src).unwrap();
            let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join(format!("{name}.ccoil"))).output().expect("spawn coil compile");
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include <stdint.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             int coil_runtime_reload(coil_runtime *rt, const char *path);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             const void *coil_export_lookup(const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             const char *coil_last_error(void);\n\
             typedef int64_t (*int_fn)(int64_t);\ntypedef int64_t (*void_fn)(void);\n\
             int main(int argc, char **argv) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 coil_runtime *rt = coil_runtime_load(argv[1]);\n    if (!rt) { printf(\"load: %s\\n\", coil_last_error()); return 1; }\n\
                 int_fn add = (int_fn)coil_runtime_lookup(rt, \"add\");\n    void_fn version = (void_fn)coil_export_lookup(\"version\");\n\
                 long long a = add(1);\n    long long b = add(2);\n    printf(\"v%lld %lld %lld\\n\", (long long)version(), a, b);\n\
                 printf(\"missing %d\\n\", coil_runtime_lookup(rt, \"nope\") == NULL);\n\
                 int bad = coil_runtime_reload(rt, \"nowhere.ccoil\");\n    printf(\"bad %d %d\\n\", bad, coil_last_error() != NULL);\n\
                 printf(\"still %lld\\n\", (long long)add(0));\n\
                 printf(\"reload %d\\n\", coil_runtime_reload(rt, argv[2]));\n\
                 add = (int_fn)coil_runtime_lookup(rt, \"add\");\n    version = (void_fn)coil_runtime_lookup(rt, \"version\");\n\
                 a = add(1);\n    printf(\"v%lld %lld\\n\", (long long)version(), a);\n\
                 coil_runtime *other = coil_runtime_load(argv[1]);\n\
                 printf(\"other %lld\\n\", (long long)((int_fn)coil_runtime_lookup(other, \"add\"))(5));\n\
                 coil_runtime_free(other);\n    coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("v1.ccoil")).arg(dir.join("v2.ccoil")).output().expect("run host");
        assert_eq!(
            c_stdout(&run),
            "v1 1 3\nmissing 1\nbad 0 1\nstill 3\nreload 1\nv2 10\nother 5\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two programs loaded side by side keep their runtimes apart: calls run
    /// on the runtime the thread is attached to, a handle is found in the
    /// one that made it and dies with it at a reload, and an error of either
    /// is the thread's last one. Then more reloads than leave a
    /// process thread-local keys, each with a thread of its own: what a
    /// program took goes when it does.
    #[test]
    fn loaded_programs_keep_apart_and_let_go() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_load_apart");
        let src = "use thread::{join, spawn};\n\nclass Cell {\n    pub at: int,\n}\n\nstatic let total: int = 0;\n\n\
                   fn work(int n) -> int {\n    return n * SCALE;\n}\n\n\
                   extern fn cell(int n) -> Cell {\n    return new Cell(n * SCALE);\n}\n\n\
                   extern fn value(Cell c) -> int {\n    return c.at;\n}\n\n\
                   extern fn add(int n) -> int {\n    total = total + (match spawn(work, n) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(v) => v,\n            Result::Err(_) => -1,\n        },\n        Result::Err(_) => -2,\n    });\n    return total;\n}\n\n\
                   extern fn fails(int n) -> int {\n    if n >= 0 {\n        panic \"it fails\";\n    }\n    return n;\n}\n";
        for (name, scale) in [("one", "1"), ("ten", "10")] {
            let entry = dir.join(format!("{name}.coil"));
            std::fs::write(&entry, src.replace("SCALE", scale)).unwrap();
            let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join(format!("{name}.ccoil"))).output().expect("spawn coil compile");
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        let plain = dir.join("plain.coil");
        std::fs::write(&plain, "fn main() {}\n").unwrap();
        assert!(Command::new(&bin).arg("compile").arg(&plain).arg("-o").arg(dir.join("plain.ccoil")).status().expect("spawn coil compile").success());
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include <stdint.h>\n#include <string.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             int coil_runtime_reload(coil_runtime *rt, const char *path);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_thread_attach(coil_runtime *rt);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             int coil_runtime_panicked(coil_runtime *rt);\n\
             int coil_handle_release(uint64_t h);\n\
             int coil_set_worker_threads(unsigned n);\n\
             const char *coil_last_error(void);\n\
             typedef int64_t (*int_fn)(int64_t);\ntypedef uint64_t (*cell_fn)(int64_t);\ntypedef int64_t (*read_fn)(uint64_t);\n\
             #define FN(rt, type, name) ((type)coil_runtime_lookup(rt, name))\n\
             static int maps(void) {\n    FILE *f = fopen(\"/proc/self/maps\", \"r\");\n    int n = 0, c;\n    if (!f) return 0;\n    while ((c = fgetc(f)) != EOF) n += c == '\\n';\n    fclose(f);\n    return n;\n}\n\
             int main(int argc, char **argv) {\n    (void)argc;\n    setvbuf(stdout, NULL, _IONBF, 0);\n    coil_set_worker_threads(2);\n\
                 int none = coil_runtime_load(argv[3]) == NULL;\n    printf(\"plain %d %d\\n\", none, strstr(coil_last_error(), \"no `extern fn`\") != NULL);\n\
                 coil_runtime *a = coil_runtime_load(argv[1]), *b = coil_runtime_load(argv[2]);\n    if (!a || !b) { printf(\"load: %s\\n\", coil_last_error()); return 1; }\n\
                 long long on_b = FN(b, int_fn, \"add\")(3);\n    uint64_t of_b = FN(b, cell_fn, \"cell\")(4);\n\
                 coil_thread_attach(a);\n    long long on_a = FN(a, int_fn, \"add\")(3);\n    uint64_t of_a = FN(a, cell_fn, \"cell\")(4);\n\
                 printf(\"add %lld %lld cells %lld\", on_a, on_b, (long long)FN(a, read_fn, \"value\")(of_a));\n\
                 coil_thread_attach(b);\n    printf(\" %lld\\n\", (long long)FN(b, read_fn, \"value\")(of_b));\n\
                 FN(b, int_fn, \"fails\")(1);\n    printf(\"panicked %d %d %s\\n\", coil_runtime_panicked(a), coil_runtime_panicked(b), coil_last_error());\n\
                 printf(\"release %d\", coil_handle_release(of_a));\n    printf(\" again %d\", coil_handle_release(of_a));\n\
                 printf(\" reload %d\", coil_runtime_reload(b, argv[1]));\n    printf(\" stale %d\\n\", coil_handle_release(of_b));\n\
                 printf(\"after %lld\\n\", (long long)FN(b, int_fn, \"add\")(3));\n\
                 int before = 0;\n\
                 for (int i = 0; i < 600; i++) {\n        if (i == 50) before = maps();\n\
                     if (!coil_runtime_reload(b, argv[1 + i % 2])) { printf(\"reload %d: %s\\n\", i, coil_last_error()); return 1; }\n\
                     if (FN(b, int_fn, \"add\")(1) != (i % 2 ? 10 : 1)) { printf(\"wrong sum at %d\\n\", i); return 1; }\n    }\n\
                 printf(\"grows %d\\n\", maps() - before > 100);\n\
                 coil_runtime_free(b);\n    coil_thread_attach(a);\n    printf(\"a still %lld\\n\", (long long)FN(a, int_fn, \"add\")(1));\n    coil_runtime_free(a);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let mut cmd = Command::new(&exe);
        cmd.arg(dir.join("one.ccoil")).arg(dir.join("ten.ccoil")).arg(dir.join("plain.ccoil"));
        let run = run_command_with_timeout(cmd, RUN_SECS);
        assert_eq!(
            c_stdout(&run),
            "plain 1 1\nadd 3 30 cells 4 40\npanicked 0 1 a Coil call panicked\nrelease 1 again 0 reload 1 stale 0\nafter 3\ngrows 0\na still 4\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A loaded program's DWARF goes to a debugger through the GDB JIT
    /// interface while its code lives: the host reads the list a debugger
    /// reads, which holds one object naming the program's source file and
    /// functions, the new build's after a reload, and none once the runtime
    /// is freed (docs/internals/embedding.md, phase 6). ELF platforms only.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[test]
    fn a_loaded_program_registers_its_debug_info() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_gdb_jit");
        let v1 = "fn twice_it(int x) -> int {\n    return x * 2;\n}\n\nextern fn add(int n) -> int {\n    let f = twice_it;\n    return f(n);\n}\n";
        for name in ["first", "second"] {
            let entry = dir.join(format!("{name}.coil"));
            std::fs::write(&entry, v1).unwrap();
            let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join(format!("{name}.ccoil"))).output().expect("spawn coil compile");
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            "#include <stdio.h>\n#include <stdint.h>\n#include <string.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             int coil_runtime_reload(coil_runtime *rt, const char *path);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             const char *coil_last_error(void);\n\
             struct entry { struct entry *next, *prev; const char *addr; uint64_t size; };\n\
             struct descriptor { uint32_t version, action; struct entry *relevant, *first; };\n\
             extern struct descriptor __jit_debug_descriptor;\n\
             static int has(const struct entry *e, const char *s) {\n    size_t n = strlen(s) + 1;\n\
                 for (uint64_t i = 0; i + n <= e->size; i++) if (memcmp(e->addr + i, s, n) == 0) return 1;\n    return 0;\n}\n\
             static void show(const char *when) {\n    int n = 0;\n    const struct entry *e = __jit_debug_descriptor.first;\n\
                 for (const struct entry *x = e; x; x = x->next) n++;\n\
                 printf(\"%s %d\", when, n);\n\
                 if (e) printf(\" elf %d first %d second %d twice_it %d add %d\", memcmp(e->addr, \"\\177ELF\", 4) == 0,\n\
                     has(e, \"first.coil\"), has(e, \"second.coil\"), has(e, \"twice_it\"), has(e, \"add\"));\n\
                 printf(\"\\n\");\n}\n\
             typedef int64_t (*int_fn)(int64_t);\n\
             int main(int argc, char **argv) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 coil_runtime *rt = coil_runtime_load(argv[1]);\n    if (!rt) { printf(\"load: %s\\n\", coil_last_error()); return 1; }\n\
                 show(\"loaded\");\n\
                 printf(\"add %lld\\n\", (long long)((int_fn)coil_runtime_lookup(rt, \"add\"))(21));\n\
                 printf(\"reload %d\\n\", coil_runtime_reload(rt, argv[2]));\n    show(\"reloaded\");\n\
                 coil_runtime_free(rt);\n    show(\"freed\");\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("first.ccoil")).arg(dir.join("second.ccoil")).output().expect("run host");
        assert_eq!(
            c_stdout(&run),
            "loaded 1 elf 1 first 1 second 0 twice_it 1 add 1\nadd 42\nreload 1\nreloaded 1 elf 1 first 0 second 1 twice_it 1 add 1\nfreed 0\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Compile a program whose `twice` spawns and joins a Coil thread, and
    /// run a C host that calls `setup` (the thread settings) before it loads
    /// it, then prints `twice()` and how often its thread starter ran.
    fn run_thread_host(name: &str, setup: &str) -> String {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir(name);
        let entry = dir.join("par.coil");
        std::fs::write(
            &entry,
            "use thread::{join, spawn};\n\nfn work() -> int {\n    return 21;\n}\n\n\
             extern fn twice() -> int {\n    let r = match spawn(work) {\n        Ok(t) => match join(t) {\n            Ok(v) => v * 2,\n            Err(_) => -1,\n        },\n        Err(_) => -2,\n    };\n    return r;\n}\n",
        )
        .unwrap();
        let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join("par.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(
            &c,
            format!(
                "#include <stdio.h>\n#include <stdint.h>\n#include <stdlib.h>\n\
                 #ifdef _WIN32\n#include <windows.h>\n#else\n#include <pthread.h>\n#endif\n\
                 typedef struct coil_runtime coil_runtime;\n\
                 coil_runtime *coil_runtime_load(const char *path);\n\
                 const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
                 void coil_runtime_free(coil_runtime *rt);\n\
                 int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);\n\
                 int coil_set_worker_threads(unsigned n);\n\
                 const char *coil_last_error(void);\n\
                 static long starts;\n\
                 typedef struct {{ void (*entry)(void *); void *arg; }} job;\n\
                 #ifdef _WIN32\n\
                 static DWORD WINAPI tramp(LPVOID p) {{ job j = *(job *)p; free(p); j.entry(j.arg); return 0; }}\n\
                 #else\n\
                 static void *tramp(void *p) {{ job j = *(job *)p; free(p); j.entry(j.arg); return NULL; }}\n\
                 #endif\n\
                 static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {{\n\
                     (void)name; (void)user;\n    job *j = malloc(sizeof *j);\n    if (!j) return 1;\n    j->entry = entry;\n    j->arg = arg;\n\
                 #ifdef _WIN32\n\
                     HANDLE h = CreateThread(NULL, stack, tramp, j, 0, NULL);\n    if (!h) {{ free(j); return 1; }}\n    CloseHandle(h);\n\
                 #else\n\
                     pthread_attr_t a;\n    pthread_attr_init(&a);\n    pthread_attr_setstacksize(&a, stack);\n    pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);\n\
                     pthread_t t;\n    int rc = pthread_create(&t, &a, tramp, j);\n    pthread_attr_destroy(&a);\n    if (rc) {{ free(j); return 1; }}\n\
                 #endif\n\
                     __atomic_fetch_add(&starts, 1, __ATOMIC_SEQ_CST);\n    return 0;\n}}\n\
                 typedef int64_t (*twice_fn)(void);\n\
                 int main(int argc, char **argv) {{\n    (void)argc;\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                     {setup}\n\
                     coil_runtime *rt = coil_runtime_load(argv[1]);\n    if (!rt) {{ printf(\"load: %s\\n\", coil_last_error()); return 1; }}\n\
                     int late = coil_set_worker_threads(3);\n    printf(\"late %d\\n\", late);\n\
                     twice_fn twice = (twice_fn)coil_runtime_lookup(rt, \"twice\");\n\
                     long r = (long)twice();\n    printf(\"twice %ld\\n\", r);\n\
                     coil_runtime_free(rt);\n\
                     printf(\"starts %d\\n\", __atomic_load_n(&starts, __ATOMIC_SEQ_CST) > 0);\n    return 0;\n}}\n"
            ),
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("par.ccoil")).output().expect("run host");
        let out = c_stdout(&run);
        assert!(run.status.success(), "stdout: {out}\nstderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    /// A host starts the runtime's worker threads with its own start function.
    #[test]
    fn a_host_starts_the_runtime_threads() {
        let out = run_thread_host(
            "embed_starter",
            "printf(\"starter %d\\n\", coil_set_thread_starter(start, NULL));\n    printf(\"again %d\\n\", coil_set_thread_starter(start, NULL));\n    printf(\"workers %d\\n\", coil_set_worker_threads(2));",
        );
        assert_eq!(out, "starter 1\nagain 0\nworkers 1\nlate 0\ntwice 42\nstarts 1\n");
    }

    /// With no worker threads, a spawned Coil thread runs when it is joined,
    /// on the host's thread: the runtime starts none.
    #[test]
    fn a_host_runs_without_worker_threads() {
        let out = run_thread_host(
            "embed_no_workers",
            "printf(\"starter %d\\n\", coil_set_thread_starter(start, NULL));\n    printf(\"workers %d\\n\", coil_set_worker_threads(0));",
        );
        assert_eq!(out, "starter 1\nworkers 1\nlate 0\ntwice 42\nstarts 0\n");
    }

    /// The spawn/join contract with no worker threads, for a JIT-loaded
    /// `.ccoil` and for an AOT library linked into the host: each queued
    /// job runs on the host's thread when something waits for it (a join,
    /// or a `recv` whose sender is queued), its value, panic and join
    /// errors come back as with a worker, and no thread is ever started.
    const NO_WORKER_CONTRACT: &str = "use thread::{channel, detach, join, recv, send, spawn, ThreadError};\n\n\
        fn seven() -> int {\n    return 7;\n}\n\n\
        fn double(int x) -> int {\n    return x * 2;\n}\n\n\
        fn boom() -> int {\n    panic \"zero boom\";\n}\n\n\
        fn spawn_and_join() -> int {\n    return match spawn(double, 21) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(v) => v,\n            Result::Err(_) => -2,\n        },\n        Result::Err(_) => -1,\n    };\n}\n\n\
        fn produce(Sender tx) -> int {\n    let _ = send(tx, 9);\n    return 0;\n}\n\n\
        extern fn value() -> int {\n    return match spawn(seven) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(v) => v,\n            Result::Err(_) => -2,\n        },\n        Result::Err(_) => -1,\n    };\n}\n\n\
        extern fn out_of_order() -> int {\n    let a = match spawn(double, 1) {\n        Result::Ok(t) => t,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let b = match spawn(double, 2) {\n        Result::Ok(t) => t,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let vb = match join(b) {\n        Result::Ok(v) => v,\n        Result::Err(_) => -2,\n    };\n\
            let va = match join(a) {\n        Result::Ok(v) => v,\n        Result::Err(_) => -2,\n    };\n    return vb * 10 + va;\n}\n\n\
        extern fn panicked() -> int {\n    return match spawn(boom) {\n        Result::Ok(t) => match join(t) {\n            Result::Err(ThreadError::Panicked(m)) => if m == \"zero boom\" { 1 } else { -3 },\n            Result::Err(_) => -2,\n            Result::Ok(_) => 0,\n        },\n        Result::Err(_) => -1,\n    };\n}\n\n\
        extern fn joined_twice() -> int {\n    let t = match spawn(seven) {\n        Result::Ok(t) => t,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let first = match join(t) {\n        Result::Ok(v) => v,\n        Result::Err(_) => -2,\n    };\n\
            let second = match join(t) {\n        Result::Err(ThreadError::JoinFailed) => 1,\n        default => 0,\n    };\n    return first * 10 + second;\n}\n\n\
        extern fn detached() -> int {\n    let t = match spawn(seven) {\n        Result::Ok(t) => t,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let _ = detach(t);\n    return match join(t) {\n        Result::Err(ThreadError::JoinFailed) => 1,\n        default => 0,\n    };\n}\n\n\
        extern fn nested() -> int {\n    return match spawn(spawn_and_join) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(v) => v,\n            Result::Err(_) => -2,\n        },\n        Result::Err(_) => -1,\n    };\n}\n\n\
        extern fn received() -> int {\n    let ends = match channel() {\n        Result::Ok(e) => e,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let t = match spawn(produce, ends[0]) {\n        Result::Ok(t) => t,\n        Result::Err(_) => {\n            return -1;\n        },\n    };\n\
            let v = match recv(ends[1]) {\n        Result::Ok(v) => v,\n        Result::Err(_) => -3,\n    };\n    let _ = join(t);\n    return v;\n}\n";

    const NO_WORKER_CALLS: [&str; 7] = ["value", "out_of_order", "panicked", "joined_twice", "detached", "nested", "received"];

    /// The C host for [`NO_WORKER_CONTRACT`]: no worker threads, a starter
    /// that counts, then each call's result. `loaded`: the program is a
    /// `.ccoil` it loads (argv[1]); else it is linked in.
    fn no_worker_host_c(loaded: bool) -> String {
        let decls: String = NO_WORKER_CALLS.iter().map(|f| format!("int64_t {f}(void);\n")).collect();
        let calls: String = NO_WORKER_CALLS
            .iter()
            .map(|f| {
                if loaded {
                    format!("    printf(\"{f} %lld\\n\", (long long)((int_fn)coil_runtime_lookup(rt, \"{f}\"))());\n")
                } else {
                    format!("    printf(\"{f} %lld\\n\", (long long){f}());\n")
                }
            })
            .collect();
        let open = if loaded { "coil_runtime_load(argv[1])" } else { "coil_runtime_new()" };
        format!(
            "#include <stdio.h>\n#include <stdint.h>\n#include <stddef.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             coil_runtime *coil_runtime_new(void);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);\n\
             int coil_set_worker_threads(unsigned n);\n\
             const char *coil_last_error(void);\n\
             typedef int64_t (*int_fn)(void);\n\
             {extern_decls}\
             static long starts;\n\
             static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {{\n\
                 (void)entry; (void)arg; (void)name; (void)stack; (void)user;\n    starts++;\n    return 1;\n}}\n\
             int main(int argc, char **argv) {{\n    (void)argc; (void)argv;\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 printf(\"starter %d workers %d\\n\", coil_set_thread_starter(start, NULL), coil_set_worker_threads(0));\n\
                 coil_runtime *rt = {open};\n    if (!rt) {{ printf(\"open: %s\\n\", coil_last_error()); return 1; }}\n\
             {calls}\
                 coil_runtime_free(rt);\n    printf(\"starts %ld\\n\", starts);\n    return 0;\n}}\n",
            extern_decls = if loaded { String::new() } else { decls },
        )
    }

    const NO_WORKER_EXPECTED: &str = "starter 1 workers 1\nvalue 7\nout_of_order 42\npanicked 1\njoined_twice 71\ndetached 1\nnested 42\nreceived 9\nstarts 0\n";

    /// The one-worker contract of `tests/thread_one_worker_cli.rs` in an
    /// AOT executable.
    #[test]
    fn an_aot_executable_keeps_the_spawn_join_contract_on_one_worker() {
        let dir = temp_dir("aot_thread_one_worker");
        let exe = dir.join("app");
        let o = package_to(&dir, &exe, include_str!("thread_one_worker.coil.in"), &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let mut cmd = Command::new(&exe);
        cmd.env("COIL_MAX_WORKER_THREADS", "1");
        let run = run_command_with_timeout(cmd, RUN_SECS);
        assert_eq!(
            c_stdout(&run),
            "value 7\nout_of_order 42\npanicked 1\njoined_twice 71\ndetached 1\nnested 42\nreceived 9\nmain_done 1\nlate\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A C host for the worker-count precedence: argv[2] is `-` or the
    /// count it passes to `coil_set_worker_threads` before the runtime
    /// starts; its starter runs every runtime thread and counts the reactor
    /// workers by name. `twice()` spawns and joins one thread, which starts
    /// the pool. `loaded`: argv[1] is the `.ccoil` it loads; else linked.
    fn worker_count_host_c(loaded: bool) -> String {
        let open = if loaded { "coil_runtime_load(argv[1])" } else { "coil_runtime_new()" };
        let twice = if loaded { "((twice_fn)coil_runtime_lookup(rt, \"twice\"))()" } else { "twice()" };
        format!(
            "#include <stdio.h>\n#include <stdint.h>\n#include <stdlib.h>\n#include <string.h>\n\
             #ifdef _WIN32\n#include <windows.h>\n#else\n#include <pthread.h>\n#endif\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             coil_runtime *coil_runtime_new(void);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);\n\
             int coil_set_worker_threads(unsigned n);\n\
             const char *coil_last_error(void);\n\
             typedef int64_t (*twice_fn)(void);\n\
             {decl}\
             static long workers;\n\
             typedef struct {{ void (*entry)(void *); void *arg; }} job;\n\
             #ifdef _WIN32\n\
             static DWORD WINAPI tramp(LPVOID p) {{ job j = *(job *)p; free(p); j.entry(j.arg); return 0; }}\n\
             #else\n\
             static void *tramp(void *p) {{ job j = *(job *)p; free(p); j.entry(j.arg); return NULL; }}\n\
             #endif\n\
             static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {{\n\
                 (void)user;\n    job *j = malloc(sizeof *j);\n    if (!j) return 1;\n    j->entry = entry;\n    j->arg = arg;\n\
                 if (strncmp(name, \"coil-reactor-\", 13) == 0 && strcmp(name, \"coil-reactor-spare\") != 0)\n\
                     __atomic_fetch_add(&workers, 1, __ATOMIC_SEQ_CST);\n\
             #ifdef _WIN32\n\
                 HANDLE h = CreateThread(NULL, stack, tramp, j, 0, NULL);\n    if (!h) {{ free(j); return 1; }}\n    CloseHandle(h);\n\
             #else\n\
                 pthread_attr_t a;\n    pthread_attr_init(&a);\n    pthread_attr_setstacksize(&a, stack);\n    pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);\n\
                 pthread_t t;\n    int rc = pthread_create(&t, &a, tramp, j);\n    pthread_attr_destroy(&a);\n    if (rc) {{ free(j); return 1; }}\n\
             #endif\n\
                 return 0;\n}}\n\
             int main(int argc, char **argv) {{\n    setvbuf(stdout, NULL, _IONBF, 0);\n    if (argc < 3) return 2;\n\
                 coil_set_thread_starter(start, NULL);\n\
                 if (strcmp(argv[2], \"-\") != 0) printf(\"set %d\\n\", coil_set_worker_threads((unsigned)atoi(argv[2])));\n\
                 coil_runtime *rt = {open};\n    if (!rt) {{ printf(\"open: %s\\n\", coil_last_error()); return 1; }}\n\
                 printf(\"late %d\\n\", coil_set_worker_threads(2));\n\
                 printf(\"twice %lld\\n\", (long long){twice});\n\
                 coil_runtime_free(rt);\n\
                 printf(\"workers %ld\\n\", __atomic_load_n(&workers, __ATOMIC_SEQ_CST));\n    return 0;\n}}\n",
            decl = if loaded { "" } else { "int64_t twice(void);\n" },
        )
    }

    const WORKER_COUNT_PROGRAM: &str = "use thread::{join, spawn};\n\nfn work() -> int {\n    return 21;\n}\n\n\
        extern fn twice() -> int {\n    return match spawn(work) {\n        Result::Ok(t) => match join(t) {\n            Result::Ok(v) => v * 2,\n            Result::Err(_) => -1,\n        },\n        Result::Err(_) => -2,\n    };\n}\n";

    /// Which worker count a process gets, in order: no threads on the
    /// target; the host's `coil_set_worker_threads` (0 = none, set before
    /// the first runtime, once); else `COIL_MAX_WORKER_THREADS` when it
    /// parses (clamped to 1..=512, so 0 is 1); else the machine's
    /// parallelism, at least 2. Each case is its own process: the count is
    /// fixed once a runtime reads it.
    fn check_worker_count_precedence(exe: &Path, arg: &Path) {
        let nproc = std::thread::available_parallelism().map_or(8, |n| n.get().max(2)).min(512);
        let cases: [(&str, Option<&str>, String); 7] = [
            ("-", None, format!("late 0\ntwice 42\nworkers {nproc}\n")),
            ("-", Some("3"), "late 0\ntwice 42\nworkers 3\n".into()),
            ("-", Some("0"), "late 0\ntwice 42\nworkers 1\n".into()),
            ("-", Some("lots"), format!("late 0\ntwice 42\nworkers {nproc}\n")),
            ("3", Some("5"), "set 1\nlate 0\ntwice 42\nworkers 3\n".into()),
            ("1", None, "set 1\nlate 0\ntwice 42\nworkers 1\n".into()),
            ("0", Some("5"), "set 1\nlate 0\ntwice 42\nworkers 0\n".into()),
        ];
        for (set, env, want) in cases {
            let mut cmd = Command::new(exe);
            cmd.arg(arg).arg(set);
            match env {
                Some(v) => cmd.env("COIL_MAX_WORKER_THREADS", v),
                None => cmd.env_remove("COIL_MAX_WORKER_THREADS"),
            };
            let run = run_command_with_timeout(cmd, RUN_SECS);
            assert_eq!(c_stdout(&run), want, "set {set}, env {env:?}; stderr: {}", String::from_utf8_lossy(&run.stderr));
        }
    }

    #[test]
    fn a_loaded_program_takes_the_worker_count_by_precedence() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_worker_count_loaded");
        let entry = dir.join("count.coil");
        std::fs::write(&entry, WORKER_COUNT_PROGRAM).unwrap();
        let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join("count.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, worker_count_host_c(true)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        check_worker_count_precedence(&exe, &dir.join("count.ccoil"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_program_takes_the_worker_count_by_precedence() {
        on_each_runtime(a_linked_program_takes_the_worker_count_by_precedence_on);
    }

    fn a_linked_program_takes_the_worker_count_by_precedence_on(runtime: &[&str]) {
        let dir = temp_dir("embed_worker_count_linked");
        let lib = dir.join("libcount.a");
        let o = package_to(&dir, &lib, WORKER_COUNT_PROGRAM, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, worker_count_host_c(false)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        check_worker_count_precedence(&exe, Path::new("-"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With no workers, a thread the program never joined runs when the
    /// host frees the runtime (the joins `main`'s end would do), on the
    /// host's thread, and nothing is started.
    const LEFT_THREAD_PROGRAM: &str = "use thread::spawn;\nuse io::{stdout, write};\nuse string::to_bytes;\n\n\
        fn say() -> int {\n    let _ = write(stdout(), to_bytes(\"left ran\\n\"));\n    return 0;\n}\n\n\
        extern fn leave() -> int {\n    return match spawn(say) {\n        Result::Ok(_) => 1,\n        Result::Err(_) => 0,\n    };\n}\n";

    fn left_thread_host_c(loaded: bool) -> String {
        let open = if loaded { "coil_runtime_load(argv[1])" } else { "coil_runtime_new()" };
        let leave = if loaded { "((int_fn)coil_runtime_lookup(rt, \"leave\"))()" } else { "leave()" };
        format!(
            "#include <stdio.h>\n#include <stdint.h>\n#include <stddef.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             coil_runtime *coil_runtime_new(void);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);\n\
             int coil_set_worker_threads(unsigned n);\n\
             const char *coil_last_error(void);\n\
             typedef int64_t (*int_fn)(void);\n{decl}\
             static long starts;\n\
             static int start(void (*e)(void *), void *a, const char *n, size_t s, void *u) {{\n    (void)e; (void)a; (void)n; (void)s; (void)u;\n    starts++;\n    return 1;\n}}\n\
             int main(int argc, char **argv) {{\n    (void)argc; (void)argv;\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 coil_set_thread_starter(start, NULL);\n    coil_set_worker_threads(0);\n\
                 coil_runtime *rt = {open};\n    if (!rt) {{ printf(\"open: %s\\n\", coil_last_error()); return 1; }}\n\
                 printf(\"leave %lld\\n\", (long long){leave});\n\
                 printf(\"freeing\\n\");\n    coil_runtime_free(rt);\n\
                 printf(\"starts %ld\\n\", starts);\n    return 0;\n}}\n",
            decl = if loaded { "" } else { "int64_t leave(void);\n" },
        )
    }

    const LEFT_THREAD_EXPECTED: &str = "leave 1\nfreeing\nleft ran\nstarts 0\n";

    #[test]
    fn a_loaded_program_runs_its_left_threads_at_free_without_workers() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_left_thread_loaded");
        let entry = dir.join("left.coil");
        std::fs::write(&entry, LEFT_THREAD_PROGRAM).unwrap();
        let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join("left.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, left_thread_host_c(true)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("left.ccoil")).output().expect("run host");
        assert_eq!(c_stdout(&run), LEFT_THREAD_EXPECTED, "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_program_runs_its_left_threads_at_free_without_workers() {
        on_each_runtime(a_linked_program_runs_its_left_threads_at_free_without_workers_on);
    }

    fn a_linked_program_runs_its_left_threads_at_free_without_workers_on(runtime: &[&str]) {
        let dir = temp_dir("embed_left_thread_linked");
        let lib = dir.join("libleft.a");
        let o = package_to(&dir, &lib, LEFT_THREAD_PROGRAM, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, left_thread_host_c(false)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), LEFT_THREAD_EXPECTED, "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_loaded_program_keeps_the_spawn_join_contract_without_workers() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_no_worker_contract_loaded");
        let entry = dir.join("contract.coil");
        std::fs::write(&entry, NO_WORKER_CONTRACT).unwrap();
        let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join("contract.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, no_worker_host_c(true)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("contract.ccoil")).output().expect("run host");
        assert_eq!(c_stdout(&run), NO_WORKER_EXPECTED, "stderr: {}", String::from_utf8_lossy(&run.stderr));
        assert!(String::from_utf8_lossy(&run.stderr).contains("zero boom"), "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_program_keeps_the_spawn_join_contract_without_workers() {
        on_each_runtime(a_linked_program_keeps_the_spawn_join_contract_without_workers_on);
    }

    fn a_linked_program_keeps_the_spawn_join_contract_without_workers_on(runtime: &[&str]) {
        let dir = temp_dir("embed_no_worker_contract_linked");
        let lib = dir.join("libcontract.a");
        let o = package_to(&dir, &lib, NO_WORKER_CONTRACT, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, no_worker_host_c(false)).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), NO_WORKER_EXPECTED, "stderr: {}", String::from_utf8_lossy(&run.stderr));
        assert!(String::from_utf8_lossy(&run.stderr).contains("zero boom"), "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    const SIGNAL_EXPECTED: &str = "forward 1\nforward kill 0\nusr1 0\nusr2 3\nstatus -1\ndefer\nreturned 0\nstatus 7\nhost saw 1 delivered 1\n";

    #[cfg(unix)]
    const SIGNAL_PROGRAM: &str = "use signal::{Signal, Action, SignalError};\nuse io::sync::println;\nuse clock::sleep_ms;\n\n\
             fn code(Result<signal::Handler, SignalError> r) -> int {\n    return match r {\n        Result::Ok(_) => 0,\n        Result::Err(SignalError::InUse) => 3,\n        Result::Err(_) => 1,\n    };\n}\n\n\
             extern fn arm_usr1() -> int {\n    return code(signal::on(Signal::User1, fn (Signal s) => Action::Exit(7)));\n}\n\n\
             extern fn arm_usr2() -> int {\n    return code(signal::on(Signal::User2, fn (Signal s) => Action::Exit(9)));\n}\n\n\
             extern fn wait_stop() -> int {\n    defer {\n        let _ = println(\"defer\");\n    }\n    sleep_ms(30000);\n    return 1;\n}\n";

    #[cfg(unix)]
    const SIGNAL_HOST_C: &str = "#include <stdio.h>\n#include <stdint.h>\n#include <signal.h>\n#include <unistd.h>\n#include <pthread.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             const char *coil_last_error(void);\n\
             int coil_signal_forward(int sig);\n\
             int coil_signal_deliver(int sig);\n\
             int coil_signal_stop_status(void);\n\
             static volatile sig_atomic_t seen, delivered;\n\
             static void on_usr(int sig) { seen++; if (coil_signal_deliver(sig)) delivered++; }\n\
             static void *poke(void *p) { (void)p; usleep(300000); kill(getpid(), SIGUSR1); return NULL; }\n\
             typedef int64_t (*fn0)(void);\n\
             int main(int argc, char **argv) {\n    (void)argc;\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 struct sigaction sa = {0};\n    sa.sa_handler = on_usr;\n    sigemptyset(&sa.sa_mask);\n\
                 sigaction(SIGUSR1, &sa, NULL);\n    sigaction(SIGUSR2, &sa, NULL);\n\
                 printf(\"forward %d\\n\", coil_signal_forward(SIGUSR1));\n\
                 printf(\"forward kill %d\\n\", coil_signal_forward(SIGKILL));\n\
                 coil_runtime *rt = coil_runtime_load(argv[1]);\n    if (!rt) { printf(\"load: %s\\n\", coil_last_error()); return 1; }\n\
                 printf(\"usr1 %ld\\n\", (long)((fn0)coil_runtime_lookup(rt, \"arm_usr1\"))());\n\
                 printf(\"usr2 %ld\\n\", (long)((fn0)coil_runtime_lookup(rt, \"arm_usr2\"))());\n\
                 printf(\"status %d\\n\", coil_signal_stop_status());\n\
                 pthread_t t;\n    pthread_create(&t, NULL, poke, NULL);\n\
                 long r = (long)((fn0)coil_runtime_lookup(rt, \"wait_stop\"))();\n    pthread_join(t, NULL);\n\
                 printf(\"returned %ld\\n\", r);\n\
                 printf(\"status %d\\n\", coil_signal_stop_status());\n\
                 printf(\"host saw %d delivered %d\\n\", (int)seen, (int)delivered);\n    return 0;\n}\n";

    /// A host that owns `SIGUSR1` forwards it to Coil: the program's handler
    /// stops the running call with its defer run, the host's own handler
    /// stays, and the process goes on, reading the status the handler asked
    /// for. Without the forward, a signal the host owns is `InUse`.
    #[cfg(unix)]
    #[test]
    fn a_host_forwards_its_signals_to_coil_handlers() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_signals");
        let entry = dir.join("sig.coil");
        std::fs::write(&entry, SIGNAL_PROGRAM).unwrap();
        let mut compile = Command::new(&bin);
        compile.arg("compile");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            compile.arg("--root").arg(root);
        }
        let o = compile.arg(&entry).arg("-o").arg(dir.join("sig.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, SIGNAL_HOST_C).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let started = std::time::Instant::now();
        let run = Command::new(&exe).arg(dir.join("sig.ccoil")).output().expect("run host");
        let out = c_stdout(&run);
        assert!(run.status.success(), "stdout: {out}\nstderr: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(
            out,
            SIGNAL_EXPECTED,
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "the stop did not wake the sleep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_host_forwards_its_signals_to_a_linked_program() {
        on_each_runtime(a_host_forwards_its_signals_to_a_linked_program_on);
    }

    #[cfg(unix)]
    fn a_host_forwards_its_signals_to_a_linked_program_on(runtime: &[&str]) {
        let dir = temp_dir("embed_signals_linked");
        let lib = dir.join("libsig.a");
        let o = package_to(&dir, &lib, SIGNAL_PROGRAM, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, linked_host(SIGNAL_HOST_C)).unwrap();
        let exe = dir.join("host");
        link(&[&c, &lib], &exe);
        // Less than the call's own sleep: the stop has to wake it.
        let run = run_with_timeout(&exe, 20);
        assert_eq!(c_stdout(&run), SIGNAL_EXPECTED, "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_byte_allocator_handles_growth_and_failed_resize() {
        on_each_runtime(host_byte_allocator_handles_growth_and_failed_resize_on);
    }

    fn host_byte_allocator_handles_growth_and_failed_resize_on(runtime: &[&str]) {
        let dir = temp_dir("embed_buffers");
        let lib = dir.join("libgame.a");
        let src = r#"use mem::host::{alloc, resize, free};
use mem::raw::{store64, load64};
use string::{from_bytes, to_bytes};

#[no_alloc]
fn probe() -> int {
    let p = alloc(16);
    if p == 0 {
        return -1;
    }
    store64(p, 42);
    if resize(p, 16, 12345) != 0 {
        return -2;
    }
    let q = resize(p, 16, 32);
    if q == 0 {
        free(p, 16);
        return -3;
    }
    let answer = load64(q);
    free(q, 32);
    return answer;
}

extern fn check_host() -> int {
    return probe();
}

extern fn roundtrip(int n) -> int {
    let bytes: Vec<byte> = [];
    for i in 0..n {
        bytes.push(65 as byte);
    }
    let text = match from_bytes(bytes) {
        Result::Ok(s) => s,
        Result::Err(_) => "invalid",
    };
    bytes[0] = 66 as byte;
    let copy = to_bytes(text);
    return (bytes[0] as int) + (copy[0] as int) + copy.len();
}

extern fn grow(int n) -> int {
    let xs: Vec<int> = Vec::new();
    let i = 0;
    while i < n {
        xs.push(i);
        i += 1;
    }
    return xs[n - 1];
}
"#;
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib", "--allow-memory"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let host = dir.join("host.c");
        std::fs::write(&host, r#"#include <stdlib.h>
#include <stdio.h>
#include "game.h"
static int state, allocations, resizes, frees;
// An owned 137-byte decode and its exact-size byte copy, plus the owner word.
static int exact_allocs, exact_frees;
static void *take(size_t n, void *u) {
    if (u != &state) abort();
    if (n == 137 + 8) exact_allocs++;
    allocations++;
    return malloc(n);
}
static void *change(void *p, size_t old, size_t n, void *u) {
    if (u != &state || old == 0) abort();
    if (n == 12345) return NULL;
    resizes++;
    return realloc(p, n);
}
static void give(void *p, size_t n, void *u) {
    if (u != &state || n == 0) abort();
    if (n == 137 + 8) exact_frees++;
    frees++;
    free(p);
}
int main(void) {
    if (coil_set_buffer_allocator(take, NULL, give, &state)) return 1;
    if (!coil_set_buffer_allocator(take, change, give, &state)) return 2;
    coil_runtime *rt = coil_runtime_new();
    if (!rt || check_host() != 42) return 3;
    if (coil_set_buffer_allocator(take, change, give, &state)) return 4;
    int a = allocations, r = resizes, f = frees;
    if (grow(10000) != 9999) return 5;
    if (roundtrip(137) != 66 + 65 + 137) return 6;
    coil_runtime_free(rt);
    if (exact_allocs < 2 || exact_frees != exact_allocs) return 7;
    printf("%d %d %d\n", allocations > a, resizes > r, frees > f);
    return 0;
}
"#).unwrap();
        let exe = dir.join("host");
        link(&[&host, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert!(run.status.success(), "{run:?}");
        assert_eq!(c_stdout(&run), "1 1 1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const RING_PROGRAM: &str = "class Node {\n    pub next: Option<Node>,\n}\n\
             extern fn ring() -> Node {\n    let a = new Node(None);\n    let b = new Node(Some(a));\n    a.next = Some(b);\n    return a;\n}\n";

    const RING_HOST_C: &str = "#include <stdio.h>\n#include <stdint.h>\n#include <stdlib.h>\n\
             typedef struct coil_runtime coil_runtime;\n\
             typedef struct coil_stats { uint64_t heap_bytes, heap_limit, live_objects, collections, handles; } coil_stats;\n\
             coil_runtime *coil_runtime_load(const char *path);\n\
             const void *coil_runtime_lookup(coil_runtime *rt, const char *name);\n\
             void coil_runtime_free(coil_runtime *rt);\n\
             void coil_runtime_stats(const coil_runtime *rt, coil_stats *out);\n\
             int coil_runtime_collect(coil_runtime *rt);\n\
             void coil_runtime_set_auto_collect(coil_runtime *rt, int on);\n\
             void coil_runtime_set_heap_limit(coil_runtime *rt, uint64_t bytes);\n\
             int coil_handle_release(uint64_t h);\n\
             int coil_set_chunk_allocator(void *(*map)(size_t, void *), void (*unmap)(void *, size_t, void *), void *user);\n\
             const char *coil_last_error(void);\n\
             static long maps;\nstatic void *orig[4096], *aligned[4096];\n\
             static void *my_map(size_t len, void *user) {\n    (void)user;\n    if (maps == 4096) return NULL;\n    void *p = calloc(1, len + 4096);\n    if (!p) return NULL;\n    void *a = (void *)(((uintptr_t)p + 4095) & ~(uintptr_t)4095);\n    orig[maps] = p;\n    aligned[maps++] = a;\n    return a;\n}\n\
             static void my_unmap(void *p, size_t len, void *user) {\n    (void)len;\n    (void)user;\n    for (long i = 0; i < maps; i++) if (aligned[i] == p) { free(orig[i]); aligned[i] = NULL; }\n}\n\
             typedef uint64_t (*ring_fn)(void);\n\
             int main(int argc, char **argv) {\n    setvbuf(stdout, NULL, _IONBF, 0);\n\
                 printf(\"alloc %d\\n\", coil_set_chunk_allocator(my_map, my_unmap, NULL));\n\
                 coil_runtime *rt = coil_runtime_load(argv[1]);\n    if (!rt) { printf(\"load: %s\\n\", coil_last_error()); return 1; }\n\
                 int late = coil_set_chunk_allocator(my_map, my_unmap, NULL);\n    printf(\"late %d\\n\", late);\n\
                 coil_runtime_set_auto_collect(rt, 0);\n    coil_runtime_set_heap_limit(rt, 1 << 30);\n\
                 ring_fn ring = (ring_fn)coil_runtime_lookup(rt, \"ring\");\n\
                 coil_stats a, b, c;\n    coil_runtime_stats(rt, &a);\n\
                 static uint64_t hs[1000];\n    for (int i = 0; i < 1000; i++) hs[i] = ring();\n\
                 coil_runtime_stats(rt, &b);\n\
                 printf(\"held %d %d %d limit %d auto %d\\n\", b.live_objects >= a.live_objects + 2000, (int)b.handles, b.heap_bytes > a.heap_bytes, b.heap_limit == (1 << 30), b.collections == a.collections);\n\
                 for (int i = 0; i < 1000; i++) coil_handle_release(hs[i]);\n\
                 printf(\"collect %d\\n\", coil_runtime_collect(rt));\n\
                 coil_runtime_stats(rt, &c);\n\
                 printf(\"after %d %d ran %d maps %d\\n\", c.live_objects < b.live_objects, (int)c.handles, c.collections > b.collections, maps > 0);\n\
                 coil_runtime_free(rt);\n    return 0;\n}\n";

    /// A host maps the heap's chunks with its own allocator, reads a
    /// runtime's numbers, and runs the cycle collector itself between frames
    /// (docs/internals/embedding.md, phase 5).
    #[test]
    fn a_host_allocates_heap_chunks_reads_stats_and_collects() {
        let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
        let load = build_matching_coil_load(Path::new(&bin));
        let dir = temp_dir("embed_stats");
        let entry = dir.join("ring.coil");
        std::fs::write(&entry, RING_PROGRAM).unwrap();
        let o = Command::new(&bin).arg("compile").arg(&entry).arg("-o").arg(dir.join("ring.ccoil")).output().expect("spawn coil compile");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, RING_HOST_C).unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &load], &exe);
        let run = Command::new(&exe).arg(dir.join("ring.ccoil")).output().expect("run host");
        assert_eq!(
            c_stdout(&run),
            "alloc 1\nlate 0\nheld 1 1000 1 limit 1 auto 1\ncollect 1\nafter 1 0 ran 1 maps 1\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_reads_the_stats_of_a_linked_program_and_collects() {
        on_each_runtime(a_host_reads_the_stats_of_a_linked_program_and_collects_on);
    }

    fn a_host_reads_the_stats_of_a_linked_program_and_collects_on(runtime: &[&str]) {
        let dir = temp_dir("embed_stats_linked");
        let lib = dir.join("libring.a");
        let o = package_to(&dir, &lib, RING_PROGRAM, &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let c = dir.join("host.c");
        std::fs::write(&c, linked_host(RING_HOST_C)).unwrap();
        let exe = dir.join("host");
        link(&[&c, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(
            c_stdout(&run),
            "alloc 1\nlate 0\nheld 1 1000 1 limit 1 auto 1\ncollect 1\nafter 1 0 ran 1 maps 1\n",
            "stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The host's chunks lie anywhere: a heap of many of them, which tasks
    /// on other threads fill too, reads back whole and is collected, twice
    /// over, and a runtime that ends gives chunks back.
    #[test]
    fn a_heap_of_host_chunks_grows_is_collected_and_given_back() {
        on_each_runtime(a_heap_of_host_chunks_grows_is_collected_and_given_back_on);
    }

    fn a_heap_of_host_chunks_grows_is_collected_and_given_back_on(runtime: &[&str]) {
        let dir = temp_dir("embed_chunks");
        let lib = dir.join("libheap.a");
        let src = r#"use mem::os::{map, protect, release, unmap};
use mem::raw::{load64, store64};
use string::format;
use task::{scope, Scope};

class Node {
    pub name: string,
    pub next: Option<Node>,
}

fn sum(int from, int n) -> int {
    let all: Vec<Node> = Vec::new();
    let i = 0;
    while i < n {
        all.push(new Node(format("node number %i", from + i), None));
        i += 1;
    }
    let total = 0;
    for node in all {
        total += node.name.len();
    }
    return total;
}

extern fn fill(int n) -> int {
    return scope(fn (Scope s) use (n) {
        let a = s.spawn(fn () use (n) => sum(1000000, n));
        let b = s.spawn(fn () use (n) => sum(2000000, n));
        return sum(3000000, n) + a.join().unwrap_or(0) + b.join().unwrap_or(0);
    }).unwrap_or(0);
}

extern fn rings(int n) -> int {
    let i = 0;
    while i < n {
        let a = new Node(format("ring %i", i), None);
        let b = new Node("other", Some(a));
        a.next = Some(b);
        i += 1;
    }
    return i;
}

// The host maps these too: they read as zeros, and it has no way to
// protect them.
extern fn pages() -> int {
    let at = map(65536);
    let zero = load64(at + 65528);
    store64(at + 65528, 7);
    release(at, 65536);
    zero += load64(at + 65528);
    if protect(at, 4096, 0) {
        zero += 1;
    }
    unmap(at, 65536);
    return zero;
}
"#;
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib", "--allow-memory"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let host = dir.join("host.c");
        std::fs::write(&host, r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "heap.h"
static int user, taken, given;
static size_t held;
// Each mapping goes to another place, with a gap after the one before.
static void *map(size_t n, void *u) {
    if (u != &user) abort();
    char *all = malloc(2 * n + 8192 + 4096 * (size_t)(taken % 13));
    char *at = (char *)(((size_t)all + 8191 + 4096 * (size_t)(taken % 13)) / 4096 * 4096);
    memset(at, 0, n);
    ((void **)at)[-1] = all;
    __atomic_add_fetch(&taken, 1, __ATOMIC_SEQ_CST);
    __atomic_add_fetch(&held, n, __ATOMIC_SEQ_CST);
    return at;
}
static void unmap(void *at, size_t n, void *u) {
    if (u != &user) abort();
    __atomic_add_fetch(&given, 1, __ATOMIC_SEQ_CST);
    __atomic_sub_fetch(&held, n, __ATOMIC_SEQ_CST);
    free(((void **)at)[-1]);
}
int main(void) {
    if (!coil_set_chunk_allocator(map, unmap, &user)) return 2;
    if (coil_set_chunk_allocator(map, unmap, &user)) return 3;
    for (int round = 0; round < 2; round++) {
        coil_runtime *rt = coil_runtime_new();
        if (!rt) return 4;
        printf("%lld %lld", (long long)fill(40000), (long long)rings(20000));
        int had = taken, gave = given;
        if (pages() != 0 || taken != had + 1 || given != gave + 1) return 5;
        coil_stats before, after;
        coil_runtime_stats(rt, &before);
        coil_runtime_collect(rt);
        coil_runtime_stats(rt, &after);
        printf(" %d", after.live_objects < 1000 && after.live_objects <= before.live_objects);
        coil_runtime_free(rt);
    }
    fprintf(stderr, "%d of %d given back, %zu bytes held\n", given, taken, held);
    printf(" %d %d\n", taken > 2, given > 2);
    return 0;
}
"#).unwrap();
        let exe = dir.join("host");
        link(&[&host, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert!(run.status.success(), "{run:?}");
        assert_eq!(c_stdout(&run), "2280000 20000 12280000 20000 1 1 1\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        // The Rust runtime keeps some for the next one.
        let err = String::from_utf8_lossy(&run.stderr);
        assert!(runtime.contains(&"rust") || err.contains(" 0 bytes held"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Host code that Coil calls may call an `extern fn` back: it runs on
    /// the call Coil is in, as a C callback does.
    #[test]
    fn host_code_coil_calls_may_call_an_extern_fn() {
        on_each_runtime(host_code_coil_calls_may_call_an_extern_fn_on);
    }

    fn host_code_coil_calls_may_call_an_extern_fn_on(runtime: &[&str]) {
        let dir = temp_dir("embed_reenter");
        let c = dir.join("engine.c");
        std::fs::write(&c, "long long twice(long long x);\nlong long engine_step(long long x) { return twice(x) + 1; }\n").unwrap();
        let c_obj = dir.join("engine.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&c_obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let engine = dir.join("libengine.a");
        let ar = Command::new("ar").arg("rs").arg(&engine).arg(&c_obj).output().expect("spawn ar");
        assert!(ar.status.success(), "{}", String::from_utf8_lossy(&ar.stderr));
        let src = "extern \"engine\" {\n    fn engine_step(int x) -> int;\n}\n\
                   extern fn twice(int x) -> int {\n    return x * 2;\n}\n\
                   extern fn run(int x) -> int {\n    return engine_step(x) * 10;\n}\n";
        let lib = dir.join("libgame.a");
        let flag = format!("engine={}", engine.display());
        let o = package_to(&dir, &lib, src, &[&["--emit", "lib", "--link-static", &flag, "--allow-dload", "engine", "--dload-trusted", "engine"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let host = dir.join("host.c");
        std::fs::write(
            &host,
            "#include <stdio.h>\n#include \"game.h\"\n\
             int main(void) {\n    coil_runtime *rt = coil_runtime_new();\n    printf(\"%lld\\n\", (long long)run(4));\n    coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&host).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib, &engine], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), "90\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `extern fn` on a thread with no runtime attached does nothing and
    /// says why, instead of ending the process.
    #[test]
    fn an_extern_fn_with_no_runtime_returns_zero() {
        on_each_runtime(an_extern_fn_with_no_runtime_returns_zero_on);
    }

    fn an_extern_fn_with_no_runtime_returns_zero_on(runtime: &[&str]) {
        let dir = temp_dir("embed_detached");
        let lib = dir.join("libgame.a");
        let o = package_to(&dir, &lib, "extern fn one() -> int {\n    return 1;\n}\n", &[&["--emit", "lib"], runtime].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let host = dir.join("host.c");
        std::fs::write(
            &host,
            "#include <stdio.h>\n#include \"game.h\"\n\
             int main(void) {\n    coil_runtime *rt = coil_runtime_new();\n    printf(\"%lld \", (long long)one());\n\
                 coil_thread_detach();\n    long long d = one();\n    printf(\"%lld %d \", d, coil_last_error() != NULL);\n\
                 coil_thread_attach(rt);\n    printf(\"%lld\\n\", (long long)one());\n    coil_runtime_free(rt);\n    return 0;\n}\n",
        )
        .unwrap();
        let obj = dir.join("host.o");
        let cc = Command::new("cc").arg("-c").arg(&host).arg("-I").arg(&dir).arg("-o").arg(&obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let exe = dir.join("host");
        link(&[&obj, &lib], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(c_stdout(&run), "1 0 1 1\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reason to link an object yourself: code of your own beside it.
    #[test]
    fn an_object_links_with_c_code_it_declares() {
        let dir = temp_dir("emit_obj_c");
        let c = dir.join("sum.c");
        std::fs::write(&c, "long sum_add(long a, long b) { return a + b; }\n").unwrap();
        let c_obj = dir.join("sum.o");
        let cc = Command::new("cc").arg("-c").arg(&c).arg("-o").arg(&c_obj).output().expect("spawn cc");
        assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
        let lib = dir.join("libsum.a");
        let ar = Command::new("ar").arg("rs").arg(&lib).arg(&c_obj).output().expect("spawn ar");
        assert!(ar.status.success(), "{}", String::from_utf8_lossy(&ar.stderr));
        let src = "use io::sync::println;\nuse string::format;\nextern \"sum\" {\n    fn sum_add(int a, int b) -> int;\n}\nfn main() { let _ = println(format(\"%i\", sum_add(40, 2))); }\n";
        let obj = dir.join("app.o");
        let flag = format!("sum={}", lib.display());
        let o = package_to(&dir, &obj, src, &["--emit", "obj", "--link-static", &flag, "--allow-dload", "sum", "--dload-trusted", "sum"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let bin = std::env::var("CARGO_BIN_EXE_coil").unwrap();
        let rt = build_matching_coil_rt(Path::new(&bin));
        let exe = dir.join("app");
        link(&[&obj, &lib, &rt], &exe);
        let run = run_with_timeout(&exe, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n", "{}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tool outside the program finds the lock inside the image.
    /// An AOT executable loads a shared library at run time: found beside it
    /// from any directory, called, and listed by `natives dump`.
    #[test]
    fn an_aot_executable_loads_a_shared_library() {
        let dir = temp_dir("aot_natives");
        let c = dir.join("sum.c");
        // `long long`: `long` is 32 bits on Windows, and `int` is 64 here.
        std::fs::write(&c, "long long sum_add(long long a, long long b) { return a + b; }\n").unwrap();
        build_shared_library(&c, &dir, "sum");
        let src = "use io::sync::println;\nuse string::format;\nextern \"sum\" {\n    fn sum_add(int a, int b) -> int;\n}\nfn main() { let _ = println(format(\"%i\", sum_add(5000000000, 2))); }\n";
        let exe = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
        let row = format!("name=sum,version=1.0.0,path={}", dir.display());
        let o = package_to(&dir, &exe, src, &["--strip-symbols", "all", "--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-native", &row]);
        assert_linked_native_code(&o);
        let mut run = Command::new(&exe);
        run.current_dir(std::env::temp_dir());
        let run = run_command_with_timeout(run, RUN_SECS);
        assert_eq!(String::from_utf8_lossy(&run.stdout), "5000000002\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(run.status.code(), Some(0));
        let bin = std::env::var("CARGO_BIN_EXE_coil").unwrap();
        let dump = Command::new(&bin).arg("natives").arg("dump").arg(&exe).output().expect("natives dump");
        assert!(dump.status.success(), "{}", String::from_utf8_lossy(&dump.stderr));
        assert!(String::from_utf8_lossy(&dump.stdout).contains("\"stem\": \"sum\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An AOT executable links an `extern` block's shared library by name:
    /// the loader finds it in the executable's `lib/` (on Windows beside
    /// it), a rebuilt copy is trusted at start, a missing one stops the
    /// start, and a library that does not match its pin fails the package.
    #[test]
    fn an_aot_executable_links_its_shared_libraries_by_name() {
        let dir = temp_dir("aot_shared_link");
        let lib_dir = dir.join("deps");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let c = dir.join("sum.c");
        std::fs::write(&c, "long long sum_add(long long a, long long b) { return a + b; }\n").unwrap();
        build_shared_library(&c, &lib_dir, "sum");
        let src = "use io::sync::println;\nuse string::format;\nextern \"sum\" {\n    fn sum_add(int a, int b) -> int;\n}\nfn main() { let _ = println(format(\"%i\", sum_add(40, 2))); }\n";
        let exe = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
        let row = format!("name=sum,version=1.0.0,path={}", lib_dir.display());
        let zeros = format!("sum={}", "0".repeat(64));
        let o = package_to(&dir, &exe, src, &["--allow-dload", "sum", "--dload-pin", &zeros, "--ffi-native", &row]);
        assert!(!o.status.success());
        assert!(String::from_utf8_lossy(&o.stderr).contains("is pinned to"), "{}", String::from_utf8_lossy(&o.stderr));
        let o = package_to(&dir, &exe, src, &["--allow-dload", "sum", "--dload-trusted", "sum", "--ffi-native", &row]);
        assert_linked_native_code(&o);
        let lib = machine::platform_shared_lib_filename("sum");
        let run_app = || {
            let mut run = Command::new(&exe);
            run.current_dir(std::env::temp_dir());
            run_command_with_timeout(run, RUN_SECS)
        };
        // The library is not beside it, in its `lib/` or on the system path.
        // The loader says so on macOS too when the library names itself by
        // the path it was built at, which is still there.
        let run = run_app();
        assert_ne!(run.status.code(), Some(0));
        assert!(run.stdout.is_empty());
        let beside = if cfg!(windows) { dir.clone() } else { dir.join("lib") };
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::copy(lib_dir.join(&lib), beside.join(&lib)).unwrap();
        let run = run_app();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        // Another build of the library: the loader binds it by name, with no
        // hash check at start.
        std::fs::write(&c, "long long sum_add(long long a, long long b) { return a + b + 1; }\n").unwrap();
        std::fs::remove_file(beside.join(&lib)).unwrap();
        build_shared_library(&c, &beside, "sum");
        let run = run_app();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "43\n", "stderr: {}", String::from_utf8_lossy(&run.stderr));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emit_refuses_what_it_cannot_do() {
        let dir = temp_dir("emit_refuses");
        let obj = dir.join("app.o");
        // A function the runtime calls on this host.
        let taken = if cfg!(windows) { "WriteFile" } else { "read" };
        let named = package_to(&dir, &obj, &format!("extern fn {taken}(int a) -> int {{\n    return a;\n}}\n"), &["--emit", "obj"]);
        let said = String::from_utf8_lossy(&named.stderr);
        assert!(!named.status.success() && said.contains(&format!("`extern fn {taken}` has the name of a C function")), "{said}");
        for (args, says) in [
            (&["--emit", "obj", "--no-aot"][..], "--emit` needs native code"),
            (&["--emit", "lib", "--link-arg", "-lm"][..], "--link-arg"),
        ] {
            let o = package_to(&dir, &obj, HELLO, args);
            let said = String::from_utf8_lossy(&o.stderr);
            assert!(!o.status.success(), "{args:?}");
            assert!(said.contains(says), "{args:?}: {said}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A packaged program's backtrace has the frame of a callee inlined into
/// its caller (#2578), AOT and with the JIT runner.
#[test]
fn package_backtrace_has_inlined_frames() {
    let bin = std::env::var("CARGO_BIN_EXE_coil")
        .expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let embed = build_matching_coil_embed(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_pack_inline_frames_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("lanetrap.coil");
    std::fs::write(
        &entry,
        "use io::{stdout, write};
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
",
    )
    .unwrap();
    for aot in [true, false] {
        let out = dir.join(format!("lanetrap_{aot}{}", std::env::consts::EXE_SUFFIX));
        let mut package = Command::new(&bin);
        package.args(["package", "-O", "2", "--fold-calls", "off", "--auto-par", "off"]);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            package.arg("--root").arg(root);
        }
        if !aot {
            package.arg("--no-aot");
        }
        package.arg(&entry).arg("-o").arg(&out).arg("--runner").arg(&embed);
        assert!(package.status().expect("spawn coil package").success(), "package aot={aot} failed");
        let run = run_command_with_timeout(Command::new(&out), RUN_SECS);
        assert!(!run.status.success(), "aot={aot}: expected a panic");
        let stderr = String::from_utf8_lossy(&run.stderr);
        let frames: Vec<&str> = stderr.lines().filter(|l| l.starts_with("  in ")).collect();
        assert_eq!(frames.len(), 3, "aot={aot}: {stderr}");
        assert!(frames[0].starts_with("  in boom at ") && frames[0].ends_with("lanetrap.coil:5:11"), "aot={aot}: {stderr}");
        assert!(frames[1].starts_with("  in run at ") && frames[1].ends_with("lanetrap.coil:11:24"), "aot={aot}: {stderr}");
        assert!(frames[2].starts_with("  in main at ") && frames[2].ends_with("lanetrap.coil:17:12"), "aot={aot}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"), any(target_env = "gnu", target_env = "musl")))]
#[test]
fn aot_package_keeps_live_owners_and_claims_each_drop_once() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_coil"));
    let rt = build_matching_coil_rt(&bin);
    let dir = std::env::temp_dir().join(format!("coil_aot_lifetime_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("app.coil");
    std::fs::write(&entry, include_str!("aot_lifetime.coil.in")).unwrap();
    let exe = dir.join("app");
    let mut cmd = Command::new(bin);
    // `COIL_ROOT_PARITY` is the Rust runtime's.
    cmd.args(["package", "--runtime", "rust"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let package = cmd.arg(&entry).arg("-o").arg(&exe).env("COIL_RT_LIB", rt).output().unwrap();
    assert_linked_native_code(&package);
    let mut run = Command::new(&exe);
    run.env("COIL_ROOT_PARITY", "report");
    let output = run_command_with_timeout(run, RUN_SECS);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    assert!(err.contains("parity=ok") && !err.contains("retain-all"), "{err}");
    let captures: Vec<_> = err.lines().filter_map(|line| line.strip_prefix("coil lifetime: active=")).collect();
    assert!(captures.iter().any(|line| !line.starts_with("0 ")), "{err}");
    assert!(captures.iter().any(|line| line.ends_with(" blocked=1")), "{err}");
    assert_eq!(output.stdout, b"ring:ring377:2\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"), any(target_env = "gnu", target_env = "musl")))]
#[test]
fn aot_package_retires_blocked_and_notified_children_after_root_panic() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_coil"));
    let rt = build_matching_coil_rt(&bin);
    let dir = std::env::temp_dir().join(format!("coil_aot_stopped_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for notify in [false, true] {
        let entry = dir.join(format!("child_{notify}.coil"));
        let signal = if notify { "task_cond_notify(key); collect();" } else { "" };
        std::fs::write(&entry, include_str!("stopped_child.coil.in").replace("// SIGNAL", signal)).unwrap();
        let exe = dir.join(format!("app_{notify}"));
        let mut cmd = Command::new(&bin);
        // `COIL_ROOT_PARITY` and `COIL_RC_LEAKS` are the Rust runtime's.
        cmd.args(["package", "--runtime", "rust", "--memory", "rc"]);
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        let package = cmd.arg(&entry).arg("-o").arg(&exe).env("COIL_RT_LIB", &rt).output().unwrap();
        assert_linked_native_code(&package);
        let mut run = Command::new(&exe);
        run.env("COIL_ROOT_PARITY", "report").env("COIL_RC_LEAKS", "1").env("COIL_MAX_WORKER_THREADS", "1");
        let output = run_command_with_timeout(run, RUN_SECS);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && err.contains("panic: main stopped"), "{err}");
        assert!(!err.contains("coil rc-leaks") && !err.contains("retain-all"), "{err}");
        assert!(err.contains("parity=ok") && err.contains(" blocked=3"), "{err}");
        if notify {
            let (_, after) = err.split_once(" blocked=3").unwrap();
            assert!(after.contains(" blocked=0"), "{err}");
        }
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut ids = stdout.lines().collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["1", "10", "100"]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"), any(target_env = "gnu", target_env = "musl")))]
#[test]
fn aot_package_rechecks_a_child_claim_and_closes_an_abandoned_generator_once() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_coil"));
    let rt = build_matching_coil_rt(&bin);
    let dir = std::env::temp_dir().join(format!("coil_aot_pending_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("pending.coil");
    std::fs::write(&entry, include_str!("aot_pending.coil.in")).unwrap();
    let exe = dir.join("app");
    let mut cmd = Command::new(bin);
    // `COIL_RC_LEAKS` is the Rust runtime's.
    cmd.args(["package", "--runtime", "rust", "--memory", "rc"]);
    for root in compiler::Pipeline::workspace_language_extra_roots() {
        cmd.arg("--root").arg(root);
    }
    let package = cmd.arg(&entry).arg("-o").arg(&exe).env("COIL_RT_LIB", rt).output().unwrap();
    assert_linked_native_code(&package);
    let mut run = Command::new(&exe);
    run.env("COIL_RC_LEAKS", "1");
    let output = run_command_with_timeout(run, RUN_SECS);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && !err.contains("coil rc-leaks"), "{err}");
    assert_eq!(output.stdout, b"1234/2\n");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The runtime's big stacks and its heap's side table opt out of
/// transparent huge pages: with THP set to `always`, the first touch of
/// each took a whole 2 MiB page, and a fib took 6 MB (13 MB with
/// auto-par workers) where C's takes 1.5. Checked on the mapping's
/// `VmFlags` (`nh`), which hold whatever the system's THP setting is.
#[cfg(target_os = "linux")]
#[test]
fn aot_package_stacks_take_no_huge_pages() {
    use std::io::{BufRead, BufReader};
    let bin = std::env::var("CARGO_BIN_EXE_coil").expect("CARGO_BIN_EXE_coil (run via `cargo test -p coil`)");
    let rt = build_matching_coil_rt(Path::new(&bin));
    let dir = std::env::temp_dir().join(format!("coil_aot_no_huge_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = r#"use io::sync::println;
use clock::sleep_ms;
use string::format;

fn depth(int n) -> int {
    if n == 0 {
        return 0;
    }
    return depth(n - 1) + 1;
}

fn main() {
    let _ = println(format("ready %i", depth(1000)));
    let i = 0;
    while i < 3000 {
        sleep_ms(10);
        i = i + 1;
    }
}
"#;
    let entry = dir.join("idle.coil");
    std::fs::write(&entry, src).unwrap();
    for runtime in ["coil", "rust"] {
        let exe = dir.join(format!("idle_{runtime}"));
        let mut cmd = Command::new(&bin);
        cmd.arg("package");
        for root in compiler::Pipeline::workspace_language_extra_roots() {
            cmd.arg("--root").arg(root);
        }
        cmd.arg(&entry).arg("-o").arg(&exe).args(["--runtime", runtime, "--auto-par", "off"]).env("COIL_RT_LIB", &rt);
        let package = cmd.output().expect("spawn coil package");
        assert!(package.status.success(), "package ({runtime}): {}", String::from_utf8_lossy(&package.stderr));
        let mut child = Command::new(&exe).stdout(Stdio::piped()).spawn().expect("run the package");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).unwrap();
        let smaps = std::fs::read_to_string(format!("/proc/{}/smaps", child.id()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(first.trim(), "ready 1000", "{runtime}: the program did not start");
        let smaps = smaps.expect("read smaps");
        // Anonymous writable mappings of 4 MiB to 1 GiB: stacks and the side
        // table. The heap's reservation is larger and keeps huge pages.
        let mut big = Vec::new();
        let mut current: Option<(String, bool)> = None;
        for line in smaps.lines() {
            let mut words = line.split_whitespace();
            let first = words.next().unwrap_or("");
            if let Some((lo, hi)) = first.split_once('-')
                && let (Ok(lo), Ok(hi)) = (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16))
            {
                let perms = words.next().unwrap_or("");
                let named = words.nth(3).is_some();
                let len = hi - lo;
                current = (perms == "rw-p" && !named && (4 << 20..=1 << 30).contains(&len)).then(|| (line.to_string(), false));
            } else if let Some(flags) = line.strip_prefix("VmFlags:")
                && let Some((head, _)) = current.take()
            {
                big.push((head, flags.split_whitespace().any(|f| f == "nh")));
            }
        }
        assert!(!big.is_empty(), "{runtime}: no stack-sized mapping found:\n{smaps}");
        let huge: Vec<_> = big.iter().filter(|(_, nh)| !nh).map(|(head, _)| head.as_str()).collect();
        assert!(huge.is_empty(), "{runtime}: mappings that may take huge pages: {huge:#?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
