//! `coil test --runtime coil`: each case runs on the runtime written in Coil
//! (`compiler/src/prelude/rt.coil`), as a program of its own.
//!
//! A file is compiled here as for the Rust runtime, with a body per case that
//! runs it as a program's `main` would (`compiler::TEST_CASE_WRAPPER`). Its
//! archive goes to a temporary file, and `coil run ARCHIVE --runtime coil
//! --test-case K` runs case `K` in a process of its own: the module (program
//! and runtime) is compiled once, by the first case, and the others take it
//! from the code cache. A case's output is the process's; how it ended is
//! the last thing its body prints on stdout (`TEST_CASE_OK`, or
//! `TEST_CASE_ERR` and its `Err` text), and a panic is the process's report
//! and status. Nothing falls back to the Rust runtime: a program the Coil
//! runtime cannot run fails, with what it lacks as the reason.
//! `docs/internals/coil-runtime-aot.md`, "coil test".
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use compiler::Pipeline;
use compiler::native_mir::NativeBody;

/// A file compiled for the Coil runtime: its archive, and its cases.
pub(crate) struct CoilPrepared {
    pub archive: Vec<u8>,
    /// Each case's name and the index of its body (`None`: the program's
    /// `main`), in run order.
    pub cases: Vec<(String, Option<usize>)>,
    /// Cases are `test`s, whose `Err` fails them (else one `main`).
    pub expect_ok_result: bool,
}

/// How one case ended, from its process.
pub(crate) struct CaseRun {
    pub passed: bool,
    pub reason: Option<String>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

/// The archive of the program `pipeline` just compiled to `constants`, with
/// the MIR of `bodies`.
pub(crate) fn archive(pipeline: &Pipeline, constants: Vec<u64>, bodies: &[NativeBody]) -> Result<Vec<u8>, String> {
    let program = pipeline.archive(constants, |full| {
        let pcs = full.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
        compiler::native_mir::archive::encode(bodies, &pcs, &full.inline_scopes)
    });
    rkyv::to_bytes::<rkyv::rancor::Error>(&program).map(|b| b.to_vec()).map_err(|e| format!("cannot write the archive ({e})"))
}

/// `coil`, beside this binary (`coil test` re-execs `coil-test` from there).
fn coil() -> PathBuf {
    let me = std::env::current_exe().unwrap_or_default();
    me.with_file_name(format!("coil{}", std::env::consts::EXE_SUFFIX))
}

/// Run `prepared`'s cases, in order, each in a process of its own;
/// `timeout` ends one that runs that long. The result is in case order.
pub(crate) fn run_cases(prepared: &CoilPrepared, timeout: Option<Duration>) -> Vec<CaseRun> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!("coil-test-{}-{}.ccoil", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    if let Err(e) = std::fs::write(&path, &prepared.archive) {
        let why = format!("cannot write the program for the Coil runtime ({e})");
        return prepared.cases.iter().map(|_| failed(why.clone())).collect();
    }
    let runs = prepared.cases.iter().map(|(_, case)| run_case(&path, *case, prepared.expect_ok_result, timeout)).collect();
    let _ = std::fs::remove_file(&path);
    runs
}

fn failed(why: String) -> CaseRun {
    CaseRun { passed: false, reason: Some(why), stdout: Vec::new(), stderr: Vec::new(), timed_out: false }
}

fn run_case(archive: &Path, case: Option<usize>, expect_ok_result: bool, timeout: Option<Duration>) -> CaseRun {
    let mut cmd = Command::new(coil());
    cmd.arg("run").arg(archive).args(["--runtime", "coil"]);
    if let Some(k) = case {
        cmd.arg("--test-case").arg(k.to_string());
    }
    // The rc-check cells check the counts at each case's end, as far as
    // the runtime written in Coil can (`COUNT_CHECK` in `rt.coil`).
    if cfg!(feature = "rc-check") {
        cmd.env("COIL_RT_COUNT_CHECK", "1");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("cannot start `coil` for the Coil runtime ({e})")),
    };
    let (output, timed_out) = wait(child, timeout);
    let Some(output) = output else {
        return failed("the case's process could not be read".to_string());
    };
    let mut stdout = output.stdout;
    let stderr = output.stderr;
    if String::from_utf8_lossy(&stderr).contains("without `--runtime coil`") {
        let why = String::from_utf8_lossy(&stderr).lines().find_map(|l| l.strip_prefix("error: ")).unwrap_or("the Coil runtime cannot run it").to_string();
        return CaseRun { passed: false, reason: Some(format!("the Coil runtime cannot run it: {why}")), stdout, stderr, timed_out };
    }
    let status = output.status.code();
    let err = compiler::TEST_CASE_ERR.as_bytes();
    let ok = compiler::TEST_CASE_OK.as_bytes();
    let mut reason = None;
    let mut returned = false;
    if let Some(at) = stdout.windows(err.len()).rposition(|w| w == err) {
        let text = String::from_utf8_lossy(&stdout[at + err.len()..]).into_owned();
        reason = Some(text);
        stdout.truncate(at);
    } else if stdout.ends_with(ok) {
        stdout.truncate(stdout.len() - ok.len());
        returned = true;
    }
    let passed = !timed_out
        && status == Some(0)
        && match expect_ok_result {
            true => returned,
            false => true,
        };
    CaseRun { passed, reason, stdout, stderr, timed_out }
}

/// `child`'s output once it ends, or once `timeout` passed (then killed).
fn wait(mut child: std::process::Child, timeout: Option<Duration>) -> (Option<std::process::Output>, bool) {
    use std::io::Read;
    // Readers drain the pipes, so a chatty case never blocks on them.
    let take = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = take(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = take(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let started = Instant::now();
    let mut timed_out = false;
    let status = match timeout {
        None => child.wait().ok(),
        Some(_) => loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if timeout.is_some_and(|t| started.elapsed() >= t) => {
                let _ = child.kill();
                timed_out = true;
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break None,
        }
        },
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    (status.map(|status| std::process::Output { status, stdout, stderr }), timed_out)
}
