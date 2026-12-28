//! How `coil test` runs a file's cases: each as a program of its own, on the
//! runtime written in Coil (`compiler/src/prelude/rt.coil`).
//!
//! A file is compiled with a body per case that runs it as a program's
//! `main` would (`compiler::TEST_CASE_WRAPPER`). With `--engine native`, the
//! default, its archive goes to a temporary file, and `coil run ARCHIVE
//! --test-case K` runs case `K` in a process of its own: the module (program
//! and runtime) is compiled once, by the first case, and the others take it
//! from the code cache. With `--engine wasm` it becomes a WebAssembly module
//! that each case runs from its start, in this process
//! (`coil_host::engine`).
//!
//! A case's output is the program's; how it ended is the last thing its body
//! prints on stdout (`TEST_CASE_OK`, or `TEST_CASE_ERR` and its `Err` text),
//! and a panic is the program's report and status. With `--coverage` the
//! case counts its probes where this process reads them (`--test-state`), so
//! a case that crashes still counts. A program that cannot start fails, with
//! what it lacks as the reason. `docs/internals/test-runner.md`, "How the
//! cases run".
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use coil_host::engine::{self, Printed, Runner};
use common::ProgramDebug;
use compiler::Pipeline;
use compiler::native_mir::NativeBody;
use compiler::native_mir::coverage::Probes;

use crate::runner::Engine;

/// What runs a file's cases.
pub(crate) enum Program {
    /// `coil run` on this archive.
    Archive(Vec<u8>),
    /// The WebAssembly engine.
    Module(Runner),
}

/// A file compiled for its cases to run.
pub(crate) struct Prepared {
    pub program: Program,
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
    pub probes: Option<CaseProbes>,
}

/// The coverage probes of a [`Prepared`].
pub(crate) struct CaseProbes {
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

/// How one case ended.
#[derive(Default)]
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
    /// How long the program ran.
    pub time: Duration,
}

impl CaseRun {
    /// A case decided without running anything.
    pub fn decided(passed: bool, reason: Option<String>) -> Self {
        Self { passed, reason, ..Self::default() }
    }
}

/// The program `pipeline` just compiled to `constants`, with the MIR of
/// `bodies`, for `engine` to run.
pub(crate) fn program(pipeline: &Pipeline, constants: Vec<u64>, bodies: &[NativeBody], engine: Engine) -> Result<Program, String> {
    let program = pipeline.archive(constants, |full| {
        let pcs = full.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
        compiler::native_mir::archive::encode(bodies, &pcs, &full.inline_scopes)
    });
    match engine {
        Engine::Native => rkyv::to_bytes::<rkyv::rancor::Error>(&program).map(|b| Program::Archive(b.to_vec())).map_err(|e| format!("cannot write the archive ({e})")),
        Engine::Wasm => engine::compile(&program).and_then(|p| Runner::new(p, true)).map(Program::Module).map_err(|why| format!("no WebAssembly module: {}", why.replace('\n', "; "))),
    }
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

/// How long cases may take.
#[derive(Clone, Copy, Default)]
pub(crate) struct Limits {
    /// A case that runs this long is ended, and fails.
    pub case: Option<Duration>,
    /// Nothing runs past this.
    pub until: Option<Instant>,
}

/// Run `prepared`'s cases, in order, each a program of its own. The result
/// is in case order.
pub(crate) fn run_cases(prepared: &Prepared, limits: Limits) -> Vec<CaseRun> {
    let mut runs = Vec::new();
    run_each(prepared, prepared.cases.iter().map(|&(_, case)| (case, limits)), |_, run| runs.push(run));
    runs
}

/// Run `cases` of `prepared`, each under its limits, and tell `done` how
/// each ended before the next one is asked for.
pub(crate) fn run_each(prepared: &Prepared, cases: impl Iterator<Item = (Option<usize>, Limits)>, mut done: impl FnMut(usize, CaseRun)) {
    let archive = match &prepared.program {
        Program::Module(_) => Ok(None),
        Program::Archive(archive) => Scratch::new(archive).map(Some),
    };
    for (i, (case, limits)) in cases.enumerate() {
        done(i, match (&prepared.program, &archive) {
            (Program::Module(runner), _) => run_inside(runner, prepared, case, limits),
            (_, Ok(Some(archive))) => run_process(&archive.0, prepared, case, limits),
            (_, Ok(None)) => unreachable!("it was written"),
            (_, Err(e)) => CaseRun::decided(false, Some(format!("cannot write the program to run it ({e})"))),
        });
    }
}

/// How a case's program ended.
struct Exit {
    status: Option<i32>,
    /// It ended by a fault of its code: which.
    fault: Option<String>,
    timed_out: bool,
    time: Duration,
}

/// A case on the WebAssembly engine.
fn run_inside(runner: &Runner, prepared: &Prepared, case: Option<usize>, limits: Limits) -> CaseRun {
    let (stdout, stderr) = (Printed::default(), Printed::default());
    let start = Instant::now();
    let until = [limits.case.map(|t| start + t), limits.until].into_iter().flatten().min();
    let args = vec![prepared.source.display().to_string()];
    match runner.run(case, args, Some((stdout.clone(), stderr.clone())), until) {
        Ok(ended) => {
            let exit = Exit { status: Some(ended.status), fault: ended.fault, timed_out: ended.timed_out, time: start.elapsed() };
            let hits = prepared.probes.as_ref().map(|p| {
                let mut hits = ended.hits;
                hits.resize(p.probes.locs.len(), 0);
                hits
            });
            verdict(prepared, exit, stdout.take(), stderr.take(), hits)
        }
        Err(why) => CaseRun::decided(false, Some(why)),
    }
}

/// A case as a process: `coil run` on the file's archive.
fn run_process(archive: &Path, prepared: &Prepared, case: Option<usize>, limits: Limits) -> CaseRun {
    let failed = |why: String| CaseRun::decided(false, Some(why));
    let mut cmd = Command::new(coil());
    cmd.arg("run").arg(archive).args(["--test-source"]).arg(&prepared.source).args(&prepared.libraries);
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
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("cannot start `coil` to run it ({e})")),
    };
    let (output, timed_out, time) = wait(child, limits, &state.0);
    let Some(output) = output else {
        return failed("the case's process could not be read".to_string());
    };
    let status = output.status.code();
    if !timed_out && status == Some(1) && !has_started(&state.0) {
        let why = String::from_utf8_lossy(&output.stderr).lines().find_map(|l| l.strip_prefix("error: ")).unwrap_or("it did not start").to_string();
        return CaseRun { stdout: output.stdout, stderr: output.stderr, ..failed(format!("it cannot run: {why}")) };
    }
    let state = prepared.probes.as_ref().and_then(|_| std::fs::read(&state.0).ok());
    let hits = state.map(|bytes| bytes.as_chunks::<4>().0.iter().skip(1).map(|&w| u32::from_ne_bytes(w)).collect());
    let fault = (!timed_out && crashed(output.status)).then(|| output.status.to_string());
    verdict(prepared, Exit { status, fault, timed_out, time }, output.stdout, output.stderr, hits)
}

/// What `exit` and the output say of a case.
fn verdict(prepared: &Prepared, exit: Exit, mut stdout: Vec<u8>, stderr: Vec<u8>, hits: Option<Vec<u32>>) -> CaseRun {
    let Exit { status, fault, timed_out, time } = exit;
    let expect_ok_result = prepared.expect_ok_result;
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
    } else if let Some(fault) = fault {
        reason = Some(format!("the case crashed ({fault})"));
    } else if let Some(code) = status.filter(|&c| !timed_out && (expect_ok_result || c != 0) && (c != 1 || stderr.is_empty())) {
        // A panic is status 1 after its report.
        reason = Some(format!("called `env::exit({code})`"));
    }
    let leaked = leaks_fail().then(|| String::from_utf8_lossy(&stderr).lines().rfind(|l| l.starts_with("coil rc-leaks: ")).map(str::to_string)).flatten();
    if status == Some(0) && reason.is_none() {
        reason = leaked.clone();
    }
    let passed = !timed_out
        && status == Some(0)
        && leaked.is_none()
        && match expect_ok_result {
            true => returned,
            false => true,
        };
    CaseRun { passed, started: true, hits, reason, stdout, stderr, timed_out, time }
}

/// `COIL_RC_LEAKS=1`: a case whose program says its counts left objects at
/// its end fails (the leak-check cell).
fn leaks_fail() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("COIL_RC_LEAKS").is_some_and(|v| v == "1"))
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

/// `child`'s output once it ends, or once its limit passed since its program
/// started, as `state` says (then killed); and how long that ran.
fn wait(mut child: std::process::Child, limits: Limits, state: &Path) -> (Option<std::process::Output>, bool, Duration) {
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
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let limit = limits.case.map(|t| if running { t } else { t.max(START_LIMIT) });
                if limit.is_some_and(|t| since.elapsed() >= t) || limits.until.is_some_and(|t| Instant::now() >= t) {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().ok();
                }
                if !running && has_started(state) {
                    running = true;
                    since = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break None,
        }
    };
    let time = since.elapsed();
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    (status.map(|status| std::process::Output { status, stdout, stderr }), timed_out, time)
}
