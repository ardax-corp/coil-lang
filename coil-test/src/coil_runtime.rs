//! `coil test` on the runtime written in Coil (`compiler/src/prelude/rt.coil`),
//! the default: each case runs as a program of its own.
//!
//! A file is compiled here as for the Rust runtime, with a body per case that
//! runs it as a program's `main` would (`compiler::TEST_CASE_WRAPPER`). Its
//! archive goes to a temporary file, and `coil run ARCHIVE --runtime coil
//! --test-case K` runs case `K` in a process of its own: the module (program
//! and runtime) is compiled once, by the first case, and the others take it
//! from the code cache. A case's output is the process's; how it ended is
//! the last thing its body prints on stdout (`TEST_CASE_OK`, or
//! `TEST_CASE_ERR` and its `Err` text), and a panic is the process's report
//! and status. With `--coverage` the case counts its probes in a file both
//! processes have (`--test-state`), so a case that crashes still counts.
//! Nothing falls back to the Rust runtime: a program the Coil runtime cannot
//! run fails, with what it lacks as the reason.
//! `docs/internals/coil-runtime-aot.md`, "coil test".
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::ProgramDebug;
use compiler::Pipeline;
use compiler::native_mir::NativeBody;
use compiler::native_mir::coverage::Probes;

/// A file compiled for the Coil runtime: its archive, and its cases.
pub(crate) struct CoilPrepared {
    pub archive: Vec<u8>,
    /// Each case's name and the index of its body (`None`: the program's
    /// `main`), in run order.
    pub cases: Vec<(String, Option<usize>)>,
    /// Cases are `test`s, whose `Err` fails them (else one `main`).
    pub expect_ok_result: bool,
    /// The source the archive was compiled from.
    pub source: PathBuf,
    /// The grants that open the program's C libraries ([`library_flags`]).
    pub libraries: Vec<OsString>,
    /// With `--coverage`: the program's probes, and what they stand for.
    pub probes: Option<CoilProbes>,
}

/// The coverage probes of a [`CoilPrepared`].
pub(crate) struct CoilProbes {
    pub probes: Probes,
    pub debug: ProgramDebug,
    /// The bodies of its cases, which are no project code.
    pub entries: Vec<u32>,
}

/// The flags of this run that say which C libraries a program opens, and
/// from where: an archive does not hold them.
pub(crate) fn library_flags(pipeline: &Pipeline) -> Vec<OsString> {
    let grants = pipeline.host_grants();
    let mut flags = Vec::new();
    let mut flag = |name: &str, value: OsString| flags.extend([name.into(), value]);
    grants.allow_dload.iter().for_each(|stem| flag("--allow-dload", stem.into()));
    grants.dload_pins.iter().for_each(|(stem, sha)| flag("--dload-pin", format!("{stem}={sha}").into()));
    grants.dload_trusted.iter().for_each(|stem| flag("--dload-trusted", stem.into()));
    pipeline.ffi_search_path_bufs().into_iter().for_each(|dir| flag("--ffi-search-path", dir.into()));
    flags
}

/// How one case ended, from its process.
pub(crate) struct CaseRun {
    pub passed: bool,
    /// The program started: a failure is its own.
    pub started: bool,
    /// The hits of each coverage probe.
    pub hits: Option<Vec<u32>>,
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

/// A file of this process's own, gone when this is.
struct Scratch(PathBuf);

impl Scratch {
    fn new(bytes: &[u8]) -> std::io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let file = Self(std::env::temp_dir().join(format!("coil-test-{}-{}.ccoil", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))));
        std::fs::write(&file.0, bytes)?;
        Ok(file)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run `prepared`'s cases, in order, each in a process of its own;
/// `timeout` ends one that runs that long. The result is in case order.
pub(crate) fn run_cases(prepared: &CoilPrepared, timeout: Option<Duration>) -> Vec<CaseRun> {
    match Scratch::new(&prepared.archive) {
        Ok(archive) => prepared.cases.iter().map(|(_, case)| run_case(&archive.0, prepared, *case, timeout)).collect(),
        Err(e) => {
            let why = format!("cannot write the program for the Coil runtime ({e})");
            prepared.cases.iter().map(|_| failed(why.clone())).collect()
        }
    }
}

/// A case that did not start.
fn failed(why: String) -> CaseRun {
    CaseRun { passed: false, started: false, hits: None, reason: Some(why), stdout: Vec::new(), stderr: Vec::new(), timed_out: false }
}

fn run_case(archive: &Path, prepared: &CoilPrepared, case: Option<usize>, timeout: Option<Duration>) -> CaseRun {
    let expect_ok_result = prepared.expect_ok_result;
    let mut cmd = Command::new(coil());
    cmd.arg("run").arg(archive).args(["--runtime", "coil", "--test-source"]).arg(&prepared.source).args(&prepared.libraries);
    if let Some(k) = case {
        cmd.arg("--test-case").arg(k.to_string());
    }
    // Whether it started, then the hits of each probe.
    let probes = prepared.probes.as_ref().map_or(0, |p| p.probes.locs.len());
    let state = match Scratch::new(&vec![0; 4 * (1 + probes)]) {
        Ok(state) => state,
        Err(e) => return failed(format!("cannot write its state file ({e})")),
    };
    cmd.arg("--test-state").arg(&state.0);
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
    let (output, timed_out) = wait(child, timeout, &state.0);
    let Some(output) = output else {
        return failed("the case's process could not be read".to_string());
    };
    let mut stdout = output.stdout;
    let stderr = output.stderr;
    if String::from_utf8_lossy(&stderr).contains("without `--runtime coil`") {
        let why = String::from_utf8_lossy(&stderr).lines().find_map(|l| l.strip_prefix("error: ")).unwrap_or("the Coil runtime cannot run it").to_string();
        return CaseRun { stdout, stderr, timed_out, ..failed(format!("the Coil runtime cannot run it: {why}")) };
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
    } else if !timed_out && crashed(output.status) {
        reason = Some(format!("the case crashed ({})", output.status));
    } else if let Some(code) = status.filter(|&c| !timed_out && (expect_ok_result || c != 0) && (c != 1 || stderr.is_empty())) {
        // A panic is status 1 after its report.
        reason = Some(format!("called `env::exit({code})`"));
    }
    let passed = !timed_out
        && status == Some(0)
        && match expect_ok_result {
            true => returned,
            false => true,
        };
    let state = prepared.probes.as_ref().and_then(|_| std::fs::read(&state.0).ok());
    let hits = state.map(|bytes| bytes.as_chunks::<4>().0.iter().skip(1).map(|&w| u32::from_ne_bytes(w)).collect());
    CaseRun { passed, started: true, hits, reason, stdout, stderr, timed_out }
}

/// Whether a process ended by a fault of its code: a signal, or on Windows
/// an exception's code.
fn crashed(status: std::process::ExitStatus) -> bool {
    match cfg!(windows) {
        true => status.code().is_some_and(|c| c < 0),
        false => status.code().is_none(),
    }
}

/// How long a case's process may take before its program starts: the first
/// one of a file compiles it, and the first of a `coil` build the runtime.
const START_LIMIT: Duration = Duration::from_secs(600);

/// Whether the program of the process with this state file started.
fn has_started(state: &Path) -> bool {
    use std::io::Read;
    let mut word = [0; 4];
    std::fs::File::open(state).and_then(|mut f| f.read_exact(&mut word)).is_ok() && word != [0; 4]
}

/// `child`'s output once it ends, or once `timeout` passed since its program
/// started, as `state` says (then killed).
fn wait(mut child: std::process::Child, timeout: Option<Duration>, state: &Path) -> (Option<std::process::Output>, bool) {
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
    let mut since = Instant::now();
    let mut running = false;
    let mut timed_out = false;
    let status = match timeout {
        None => child.wait().ok(),
        Some(timeout) => loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if since.elapsed() >= if running { timeout } else { timeout.max(START_LIMIT) } => {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().ok();
                }
                Ok(None) => {
                    if !running && has_started(state) {
                        running = true;
                        since = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break None,
            }
        },
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    (status.map(|status| std::process::Output { status, stdout, stderr }), timed_out)
}
