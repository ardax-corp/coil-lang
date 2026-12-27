//! `coil FILE --runtime coil` and `coil run X.ccoil --runtime coil`: the
//! program and the runtime written in Coil compiled in memory, as
//! `coil package` links them (docs/internals/coil-runtime-aot.md, "On the
//! JIT"). Nothing of the Rust runtime runs the program. A program the Coil
//! runtime cannot run stops before it starts: with `--runtime coil` it
//! fails, and when the runtime was not named ([`FALLBACK`]) it runs on the
//! Rust runtime, after a note that says why.
use std::process::exit;
use std::sync::Arc;

use compiler::Pipeline;
use compiler::native_mir::NativeBody;
use common::{ARCHIVE_VERSION, PACKAGE_FLAG_USES_FFI, linked_package};

use super::{AotInputs, Emit, Libraries, LinkInputs, RuntimeKind, StripSymbols, aot_inputs, compile_program, gap_report, has_byte_hooks, libraries, note_unused_hooks, start_id, with_coil_runtime, with_native_start};
use crate::target::Target;

/// What `coil test` asks of the run: a test case in place of `main`
/// ([`coil_native::case_starts`]), where the program's source is, and
/// where its coverage counts go.
pub static TEST: std::sync::OnceLock<crate::cli::TestRunFlags> = std::sync::OnceLock::new();

/// `COIL_RT_COUNT_CHECK` (set by `coil test --runtime coil` in the
/// rc-check cells): the runtime checks the counts at the program's end
/// (`COUNT_CHECK` in `rt.coil`).
fn count_check() {
    compiler::macros::set_rt_count_check(std::env::var_os("COIL_RT_COUNT_CHECK").is_some_and(|v| v == "1"));
}

/// The runtime was not named on the command line: a program the Coil
/// runtime cannot run goes to the Rust runtime ([`fall_back`]).
pub static FALLBACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set in the environment of the `coil` that [`fall_back`] starts: it runs
/// the program on the Rust runtime, with no warning.
pub const FALLBACK_ENV: &str = "COIL_JIT_FALLBACK";

/// What a program the Coil runtime cannot run on the JIT is told.
const USE_RUST: &str = "run it without `--runtime coil` to use the Rust runtime";

/// The link of a program run in this process: the host, no library.
pub(super) fn in_process() -> LinkInputs {
    LinkInputs {
        aot: false,
        no_aot: false,
        runtime: RuntimeKind::Coil,
        wasm_coil: false,
        emit: Emit::Exe,
        statics: Vec::new(),
        shared: Vec::new(),
        args: Vec::new(),
        strip: StripSymbols::Debug,
        target_cpu: common::TargetCpu::Native,
        target: Target::default(),
    }
}

/// Stop with `why` and the way to the Rust runtime, or with [`FALLBACK`]
/// go there.
fn refuse(pipeline: &mut Pipeline, why: &str) -> ! {
    if FALLBACK.load(std::sync::atomic::Ordering::Relaxed) {
        fall_back(why);
    }
    let _ = pipeline.finish_reporting();
    eprintln!("error: {why}");
    eprintln!("  help: {USE_RUST}");
    exit(1);
}

/// Opens the libraries of the program in `filename` for its code to call,
/// as the grants on the command line allow.
fn opener<'a>(pipeline: &'a Pipeline, filename: &'a str) -> impl FnMut(&str, &str) -> Result<usize, String> + 'a {
    let filename = TEST.get().and_then(|t| t.test_source.as_deref()).unwrap_or(std::path::Path::new(filename));
    let base = filename.parent().filter(|p| !p.as_os_str().is_empty()).map(std::path::Path::to_path_buf);
    let mut libraries = machine::OpenLibraries::new(super::library_gate(pipeline), base, pipeline.ffi_search_path_bufs());
    move |library, symbol| libraries.symbol(library, symbol)
}

/// What keeps a program's archive in the build cache.
pub type Store<'a> = &'a dyn Fn(&Pipeline, &[u8]);

/// Run this command again on the Rust runtime, after a note with `why` the
/// Coil runtime does not run it. Nothing of the program ran, and its
/// diagnostics were not shown: the run on the Rust runtime shows them.
fn fall_back(why: &str) -> ! {
    eprintln!("note: running on the Rust runtime: {why}");
    let mut args = std::env::args_os();
    let Some(exe) = std::env::current_exe().ok() else {
        eprintln!("error: cannot start `coil` again on the Rust runtime");
        exit(1);
    };
    let _ = args.next();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args).env(FALLBACK_ENV, "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("error: cannot start `coil` again on the Rust runtime ({e})");
        exit(1);
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("error: cannot start `coil` again on the Rust runtime ({e})");
            exit(1);
        }
    }
}

/// `coil FILE --runtime coil`: compile `filename` and run it with `argv`
/// (its path, then its arguments). `store` keeps the program's archive in
/// the build cache; with `code`, the module goes to the code cache under
/// that archive's key ([`run_cached`]).
pub fn run_source(pipeline: &mut Pipeline, filename: &str, argv: &[String], store: Option<Store>, code: bool) -> ! {
    count_check();
    super::coil_runtime::start_reading(in_process().target);
    pipeline.set_runs_mir();
    compiler::native_mir::start_native_capture();
    let program = compile_program(pipeline, filename);
    crate::end_compile_progress();
    let Ok(program) = program else {
        let _ = pipeline.finish_reporting();
        exit(1);
    };
    let bodies = compiler::native_mir::take_native_capture();
    let mut key = None;
    if store.is_some() || code {
        let archive = crate::archive_bytes(pipeline, program.constants.clone(), &bodies);
        if let Some(store) = store {
            store(pipeline, &archive);
        }
        key = code.then(|| crate::code_cache::coil_key(&archive)).flatten();
    }
    let link = in_process();
    let (bodies, _) = with_native_start(pipeline, &bodies, &program);
    note_unused_hooks(pipeline.strategy_overrides());
    let all = match with_coil_runtime(&bodies, &link, pipeline.memory(), pipeline.strategy_overrides()) {
        Ok(all) => all,
        Err(e) => refuse(pipeline, &e),
    };
    let inputs = match aot_inputs(pipeline, &all, &link, &program) {
        Ok(inputs) => inputs,
        Err(e) => refuse(pipeline, &e),
    };
    run(pipeline, filename, &all, inputs, &program.strings, argv, key)
}

/// Run the module the code cache keeps under `key` with `argv`, first
/// repeating `report`, the warnings of the compile it stands for. `false`
/// when there is none that loads (a damaged entry goes): the caller
/// compiles.
pub fn run_cached(pipeline: &mut Pipeline, filename: &str, key: &str, argv: &[String], report: &[u8]) -> bool {
    let Some(dir) = crate::code_cache::dir() else { return false };
    let Some(image) = crate::code_cache::load(&dir, key) else { return false };
    let jit = match coil_native::load_coil(&image, &mut opener(pipeline, filename)) {
        Ok(jit) => jit,
        Err(e) => {
            eprintln!("warning: cached code for this program does not load ({e}); compiling it again");
            crate::code_cache::remove(&dir, key);
            return false;
        }
    };
    crate::end_compile_progress();
    use std::io::Write;
    let _ = std::io::stderr().write_all(report);
    if std::env::var_os("COIL_NATIVE_STATS").is_some() {
        eprintln!("native: code from the cache, on the Coil runtime");
    }
    start(pipeline, jit, argv)
}

/// `coil run X.ccoil --runtime coil`: run `loaded`, the `archive`, with `argv`,
/// keeping the module in the code cache under `key`.
pub fn run_archive(pipeline: &mut Pipeline, archive: &str, loaded: &coil_cli::LoadedArchive, bodies: Vec<NativeBody>, pcs: std::collections::HashMap<String, u32>, argv: &[String], key: Option<String>) -> ! {
    count_check();
    let start = match coil_native::start_body(&bodies, &pcs, &loaded.startup, loaded.main) {
        Ok(b) => b,
        Err(e) => refuse(pipeline, &format!("native start failed ({e})")),
    };
    let id = start_id(&bodies);
    let mut bodies = bodies;
    bodies.push(start);
    let mut pcs = pcs;
    // An archive compiled with a body per test case starts each of them
    // too ([`TEST`]), from the same module.
    let cases = match coil_native::case_starts(&bodies, &pcs, &loaded.startup) {
        Ok(cases) => cases,
        Err(e) => refuse(pipeline, &format!("native start failed ({e})")),
    };
    let first = pcs.values().max().map_or(0, |&m| m + 1).max(id + 1);
    for (case, pc) in cases.into_iter().zip(first..) {
        pcs.insert(case.name.clone(), pc);
        bodies.push(case);
    }
    pcs.insert(coil_native::START_NAME.to_string(), id);
    let link = in_process();
    let hooks: Vec<&str> = loaded.strategy_hooks.iter().map(String::as_str).collect();
    note_unused_hooks(&hooks);
    let all = match with_coil_runtime(&bodies, &link, loaded.memory, &hooks) {
        Ok(all) => all,
        Err(e) => refuse(pipeline, &e),
    };
    let Libraries { linked, all_linked, opened } = libraries(loaded.externs.clone(), &link);
    let exports: Option<Vec<_>> = loaded.exports.iter().map(common::ArchivedExport::exported).collect();
    let Some(exports) = exports else { refuse(pipeline, "the archive has an `extern fn` whose C signature this `coil` cannot read") };
    let mut debug = loaded.debug.clone();
    debug.fn_symbols.push(common::FnDebugSym { name: coil_native::START_NAME.to_string(), body_id: id });
    let entry = coil_native::AotEntryPoints {
        main: true,
        exports,
        debug: None,
        target_cpu: link.target_cpu.clone(),
        target: link.target.backend_triple(),
        coil_runtime: true,
        byte_hooks: has_byte_hooks(&hooks),
        memory_options: loaded.memory_options,
        report_debug: Some(debug),
        strings: loaded.strings.clone(),
        constants: loaded.constants.clone(),
        structs: loaded.struct_layouts.clone(),
        class_kinds: loaded.class_word_kinds.clone(),
        // An archive's MIR is optimized as it was built: take the runtime's
        // small bodies in place, as an optimized package does.
        inline_runtime: true,
    };
    run(pipeline, archive, &all, AotInputs { pcs, linked, all_linked, opened, entry }, &loaded.strings, argv, key)
}

/// Compile `bodies` (the program's, its start and the runtime's) with
/// `inputs` in memory and run its `main` (`strings`: the program's string
/// table): the process ends with the program's status. A module that runs
/// goes to the code cache under `key`. `filename`: the program's
/// source or archive, next to which its libraries may be.
fn run(pipeline: &mut Pipeline, filename: &str, bodies: &[NativeBody], inputs: AotInputs, strings: &[String], argv: &[String], key: Option<String>) -> ! {
    let AotInputs { pcs, linked, all_linked, opened, mut entry } = inputs;
    // A file with no `main` still initializes its statics: its start runs
    // them and nothing else.
    entry.main = true;
    let (uses_ffi, _) = compiler::native_mir::ffi_use(bodies, strings);
    let package = linked_package(&[], None, if uses_ffi { PACKAGE_FLAG_USES_FFI } else { 0 }, ARCHIVE_VERSION);
    // The functions of earlier programs are as good as this one's code: kept
    // only with it.
    let functions = key.as_ref().and_then(|_| crate::code_cache::dir()).map(|dir| Arc::new(crate::code_cache::load_functions(&dir)));
    let made = coil_native::jit_coil(bodies, &pcs, &linked, all_linked, &opened, &package, &entry, key.is_some(), functions.as_ref(), &mut opener(pipeline, filename));
    let mut jit = match made {
        Ok(jit) => jit,
        Err(e) => refuse(pipeline, &format!("native code for the program failed ({e})")),
    };
    if std::env::var_os("COIL_NATIVE_STATS").is_some() {
        eprintln!("native: {} functions compiled on the Coil runtime", jit.compiled.len());
        if let Some(functions) = &functions {
            let (kept, made) = functions.counts();
            eprintln!("native: {kept} functions from the function cache, {made} new");
        }
    }
    // Writing them takes as long as compiling a test file's own, so a suite's
    // hundreds of programs only read them once the runtime's are there.
    let worth_keeping = TEST.get().is_none_or(|t| t.test_source.is_none()) || functions.as_ref().is_some_and(|f| f.counts().0 < f.counts().1);
    if let (true, Some(functions), Some(dir)) = (worth_keeping, &functions, crate::code_cache::dir()) {
        let _ = crate::code_cache::store_functions(&dir, functions);
    }
    let image = jit.image.take();
    let runs = jit.unbound.is_empty() && jit.unopened.is_empty() && jit.refused.is_empty() && gap_report(&Default::default(), &jit.host_calls, &[]).is_none();
    if let (true, Some(key), Some(dir), Some(image)) = (runs, key, crate::code_cache::dir(), image) {
        // A run that cannot keep its code still runs.
        let _ = crate::code_cache::store(&dir, &key, &image);
    }
    start(pipeline, jit, argv)
}

/// Run `jit`'s `main` with `argv`, unless it names what it does not have.
fn start(pipeline: &mut Pipeline, jit: coil_native::CoilJit, argv: &[String]) -> ! {
    // A runtime entry with no Coil body, or a C function this process does
    // not have.
    let (runtime, c): (Vec<&String>, Vec<&String>) = jit.unbound.iter().partition(|s| coil_native::runtime_surface::is_runtime_symbol(s));
    let surface: coil_native::runtime_surface::Surface = runtime.into_iter().map(|s| (s.clone(), std::iter::once("native code".to_string()).collect())).collect();
    if let Some(why) = gap_report(&surface, &jit.host_calls, &jit.refused) {
        refuse(pipeline, &why);
    }
    if !c.is_empty() {
        let names: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
        refuse(pipeline, &format!("the program calls C functions this process does not have: {}", names.join(", ")));
    }
    if !jit.unopened.is_empty() {
        refuse(pipeline, &jit.unopened.join("; "));
    }
    if let Some(test) = TEST.get() {
        if let Some(k) = test.test_case
            && let Err(e) = jit.select_case(k)
        {
            refuse(pipeline, &e);
        }
        if let Some(file) = &test.test_state {
            match super::test_state::map(file) {
                // SAFETY: `coil test` sized the file for a word and the
                // program's probes, and the mapping is never undone.
                Ok(state) => unsafe {
                    jit.count_probes(state.add(1));
                    state.write_volatile(1);
                },
                Err(e) => refuse(pipeline, &format!("cannot map {} ({e})", file.display())),
            }
        }
    }
    if let Err(e) = pipeline.finish_reporting() {
        eprintln!("warning: failed to flush diagnostics: {e}");
    }
    // SAFETY: the one run of this module in the process.
    let status = unsafe { jit.run_main(argv) };
    // A thread the program left may still run its code until the exit.
    jit.leak();
    match status {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("error: {e}");
            exit(1);
        }
    }
}
