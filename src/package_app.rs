//! `coil package` — compile entry and append to a runner template.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;

use coil_cli::resolve_default_runner;
use common::{
    append_package_payload_with_natives, dload_request_stem,
    is_packaged_executable, is_system_ffi_stem, linked_package, ArchivedProgram,
    NativeLock, NativeLockEntry, ARCHIVE_VERSION, PACKAGE_FLAG_USES_FFI,
};
use compiler::Pipeline;
use machine::platform_shared_lib_filename;
use reporting::ErrorCode;
use rkyv::rancor::Error;
use sha2::{Digest, Sha256};

#[cfg(not(target_family = "wasm"))]
mod coil_runtime;
#[cfg(not(target_family = "wasm"))]
pub use coil_runtime::write_carried as write_carried_runtime;
#[cfg(not(target_family = "wasm"))]
pub mod jit;
#[cfg(not(target_family = "wasm"))]
mod test_state;
#[cfg(not(target_family = "wasm"))]
mod wasm_coil;

use crate::fail_and_exit;
use crate::target::Target;
#[cfg(not(target_family = "wasm"))]
use crate::target::Kit;

/// Compile `filename` to an archive at the pipeline's `-g` level
/// (`coil package` defaults to `-g1`; `--strip-debug` is `-g0`).
fn compile_program(pipeline: &mut Pipeline, filename: &str) -> Result<ArchivedProgram, ()> {
    let constants = pipeline.compile_src_from_file(filename).map_err(|_| ())?;
    // Cleanup ranges are behaviour (panics run `defer`s), not debug info:
    // `set_debug` keeps them at every level.
    // Native code locates its panics by byte span: an AOT payload keeps the
    // spans with the lines.
    Ok(pipeline.archive(constants, |_| Vec::new()))
}

/// The payload bytes of `program`.
fn payload_bytes(pipeline: &mut Pipeline, program: &ArchivedProgram) -> Vec<u8> {
    match rkyv::to_bytes::<Error>(program) {
        Ok(b) => b.as_slice().to_vec(),
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, format!("Unable to serialize archive: {e}")),
    }
}

/// `program` with its native MIR, for the runner to JIT. The runner has no interpreter
/// to run what does not compile, so that shows here and not on the target.
#[cfg(not(target_family = "wasm"))]
fn add_native_mir(pipeline: &mut Pipeline, program: &mut ArchivedProgram, bodies: &[compiler::native_mir::NativeBody], wasm_codegen: bool) {
    let mut pcs = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    // The inline scopes the `-g` level keeps.
    let scopes = pipeline.program_debug().inline_scopes;
    match coil_native::jit(bodies, &pcs) {
        Ok(jitted) if jitted.refused.is_empty() => {
            if wasm_codegen {
                let trace = program.main.is_some() && pipeline.memory() == common::MemoryStrategy::MarkSweep
                    && pipeline.registered_strategy().is_none();
                crate::package_wasm::twin_entries(bodies, &mut pcs, trace);
            }
            program.native_mir = coil_native::section::encode(bodies, &pcs, &scopes);
        }
        Ok(jitted) => refused_exit(&jitted.refused),
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, format!("native code for the package failed ({e})")),
    }
}

#[cfg(target_family = "wasm")]
fn add_native_mir(_: &mut Pipeline, _: &mut ArchivedProgram, _: &[compiler::native_mir::NativeBody], _: bool) {}

/// A package has no interpreter: a body native code refuses is an error.
#[cfg(not(target_family = "wasm"))]
fn refused_exit(refused: &[(String, String)]) -> ! {
    for (name, why) in refused {
        eprintln!("error: `{name}` cannot compile to native code: {why}");
    }
    eprintln!("  help: a package has no interpreter; `coil FILE` still runs the program");
    exit(1);
}

/// What [`coil_native::aot`] takes for the program besides its bodies and
/// package ([`aot_inputs`]).
#[cfg(not(target_family = "wasm"))]
pub(crate) struct AotInputs {
    /// Function name to body id, with the native start's.
    pub pcs: std::collections::HashMap<String, u32>,
    /// The `extern` functions the executable links, as `(stem, symbol)`.
    pub linked: Vec<(String, String)>,
    /// They are every one the program declares.
    pub all_linked: bool,
    /// The ones among them whose library the process that maps the code
    /// opens, by the library's name in the program: none in an executable
    /// `coil package` links ([`LinkInputs::aot`]).
    pub opened: Vec<(String, String)>,
    pub entry: coil_native::AotEntryPoints,
}

/// Where an executable or code in a process finds each C function a
/// program declares: the `linked`, `all_linked` and `opened` of
/// [`AotInputs`].
#[cfg(not(target_family = "wasm"))]
struct Libraries {
    linked: Vec<(String, String)>,
    all_linked: bool,
    opened: Vec<(String, String)>,
}

/// The [`Libraries`] of the C functions `externs` (library, symbol) for
/// `link`.
#[cfg(not(target_family = "wasm"))]
fn libraries(externs: Vec<(String, String)>, link: &LinkInputs) -> Libraries {
    let declared = externs.len();
    let library = |lib: &str| common::system_library(lib).or_else(|| common::system_library(&machine::dload_request_stem(lib)));
    // Code that a process maps calls into libraries that process opens.
    let opens = |lib: &str| !link.aot && match library(lib) {
        Some(common::SystemLibrary::C) => false,
        Some(_) => links_system_library(link.target, lib),
        None => true,
    };
    let opened: Vec<(String, String)> = externs.iter().filter(|(lib, _)| opens(lib)).cloned().collect();
    let linked: Vec<(String, String)> = externs
        .into_iter()
        .filter_map(|(lib, sym)| {
            let stem = machine::dload_request_stem(&lib);
            // `extern "c"`: every executable links the C library, so the
            // linker binds its functions like a linked library's; so are
            // the system libraries it links for the target.
            let system = links_system_library(link.target, &lib);
            (system || opens(&lib) || link.statics.iter().any(|s| s.stem == stem) || link.shared.iter().any(|s| s.stem == stem)).then_some((stem, sym))
        })
        .collect();
    let all_linked = linked.len() == declared;
    Libraries { linked, all_linked, opened }
}

/// Whether a strategy's `hooks` hand out the program's buffers.
#[cfg(not(target_family = "wasm"))]
fn has_byte_hooks(hooks: &[&str]) -> bool {
    hooks.iter().any(|h| h.ends_with("::alloc_bytes"))
}

/// The [`AotInputs`] of the program `pipeline` compiled, for `link`.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn aot_inputs(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, program: &ArchivedProgram) -> Result<AotInputs, String> {
    // The linked package carries only data. Check the code against its
    // selected strategy here, while the hook bodies are still available.
    let mut expected = compiler::macros::memory_hooks(pipeline.memory());
    let mut hooks = bodies.iter().map(|b| b.name.as_str()).filter(|name| compiler::macros::is_count_hook(name)).collect::<Vec<_>>();
    hooks.sort_unstable();
    expected.sort_unstable();
    if hooks != expected {
        return Err("native count hooks disagree with the selected memory strategy".into());
    }
    let debug = pipeline.program_debug_full();
    let mut pcs: std::collections::HashMap<String, u32> = debug.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    if bodies.iter().any(|b| b.name == coil_native::START_NAME) {
        pcs.insert(coil_native::START_NAME.to_string(), start_id(bodies));
    }
    let Libraries { linked, all_linked, opened } = libraries(pipeline.extern_symbols(), link);
    for s in &link.statics {
        if !linked.iter().any(|(stem, _)| *stem == s.stem) {
            eprintln!("warning: `--link-static {}`: no `extern \"{}\"` block declares a function", s.path.display(), s.stem);
        }
    }
    // DWARF goes where a native debugger can read it: the object or library
    // a host links (`--emit`) or loads, or an executable that keeps its
    // debug info.
    let dwarf = link.emit != Emit::Exe || (link.aot && link.strip == StripSymbols::None);
    let entry = coil_native::AotEntryPoints {
        main: pipeline.main_offset().is_some(),
        exports: pipeline.exports(),
        debug: dwarf.then(|| debug.clone()),
        target_cpu: link.target_cpu.clone(),
        target: link.target.backend_triple(),
        coil_runtime: link.runtime == RuntimeKind::Coil,
        byte_hooks: has_byte_hooks(pipeline.strategy_overrides()),
        memory_options: pipeline.memory_options(),
        strings: if link.runtime == RuntimeKind::Coil { program.strings.clone() } else { Vec::new() },
        structs: if link.runtime == RuntimeKind::Coil { pipeline.archived_struct_layouts() } else { Vec::new() },
        class_kinds: if link.runtime == RuntimeKind::Coil { pipeline.class_word_kinds() } else { Vec::new() },
        constants: if link.runtime == RuntimeKind::Coil { program.constants.clone() } else { Vec::new() },
        // `-O size` keeps every call; `-O 0` and `-O 1` keep code as written.
        inline_runtime: matches!(pipeline.opt_level(), compiler::OptLevel::Standard | compiler::OptLevel::Aggressive),
        report_debug: (link.runtime == RuntimeKind::Coil).then(|| {
            // What `-g` keeps (`-g0` nothing: a panic names no place and
            // no function, as on the Rust runtime). The native start is a
            // function of its own, no program's.
            let mut debug = debug.clone().with_level(pipeline.debug_level());
            if let Some(&id) = pcs.get(coil_native::START_NAME) {
                debug.fn_symbols.push(common::FnDebugSym { name: coil_native::START_NAME.to_string(), body_id: id });
            }
            debug
        }),
    };
    Ok(AotInputs { pcs, linked, all_linked, opened, entry })
}

/// Link an AOT executable for the program just compiled: its MIR through
/// The object for the program: native code, its tables and `package`.
/// `Err` when the backend fails; a body it refuses ends the run.
#[cfg(not(target_family = "wasm"))]
/// `strings` is the program's string table, which an executable on the
/// runtime written in Coil carries as objects.
fn aot_object(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, package: &[u8], program: &ArchivedProgram) -> Result<coil_native::AotObject, String> {
    let AotInputs { pcs, linked, all_linked, entry, .. } = aot_inputs(pipeline, bodies, link, program)?;
    let object = coil_native::aot(bodies, &pcs, &linked, all_linked, package, &entry).map_err(|e| format!("native code for the package failed ({e})"))?;
    if std::env::var_os("COIL_NATIVE_STATS").is_some_and(|v| v == "2") {
        for (name, why) in &object.refused {
            eprintln!("  refused: {name}: {why}");
        }
    }
    if !object.refused.is_empty() {
        refused_exit(&object.refused);
    }
    Ok(object)
}

/// The program for the runner to map (`--no-aot`): its code and the runtime
/// written in Coil, compiled. A program that runtime cannot run fails to
/// package.
#[cfg(not(target_family = "wasm"))]
fn runner_image(pipeline: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, flags: u32, program: &ArchivedProgram) -> Vec<u8> {
    let (bodies, data) = with_native_start(pipeline, bodies, program);
    note_unused_hooks(pipeline.strategy_overrides());
    match compiled_image(pipeline, &bodies, link, flags, &data) {
        Ok(image) => image,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("  help: {USE_RUST}");
            exit(1);
        }
    }
}

/// `bodies`, with their start, and the runtime written in Coil compiled for
/// another process to map. `Err`: why that runtime cannot run them.
#[cfg(not(target_family = "wasm"))]
fn compiled_image(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, flags: u32, data: &ArchivedProgram) -> Result<Vec<u8>, String> {
    let all = with_coil_runtime(bodies, link, pipeline.memory(), pipeline.strategy_overrides())?;
    let AotInputs { pcs, linked, all_linked, opened, mut entry } = aot_inputs(pipeline, &all, link, data)?;
    // A library's host has the `main`.
    entry.main &= link.emit == Emit::Exe;
    let package = linked_package(&[], None, flags, ARCHIVE_VERSION);
    let image = coil_native::coil_image(&all, &pcs, &linked, all_linked, &opened, &package, &entry).map_err(|e| format!("native code for the program failed ({e})"))?;
    match gap_report(&image.surface, &image.host_calls, &image.refused) {
        Some(gaps) => Err(gaps),
        None => Ok(image.bytes),
    }
}

/// The code of `program`, which has `extern fn`s, for a host application
/// to load (`coil compile`, docs/internals/embedding.md, phase 4); empty,
/// after a note, when the runtime written in Coil cannot run it.
#[cfg(not(target_family = "wasm"))]
pub fn host_code(pipeline: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], program: &ArchivedProgram) -> Vec<u8> {
    let link = LinkInputs { emit: Emit::Lib, target_cpu: common::TargetCpu::Baseline, ..jit::in_process() };
    let (bodies, data) = with_native_start(pipeline, bodies, program);
    let (uses_ffi, _) = compiler::native_mir::ffi_use(&bodies, &program.strings);
    match compiled_image(pipeline, &bodies, &link, if uses_ffi { PACKAGE_FLAG_USES_FFI } else { 0 }, &data) {
        Ok(image) => image,
        Err(e) => {
            eprintln!("note: a host application cannot load this archive: {e}");
            Vec::new()
        }
    }
}

#[cfg(target_family = "wasm")]
pub fn host_code(_: &mut Pipeline, _: &[compiler::native_mir::NativeBody], _: &ArchivedProgram) -> Vec<u8> {
    Vec::new()
}

#[cfg(target_family = "wasm")]
fn runner_image(pipeline: &mut Pipeline, _: &[compiler::native_mir::NativeBody], _: &LinkInputs, _: u32, _: &ArchivedProgram) -> Vec<u8> {
    fail_and_exit(pipeline, ErrorCode::IoError, "`--no-aot` needs a native host".to_string())
}

/// What the grants on the command line let this process open.
pub(crate) fn library_gate(pipeline: &Pipeline) -> machine::DloadGate {
    let mut gate = machine::DloadGate::from_consumer_trusted(&pipeline.dload_native_pins(), pipeline.dload_trusted_stems());
    for stem in pipeline.extra_dload_stems() {
        gate.grant_stem(stem);
    }
    for (stem, path) in pipeline.extra_dload_grants() {
        let _ = gate.grant_file(stem, path);
    }
    gate
}

/// Whether an executable for `target` links the system library an
/// `extern "lib"` block names ([`common::SystemLibrary`]), so the linker
/// binds its functions: the C library always; a Windows system DLL on
/// Windows (the runtime links `kernel32` already); a macOS framework when
/// `cc` links on a Mac ([`framework_link_args`]). Any other is bound when
/// the program starts, from where the system keeps it, and is an error
/// when called on a system without it.
fn links_system_library(target: Target, lib: &str) -> bool {
    use crate::target::Os;
    let named = common::system_library(lib).or_else(|| common::system_library(&machine::dload_request_stem(lib)));
    match named {
        Some(common::SystemLibrary::C) => true,
        Some(common::SystemLibrary::WindowsDll(_)) => target.os == Os::Windows,
        Some(common::SystemLibrary::Framework(_)) => target.os == Os::Macos && target.is_host(),
        None => false,
    }
}

/// `-framework NAME` for each macOS framework an `extern` block names, when
/// the executable links them ([`links_system_library`]).
fn framework_link_args(target: Target, externs: &[(String, String)]) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for (lib, _) in externs {
        if let Some(common::SystemLibrary::Framework(f)) = common::system_library(lib)
            && links_system_library(target, lib)
            && !args.iter().any(|a| a == f)
        {
            args.push("-framework".to_string());
            args.push(f.to_string());
        }
    }
    args
}

/// The body id of an AOT executable's `__start`: past every body's of the
/// program.
#[cfg(not(target_family = "wasm"))]
fn start_id(bodies: &[compiler::native_mir::NativeBody]) -> u32 {
    bodies.iter().filter(|b| !common::is_runtime_body(&b.name)).filter_map(|b| b.entry).map(|l| l.0 + 1).max().unwrap_or(0) + 1
}

/// What an AOT executable is made from: `bodies` with `__start`
/// (`coil_native::start_body`), and `program` as data only, whose `main`
/// is `__start` and whose startup is empty.
#[cfg(not(target_family = "wasm"))]
fn with_native_start(pipeline: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], program: &ArchivedProgram) -> (Vec<compiler::native_mir::NativeBody>, ArchivedProgram) {
    let ids = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    let start = match coil_native::start_body(bodies, &ids, &program.startup, program.main) {
        Ok(b) => b,
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, format!("native start for the package failed ({e})")),
    };
    let id = start_id(bodies);
    let mut all = bodies.to_vec();
    all.push(start);
    let mut data = program.clone();
    data.startup = Vec::new();
    data.main = Some(id);
    // Past every other body: the symbols stay sorted by id.
    data.fn_symbols.push(common::FnDebugSym { name: coil_native::START_NAME.to_string(), body_id: id });
    (all, data)
}

#[cfg(target_family = "wasm")]
fn with_native_start(_: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], program: &ArchivedProgram) -> (Vec<compiler::native_mir::NativeBody>, ArchivedProgram) {
    (bodies.to_vec(), program.clone())
}

/// [`aot_object`], then `cc` with the runtime library ([`find_runtime`],
/// or `COIL_RT_LIB`). Returns the image, how many functions
/// compiled and the runtime used. A host that cannot link one fails the
/// package: the JIT runner is several times larger, so it is packaged only
/// when asked for (`--no-aot`).
#[cfg(not(target_family = "wasm"))]
fn link_aot_executable(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, package: &[u8], program: &ArchivedProgram) -> Option<(Vec<u8>, usize, PathBuf)> {
    let fallback = |why: String| -> Option<(Vec<u8>, usize, PathBuf)> {
        // Static libraries link only into an AOT executable.
        if !link.statics.is_empty() {
            eprintln!("error: {why}; `--link-static` needs the AOT executable");
        } else if !link.target.is_host() {
            eprintln!("error: {why}");
        } else {
            eprintln!("error: {why}; pass `--no-aot` to package the JIT runner instead");
        }
        exit(1);
    };
    if link.runtime == RuntimeKind::Coil {
        let object = match coil_runtime_object(pipeline, bodies, link, package, program) {
            Ok(o) => o,
            // Nothing falls back: not the runtime library, not the JIT runner.
            Err(e) => {
                eprintln!("error: {e}");
                eprintln!("  help: {USE_RUST}");
                exit(1);
            }
        };
        // An Android kit links shared libraries only: an executable (a
        // test, a tool for `adb shell`) links with the NDK's clang in `CC`.
        let android_cc = link.target.os == crate::target::Os::Android && std::env::var_os("CC").is_some_and(|cc| !cc.is_empty());
        let linked = match coil_runtime_kit(link.target) {
            _ if android_cc => link_with_cc(&object.bytes, None, link),
            Ok(None) => link_with_cc(&object.bytes, None, link),
            Ok(Some(kit)) => link_with_lld(&object.bytes, &kit, link),
            Err(e) => Err(e),
        };
        return match linked {
            Ok(exe) => Some((exe, object.compiled.len(), PathBuf::from("coil"))),
            Err(e) => fallback(e),
        };
    }
    let kit = match link.target.is_host() {
        true => None,
        false => match Kit::find(link.target) {
            Ok(kit) => Some(kit),
            Err(e) => return fallback(e),
        },
    };
    let rt = match kit.as_ref().map_or_else(runtime_library, |kit| kit_runtime(kit, link.target)) {
        Ok(p) => p,
        Err(e) => return fallback(e),
    };
    let object = match aot_object(pipeline, bodies, link, package, program) {
        Ok(o) => o,
        Err(e) => return fallback(e),
    };
    if runtime_is_debug_build(&rt) {
        eprintln!(
            "warning: `{}` is a debug build of the runtime: the executable is several times larger and slower (build it with `cargo build --release -p coil-rt`)",
            rt.display()
        );
    }
    let linked = match &kit {
        Some(kit) => link_with_lld(&object.bytes, kit, link),
        None => link_with_cc(&object.bytes, Some(&rt), link),
    };
    match linked {
        Ok(exe) => Some((exe, object.compiled.len(), rt)),
        Err(e) => fallback(e),
    }
}

/// [`aot_object`] with the runtime written in Coil (`--runtime coil`), or
/// why the program cannot have it.
#[cfg(not(target_family = "wasm"))]
fn coil_runtime_object(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, package: &[u8], program: &ArchivedProgram) -> Result<coil_native::AotObject, String> {
    note_unused_hooks(pipeline.strategy_overrides());
    let all = with_coil_runtime(bodies, link, pipeline.memory(), pipeline.strategy_overrides())?;
    let bodies = &all[..];
    let object = aot_object(pipeline, bodies, link, package, program)?;
    if let Some(gaps) = coil_runtime_gaps(bodies, &object) {
        return Err(gaps);
    }
    Ok(object)
}

/// Say which of the strategy's hooks the runtime written in Coil never calls.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn note_unused_hooks(hooks: &[&str]) {
    let none: Vec<String> = hooks.iter().filter(|h| !compiler::macros::RT_HOOKS.iter().any(|(name, _)| h.rsplit("::").next() == Some(name))).map(|h| format!("`{h}`")).collect();
    if !none.is_empty() {
        eprintln!("note: the Coil runtime never calls the strategy's {}: its heap has no old space and gives no pages back", none.join(", "));
    }
}

/// `bodies` with the runtime written in Coil's.
#[cfg(not(target_family = "wasm"))]
/// They run under `memory` and call its strategy's `hooks`.
pub(crate) fn with_coil_runtime(bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, memory: common::MemoryStrategy, hooks: &[&str]) -> Result<Vec<compiler::native_mir::NativeBody>, String> {
    let mut all = bodies.to_vec();
    // Past the program's labels, and its start's id ([`start_id`]).
    all.extend(coil_runtime::bodies(link.target, start_id(bodies) + 1, memory, hooks, link.emit != Emit::Exe)?);
    Ok(all)
}

/// Why `target` has no kit.
fn only_on_its_host(target: Target) -> String {
    let instead = match target.os {
        crate::target::Os::Windows => "x86_64-pc-windows-gnu",
        _ => "the musl target of the same architecture (a static executable for any Linux)",
    };
    format!("`{target}` builds only on a `{target}` host (its libraries are that system's own); from here use {instead}")
}

/// Why `coil package` cannot make what `emit` asks for iOS, if it cannot:
/// an app links its code in Xcode, which signs it, and may not make
/// executable memory, so it takes a static library of AOT code on the
/// runtime written in Coil.
fn ios_refusal(emit: Emit, aot: bool, runtime: RuntimeKind) -> Option<String> {
    if !aot {
        return Some("an iOS app may not make executable memory, so `--no-aot` and `--runner` (the JIT) cannot be used for iOS; use `--emit lib`".to_string());
    }
    if !matches!(emit, Emit::Lib | Emit::Obj) {
        return Some(
            "an iOS app is linked and signed in Xcode: use `--emit lib` (`aarch64-apple-ios` for devices, `aarch64-apple-ios-sim` for the simulator) and add the library and its header to the Xcode project".to_string(),
        );
    }
    if runtime != RuntimeKind::Coil {
        return Some("iOS builds link the runtime written in Coil; `--runtime rust` cannot be used for iOS".to_string());
    }
    None
}

/// Why `coil package` cannot make what `emit` asks for a target described
/// in a file, if it cannot: it writes objects and static libraries, which
/// the platform's own tools link.
fn custom_refusal(custom: &crate::target::Custom, emit: Emit, aot: bool) -> Option<String> {
    let file = custom.path.display();
    if !aot {
        return Some(format!("`{file}` describes a target coil builds native code for: `--no-aot` and `--runner` cannot be used with it"));
    }
    if !matches!(emit, Emit::Lib | Emit::Obj) {
        return Some(format!("`{file}` has `link = \"none\"`: use `--emit obj` or `--emit lib`, and link with the platform's own tools"));
    }
    None
}

/// What links an object that holds its runtime for `target`: the target's
/// kit without the Rust runtime in it, or a C compiler (`None`: the host's
/// `cc`, or the one `CC` names for a target with no kit here).
#[cfg(not(target_family = "wasm"))]
fn coil_runtime_kit(target: Target) -> Result<Option<Kit>, String> {
    if target.is_host() {
        return Ok(None);
    }
    let kit = match target.cross.is_some() {
        true => Kit::find(target),
        false => Err(only_on_its_host(target)),
    };
    match kit {
        Ok(mut kit) => {
            kit.libs.retain(|l| !is_runtime_lib(l, target));
            Ok(Some(kit))
        }
        Err(_) if std::env::var_os("CC").is_some_and(|cc| !cc.is_empty()) => Ok(None),
        Err(e) => Err(format!("{e}; or set `CC` to a C compiler for that target")),
    }
}

/// Whether a kit's library `name` is the Rust runtime.
#[cfg(not(target_family = "wasm"))]
fn is_runtime_lib(name: &str, target: Target) -> bool {
    Path::new(name).file_name().is_some_and(|f| f == target.runtime_lib())
}

/// `--runtime coil`: what the object still needs from the Rust runtime,
/// as the error that stops the package (`None`: nothing). Nothing falls
/// back to Rust: a body left to the interpreter needs it too.
#[cfg(not(target_family = "wasm"))]
fn coil_runtime_gaps(bodies: &[compiler::native_mir::NativeBody], object: &coil_native::AotObject) -> Option<String> {
    let names: Vec<&str> = bodies.iter().map(|b| b.name.as_str()).collect();
    let surface = match coil_native::runtime_surface::runtime_imports(&object.bytes, &names) {
        Ok(s) => s,
        Err(e) => return Some(e),
    };
    gap_report(&surface, &object.host_calls, &object.refused)
}

/// The error that stops a program on the runtime written in Coil, from the
/// runtime symbols its code names with no Coil body (`surface`), the host
/// natives it calls (`host_calls`, the ones with no body count) and the
/// bodies native code refused. `None`: nothing stops it.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn gap_report(surface: &coil_native::runtime_surface::Surface, host_calls: &[(u16, String)], refused: &[(String, String)]) -> Option<String> {
    let names_of: std::collections::HashMap<usize, &str> = common::host_native_ids().map(|(n, id)| (id, n)).collect();
    let hosts: Vec<(&str, &str)> = host_calls
        .iter()
        .filter_map(|(id, body)| {
            let name = names_of.get(&usize::from(*id)).copied().unwrap_or("?");
            common::runtime_host_entry(name).is_none().then_some((name, body.as_str()))
        })
        .collect();
    if surface.is_empty() && refused.is_empty() && hosts.is_empty() {
        return None;
    }
    let mut why = format!(
        "the program needs {} runtime entries and {} host natives the Coil runtime does not have",
        surface.len(),
        hosts.len()
    );
    if !refused.is_empty() {
        why += &format!(" and {} functions have no native code", refused.len());
    }
    why += ":\n";
    why += &coil_native::runtime_surface::report(surface, 4);
    for (name, body) in &hosts {
        why += &format!("  host native `{name}` (in {body})\n");
    }
    for (name, reason) in refused {
        why += &format!("  {name}: {reason}\n");
    }
    Some(why.trim_end().to_string())
}

#[cfg(target_family = "wasm")]
fn link_aot_executable(_: &Pipeline, _: &[compiler::native_mir::NativeBody], _: &LinkInputs, _: &[u8], _: &ArchivedProgram) -> Option<(Vec<u8>, usize, PathBuf)> {
    None
}

/// `--emit obj` and `--emit lib`: write what the caller's own link takes,
/// and say how to link it.
#[cfg(not(target_family = "wasm"))]
fn write_linkable(pipeline: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, package: &[u8], program: &ArchivedProgram, output: &str) {
    // The object holds its runtime: no library, no kit.
    let own_runtime = link.runtime == RuntimeKind::Coil;
    let object = match own_runtime {
        true => coil_runtime_object(pipeline, bodies, link, package, program),
        false => aot_object(pipeline, bodies, link, package, program),
    };
    let object = match object {
        Ok(o) => o,
        Err(e) if own_runtime => fail_and_exit(pipeline, ErrorCode::IoError, format!("{e}\n  help: {USE_RUST}")),
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
    };
    // Another target's object needs no kit to be written, only to be
    // linked: without one, say where it comes from.
    let mut kit_missing = None;
    let ios = link.target.os == crate::target::Os::Ios;
    let custom = link.target.custom.is_some();
    let kit = match (own_runtime, link.target.is_host()) {
        // Xcode, or the platform's own tools, link it.
        (true, _) if ios || custom => Ok(None),
        (true, _) => coil_runtime_kit(link.target),
        (false, true) => Ok(None),
        (false, false) => Kit::find(link.target).map(Some),
    };
    let kit = match kit {
        Ok(kit) => kit,
        // A library of the Rust runtime takes it from the kit.
        Err(e) if own_runtime || link.emit == Emit::Obj => {
            kit_missing = Some(e);
            None
        }
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
    };
    let rt = match (&kit, &kit_missing) {
        _ if own_runtime => Ok(None),
        (_, Some(_)) => Ok(None),
        (Some(kit), None) => kit_runtime(kit, link.target).map(Some),
        (None, None) => runtime_library().map(Some),
    };
    let rt = match rt {
        Ok(p) => p,
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
    };
    let bytes = match link.emit {
        Emit::Lib => static_library(&object.bytes, rt.as_deref(), link.target),
        Emit::Shared => match &kit_missing {
            // A shared library is linked here: it needs the kit, or `CC`.
            Some(why) => Err(why.clone()),
            None => {
                let name = Path::new(output).file_name().and_then(|n| n.to_str()).unwrap_or("libcoil.so");
                shared_library(&object.bytes, kit.as_ref(), link, name, &shared_exports(&pipeline.exports(), program.main.is_some()))
            }
        },
        _ => Ok(object.bytes),
    };
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
    };
    if let Err(e) = fs::write(output, &bytes) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write `{output}`: {e}"));
    }
    let header = header_path(Path::new(output));
    let exports = pipeline.exports();
    let structs = pipeline.archived_struct_layouts();
    if let Err(e) = fs::write(&header, c_header(&header, &exports, &structs)) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write `{}`: {e}", header.display()));
    }
    // The runtime written in Coil reaches a system it has no layer of its
    // own for through the functions this header declares.
    let platform = own_runtime && link.target.os == crate::target::Os::Other;
    let platform_header = header.with_file_name("coil_platform.h");
    if platform && let Err(e) = fs::write(&platform_header, PLATFORM_HEADER) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write `{}`: {e}", platform_header.display()));
    }
    if let Err(e) = pipeline.finish_reporting() {
        pipeline.emit_spanless_warning(ErrorCode::IoError, format!("failed to flush diagnostics: {e}"));
        let _ = pipeline.finish_reporting();
    }
    eprintln!(
        "wrote `{output}` for {} ({} bytes; native code for {} functions)",
        link.target.triple,
        bytes.len(),
        object.compiled.len()
    );
    if link.emit == Emit::Shared {
        return;
    }
    if ios {
        eprintln!(
            "note: add `{output}` and `{}` to the Xcode project (Link Binary With Libraries), or pack the device and simulator libraries with `xcodebuild -create-xcframework -library LIB -headers DIR ...`",
            header.display()
        );
        return;
    }
    if custom && kit_missing.is_none() && (own_runtime || link.emit == Emit::Lib) {
        eprintln!("note: link `{output}` and `{}` with the platform's own tools", header.display());
        if platform {
            eprintln!("note: the runtime calls the functions `{}` declares: link an implementation of them for the platform with it", platform_header.display());
        }
        return;
    }
    if let Some(why) = kit_missing {
        eprintln!("note: to link it, install the target's kit: {why}");
        return;
    }
    if let Some(kit) = &kit {
        // The kit's own runtime comes in with its libraries; a library
        // already holds it.
        let mut kit = kit.clone();
        if link.emit == Emit::Lib {
            kit.libs.retain(|l| !is_runtime_lib(l, link.target));
        }
        let objects: Vec<PathBuf> = std::iter::once(PathBuf::from(output)).chain(link.statics.iter().map(|s| s.path.clone())).chain(link.shared.iter().map(|s| s.path.clone())).collect();
        let lld = crate::target::find_lld().map_or_else(|_| "ld.lld".to_string(), |p| p.display().to_string());
        let args = crate::target::lld_args(link.target, &kit, &objects, Path::new(&format!("app{}", link.target.exe_suffix())), crate::target::LldOutput::Exe, None, &[]);
        eprintln!("link it with: {lld} {}", args.join(" "));
        return;
    }
    let statics: Vec<String> = link.statics.iter().map(|s| s.path.display().to_string()).collect();
    let runtime = rt.filter(|_| link.emit != Emit::Lib).map(|rt| rt.display().to_string()).into_iter().collect();
    let files: Vec<PathBuf> = link.shared.iter().map(|s| s.path.clone()).collect();
    let shared = shared_cc_args(link.target, &link.shared, &files);
    let line = [vec!["cc".to_string(), output.to_string()], statics, shared, runtime, vec!["-o".to_string(), "app".to_string()], link.target.cc_system_libs().iter().map(|l| (*l).to_string()).collect()].concat();
    eprintln!("link it with: {}", line.join(" "));
}

/// What a shared library (`--emit shared`) exports: the program's `extern
/// fn`s, the embedding API, and `main` when the program has one. Every
/// other symbol, the runtime's included, stays inside it.
#[cfg(not(target_family = "wasm"))]
fn shared_exports(exports: &[common::ExportedFn], main: bool) -> Vec<String> {
    let mut names: Vec<String> = exports.iter().map(|x| x.symbol.clone()).collect();
    names.push("coil_runtime_new".to_string());
    names.extend(common::RUNTIME_EMBED_ENTRIES.iter().map(|&(symbol, _, _)| symbol.to_string()));
    if main {
        names.push("main".to_string());
    }
    names
}

/// An ELF version script that exports `names` and hides the rest.
#[cfg(not(target_family = "wasm"))]
fn version_script(names: &[String]) -> String {
    let mut out = String::from("{\n  global:\n");
    for n in names {
        out.push_str(&format!("    {n};\n"));
    }
    out.push_str("  local:\n    *;\n};\n");
    out
}

/// Link `object`, which holds its runtime, into the shared library `name`
/// exporting `exported`: with the target's kit and lld, or with `cc` (the
/// host's, or `CC`).
#[cfg(not(target_family = "wasm"))]
fn shared_library(object: &[u8], kit: Option<&Kit>, link: &LinkInputs, name: &str, exported: &[String]) -> Result<Vec<u8>, String> {
    let dir = link_dir()?;
    let obj = dir.join("program.o");
    let script = dir.join("exports.map");
    let lib = dir.join(name);
    let out = (|| {
        fs::write(&obj, object).map_err(|e| format!("cannot write `{}`: {e}", obj.display()))?;
        fs::write(&script, version_script(exported)).map_err(|e| format!("cannot write `{}`: {e}", script.display()))?;
        let strip = match link.strip {
            StripSymbols::None => None,
            StripSymbols::Debug => Some(false),
            StripSymbols::All => Some(true),
        };
        let run = match kit {
            Some(kit) => {
                let lld = crate::target::find_lld()?;
                let objects: Vec<PathBuf> = std::iter::once(obj.clone()).chain(link.statics.iter().map(|s| s.path.clone())).chain(link.shared.iter().map(|s| s.path.clone())).collect();
                let output = crate::target::LldOutput::Shared { soname: name, version_script: &script };
                let args = crate::target::lld_args(link.target, kit, &objects, &lib, output, strip, &link.args);
                let run = std::process::Command::new(&lld).args(&args).output().map_err(|e| format!("cannot run `{}` to link ({e})", lld.display()))?;
                (lld.display().to_string(), run)
            }
            None => {
                let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
                let shared = shared_cc_args(link.target, &link.shared, &[]);
                let cc_run = |linker: &[&str]| {
                    std::process::Command::new(&cc)
                        .arg("-shared")
                        .arg(&obj)
                        .args(link.statics.iter().map(|s| &s.path))
                        .args(&shared)
                        .arg("-o")
                        .arg(&lib)
                        .arg(format!("-Wl,-soname,{name}"))
                        .arg(format!("-Wl,--version-script={}", script.display()))
                        .args(linker)
                        .args(&link.args)
                        .args(link.target.cc_system_libs())
                        .args(link.strip.cc_args())
                        .output()
                        .map_err(|e| format!("cannot run `{}` to link ({e})", cc.to_string_lossy()))
                };
                let lld = link.target.cc_tries_lld() && !link.args.iter().any(|a| a.contains("-fuse-ld"));
                let run = match lld.then(|| cc_run(&["-fuse-ld=lld"])) {
                    Some(Ok(run)) if run.status.success() => run,
                    _ => cc_run(&[])?,
                };
                (cc.to_string_lossy().into_owned(), run)
            }
        };
        let (linker, run) = run;
        if !run.status.success() {
            let err = String::from_utf8_lossy(&run.stderr);
            let shown: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).take(8).collect();
            return Err(format!("linking `{name}` with `{linker}` failed:\n{}", if shown.is_empty() { "no output".to_string() } else { shown.join("\n") }));
        }
        fs::read(&lib).map_err(|e| format!("cannot read `{}`: {e}", lib.display()))
    })();
    let _ = fs::remove_dir_all(&dir);
    out
}

/// What the runtime written in Coil needs from a system it has no layer of
/// its own for (`target::family() == "platform"`).
#[cfg(not(target_family = "wasm"))]
const PLATFORM_HEADER: &str = include_str!("coil_platform.h");

/// Where `--emit` writes the header for `output`: beside it, named after it
/// without the extension or a static library's `lib` prefix (`libgame.a`
/// and `game.o` both get `game.h`).
#[cfg(not(target_family = "wasm"))]
fn header_path(output: &Path) -> PathBuf {
    let stem = output.file_stem().and_then(|s| s.to_str()).unwrap_or("coil");
    let stem = stem.strip_prefix("lib").filter(|s| !s.is_empty()).unwrap_or(stem);
    output.with_file_name(format!("{stem}.h"))
}

/// The C header `--emit` writes beside its output: the runtime's embedding
/// API and a prototype per `extern fn` (docs/internals/embedding.md).
#[cfg(not(target_family = "wasm"))]
fn c_header(path: &Path, exports: &[common::ExportedFn], structs: &[common::CStructLayout]) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("coil");
    let guard: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    let mut out = format!(
        "/* Generated by `coil package --emit`: the Coil program's C API. */\n\
         #ifndef COIL_{guard}_H\n#define COIL_{guard}_H\n\n\
         #include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n\
         #ifdef __cplusplus\nextern \"C\" {{\n#endif\n\n\
         /* A runtime: the program's statics, heap and handles. A process may\n\
          * start several. coil_runtime_new runs the program's startup and\n\
          * attaches the runtime to the calling thread; an extern fn runs on\n\
          * the runtime attached to the thread that calls it. */\n\
         typedef struct coil_runtime coil_runtime;\n\
         coil_runtime *coil_runtime_new(void);\n\
         void coil_runtime_free(coil_runtime *rt);\n\
         int coil_runtime_panicked(const coil_runtime *rt);\n\
         void coil_runtime_clear_panic(coil_runtime *rt);\n\
         void coil_runtime_set_heap_limit(coil_runtime *rt, uint64_t bytes);\n\
         void coil_thread_attach(coil_runtime *rt);\n\
         void coil_thread_detach(void);\n\
         const char *coil_last_error(void);\n\n\
         /* A runtime's numbers (coil_runtime_stats). */\n\
         typedef struct coil_stats {{\n\
             uint64_t heap_bytes;    /* bytes of live objects */\n\
             uint64_t heap_limit;    /* 0: none */\n\
             uint64_t live_objects;\n\
             uint64_t collections;   /* cycle collections run */\n\
             uint64_t handles;       /* handles the host holds */\n\
         }} coil_stats;\n\
         void coil_runtime_stats(const coil_runtime *rt, coil_stats *out);\n\
         /* Collect cycles now (between frames); 0 while a call runs. */\n\
         int coil_runtime_collect(coil_runtime *rt);\n\
         /* 0: only coil_runtime_collect runs the cycle collector. */\n\
         void coil_runtime_set_auto_collect(coil_runtime *rt, int on);\n\
         /* Before first use. Thread-safe, non-reentrant, 8-byte alignment.\n\
          * A failed resize returns NULL and leaves the old bytes live. */\n\
         int coil_set_buffer_allocator(void *(*alloc)(size_t, void *),\n\
                                       void *(*resize)(void *, size_t, size_t, void *),\n\
                                       void (*free_bytes)(void *, size_t, void *), void *user);\n\
         /* Heap chunks from the host's allocator; before the first runtime. */\n\
         int coil_set_chunk_allocator(void *(*map)(size_t len, void *user),\n\
                                      void (*unmap)(void *ptr, size_t len, void *user), void *user);\n\
         /* Runtime threads from the host: start runs entry(arg) on a new\n\
          * thread and returns 0. Before the first runtime. */\n\
         int coil_set_thread_starter(int (*start)(void (*entry)(void *), void *arg, const char *name,\n\
                                                  size_t stack, void *user), void *user);\n\
         /* Worker threads per runtime, 0 for none. Before the first runtime. */\n\
         int coil_set_worker_threads(unsigned n);\n\n\
         /* Signals the host owns: coil_signal_forward(sig) before Coil code\n\
          * registers a handler for sig, then coil_signal_deliver(sig) from the\n\
          * host's handler (async-signal-safe; 1 if a Coil handler runs). A\n\
          * handler's stop unwinds the Coil calls but never ends the process:\n\
          * coil_signal_stop_status() is -1, or the exit status it asked for. */\n\
         int coil_signal_forward(int sig);\n\
         int coil_signal_deliver(int sig);\n\
         int coil_signal_stop_status(void);\n\n\
         /* A Coil object an extern fn returned: the host holds it until it\n\
          * releases the handle (any thread may). 0 is no handle. */\n\
         typedef uint64_t coil_handle;\n\
         int coil_handle_release(coil_handle h);\n\n\
         /* The extern fn of that name (in rt, or in the runtime attached to\n\
          * this thread), or NULL: cast it to its type. */\n\
         const void *coil_runtime_lookup(const coil_runtime *rt, const char *name);\n\
         const void *coil_export_lookup(const char *name);\n\n\
         /* Defined by libcoil_load (a host that loads the program as a\n\
          * .ccoil on the JIT) rather than this library. */\n\
         #ifdef COIL_LOAD\n\
         coil_runtime *coil_runtime_load(const char *path);\n\
         int coil_runtime_reload(coil_runtime *rt, const char *path);\n\
         #endif\n"
    );
    let name = |id: u32| structs.get(id as usize).map_or_else(|| format!("coil_struct_{id}"), |l| l.name.clone());
    if !structs.is_empty() {
        out.push_str("\n/* The program's extern structs, laid out as C lays them out. */\n");
    }
    for l in structs {
        out.push_str(&format!("typedef struct {0} {{\n", l.name));
        for (field, enc) in &l.fields {
            out.push_str(&format!("    {};\n", c_field_decl(*enc, field, &name)));
        }
        out.push_str(&format!("}} {0};\n", l.name));
    }
    if !exports.is_empty() {
        out.push_str("\n/* The program's extern fns. A struct result is written through the\n * last parameter, `out`. */\n");
    }
    for x in exports {
        let mut params: Vec<String> = x.sig.params.iter().map(|t| t.c_type(name)).collect();
        let ret = match x.sig.ret {
            common::ExportType::Struct(id) => {
                params.push(format!("{} *out", name(id)));
                "void".to_string()
            }
            t => t.c_type(name),
        };
        let params = if params.is_empty() { "void".to_string() } else { params.join(", ") };
        out.push_str(&format!("{ret} {}({params});\n", x.symbol));
    }
    out.push_str(&format!("\n#ifdef __cplusplus\n}}\n#endif\n\n#endif /* COIL_{guard}_H */\n"));
    out
}

/// The C declaration of extern struct field `field`, of encoded FFI tag
/// `enc` (an array field is `elem field[len]`).
#[cfg(not(target_family = "wasm"))]
fn c_field_decl(enc: u32, field: &str, struct_name: &impl Fn(u32) -> String) -> String {
    let (t, aux) = common::decode_tag_operand(enc);
    if t == common::tag::ARRAY {
        let (elem, len) = common::decode_array_aux(aux);
        return format!("{} {field}[{len}]", c_field_type(elem, 0, struct_name));
    }
    format!("{} {field}", c_field_type(t, aux, struct_name))
}

/// The C type of a field of FFI tag `t` (`aux`: a struct's layout id).
#[cfg(not(target_family = "wasm"))]
fn c_field_type(t: u32, aux: u32, struct_name: &impl Fn(u32) -> String) -> String {
    use common::tag;
    match t {
        tag::BOOL => "bool".into(),
        tag::INT8 => "int8_t".into(),
        tag::UINT8 => "uint8_t".into(),
        tag::INT16 => "int16_t".into(),
        tag::UINT16 => "uint16_t".into(),
        tag::INT32 => "int32_t".into(),
        tag::UINT32 => "uint32_t".into(),
        tag::UINT64 => "uint64_t".into(),
        tag::FLOAT => "double".into(),
        tag::FLOAT32 => "float".into(),
        tag::PTR | tag::CALLBACK => "void *".into(),
        tag::STRING => "const char *".into(),
        tag::STRUCT => struct_name(aux),
        _ => "int64_t".into(),
    }
}

#[cfg(target_family = "wasm")]
fn write_linkable(pipeline: &mut Pipeline, _: &[compiler::native_mir::NativeBody], _: &LinkInputs, _: &[u8], _: &ArchivedProgram, _: &str) {
    fail_and_exit(pipeline, ErrorCode::IoError, "`--emit` needs a native host".to_string())
}

/// How a package's executable is made.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkInputs {
    /// Link native code for the program (an AOT executable); `false` with
    /// `--no-aot` or `--runner` (the runner maps the program's code), and
    /// for a program this process runs.
    pub aot: bool,
    /// `--no-aot` itself: for `--target wasm32-wasip1`, a package with no
    /// compiled code (every body on the interpreter).
    pub no_aot: bool,
    /// The runtime the package runs on (`--runtime`).
    pub runtime: RuntimeKind,
    /// `--target wasm32-wasip1 --runtime coil`: a module of compiled code on
    /// the runtime written in Coil, not the wasm runner.
    pub wasm_coil: bool,
    /// What to write (`--emit`).
    pub emit: Emit,
    /// Static libraries for `extern` blocks (`--link-static`).
    pub statics: Vec<StaticLink>,
    /// Shared libraries for `extern` blocks, linked by name (`--ffi-native`
    /// rows an `extern` block's library names; see [`shared_links`]).
    pub shared: Vec<SharedLink>,
    /// Extra linker arguments, after the libraries (`--link-arg`).
    pub args: Vec<String>,
    /// What the linker strips from the executable (`--strip-symbols`).
    pub strip: StripSymbols,
    /// The CPUs the native code runs on (`--target-cpu`).
    pub target_cpu: common::TargetCpu,
    /// What the package is for (`--target`): the host, or a target linked
    /// with its kit.
    pub target: Target,
}

/// The runtime an AOT executable links (`--runtime`,
/// docs/internals/coil-runtime-aot.md).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RuntimeKind {
    /// The runtime written in Coil, with no Rust code linked. A program that
    /// needs something it does not have fails to package.
    #[default]
    Coil,
    /// The runtime library (`libcoil.a`).
    Rust,
}

/// What a program the runtime written in Coil cannot run is told.
#[cfg(not(target_family = "wasm"))]
const USE_RUST: &str = "pass `--runtime rust` to link the Rust runtime instead";

/// What `coil package` writes (`--emit`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Emit {
    /// An executable.
    #[default]
    Exe,
    /// A relocatable object holding the program, to link with the runtime.
    Obj,
    /// A static library holding the program and the runtime.
    Lib,
    /// A shared library (`lib<name>.so`) holding the program and the
    /// runtime, exporting the program's `extern fn`s and the embedding API
    /// (Linux and Android; what an Android app loads).
    Shared,
}

/// What `coil package` strips from an AOT executable (`--strip-symbols`):
/// the runtime's DWARF and symbol table. Coil's own backtraces come from
/// the program's line table (`-g`), not from these.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum StripSymbols {
    /// Keep everything (for a native debugger or profiler).
    None,
    /// Drop debug info, keep the symbol table (named frames in `perf`).
    #[default]
    Debug,
    /// Drop debug info and the symbol table: the smallest executable.
    All,
}

#[cfg(not(target_family = "wasm"))]
impl StripSymbols {
    /// The `cc` arguments that strip this much.
    fn cc_args(self) -> &'static [&'static str] {
        match (self, cfg!(target_os = "macos")) {
            (StripSymbols::None, _) => &[],
            (StripSymbols::Debug, false) => &["-Wl,--strip-debug"],
            (StripSymbols::Debug, true) => &["-Wl,-S"],
            (StripSymbols::All, false) => &["-s"],
            (StripSymbols::All, true) => &["-Wl,-S", "-Wl,-x"],
        }
    }
}

/// What `rustc` names `coil-rt`'s static library (`[lib] name = "coil"`)
/// for this target: Windows has two, and the GNU one, which releases build,
/// is named as on Unix.
#[cfg(not(target_family = "wasm"))]
pub const RUNTIME_LIB: &str = if cfg!(target_env = "msvc") { "coil.lib" } else { "libcoil.a" };

/// The runtime library's name before it was renamed to [`RUNTIME_LIB`]: a
/// copy beside an older install is still used, after the embedded one.
#[cfg(not(target_family = "wasm"))]
const LEGACY_RUNTIME_LIB: &str = if cfg!(target_env = "msvc") { "coil_rt.lib" } else { "libcoil_rt.a" };

/// The runtime `coil package` links with: `COIL_RT_LIB`, else
/// [`find_runtime`] for this binary.
#[cfg(not(target_family = "wasm"))]
fn runtime_library() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("COIL_RT_LIB") {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve current executable: {e}"))?;
    let exe = fs::canonicalize(&exe).map(plain_path).unwrap_or(exe);
    let cache = compiler::comptime_cache::user_cache_root().map(|c| c.join("runtime"));
    find_runtime(&exe, cache.as_deref())
}

/// `path` without the `\\?\` verbatim prefix `fs::canonicalize` gives a
/// drive path on Windows: the runtime path goes to `cc`, and GNU ld and
/// lld behind MinGW gcc cannot open a verbatim path (#3250). Other paths
/// (a `\\?\UNC\` share among them) are returned as they are.
#[cfg(not(target_family = "wasm"))]
fn plain_path(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else { return path };
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() >= 3 && rest.as_bytes()[0].is_ascii_alphabetic() && &rest[1..3] == r":\" => PathBuf::from(rest),
        _ => path,
    }
}

/// The runtime for the `coil` at `exe`: [`RUNTIME_LIB`] beside it (what a
/// release archive ships), else the copy embedded in it (written to `cache`
/// on first use), else [`LEGACY_RUNTIME_LIB`] beside it. The legacy name
/// comes after the embedded copy, so a stale file a newer `coil` was
/// installed over does not shadow the runtime it carries.
#[cfg(not(target_family = "wasm"))]
pub fn find_runtime(exe: &Path, cache: Option<&Path>) -> Result<PathBuf, String> {
    let beside = exe.with_file_name(RUNTIME_LIB);
    if beside.is_file() {
        return Ok(beside);
    }
    if let Some(cache) = cache
        && let Some(lib) = embedded_runtime(exe, cache)?
    {
        return Ok(lib);
    }
    let legacy = exe.with_file_name(LEGACY_RUNTIME_LIB);
    if legacy.is_file() {
        return Ok(legacy);
    }
    Err(format!(
        "the native runtime `{}` is not installed (a coil release ships it beside `coil`; set COIL_RT_LIB to use another)",
        beside.display()
    ))
}

/// Whether the runtime library at `rt` is a debug build: it carries
/// `PROFILE_MARK` (in `coil-rt`) with `debug`.
#[cfg(not(target_family = "wasm"))]
fn runtime_is_debug_build(rt: &Path) -> bool {
    const MARK: &[u8] = b"coil-rt profile: debug;";
    fs::read(rt).is_ok_and(|lib| lib.windows(MARK.len()).any(|w| w == MARK))
}

/// The trailer `scripts/embed_runtime.py` appends to `coil` after the
/// runtime library: its length (u64 LE), then this magic.
#[cfg(not(target_family = "wasm"))]
pub const RUNTIME_MAGIC: &[u8; 8] = b"COILRT\x00\x01";

/// The runtime library embedded at the end of `exe` (see
/// [`RUNTIME_MAGIC`]), written once to `cache/<sha256 prefix>/` and reused
/// from there; `None` when `exe` carries none.
#[cfg(not(target_family = "wasm"))]
pub fn embedded_runtime(exe: &Path, cache: &Path) -> Result<Option<PathBuf>, String> {
    use std::io::{Seek, SeekFrom};
    let read_err = |e: std::io::Error| format!("cannot read `{}`: {e}", exe.display());
    let mut f = fs::File::open(exe).map_err(read_err)?;
    let size = f.metadata().map_err(read_err)?.len();
    if size < 16 {
        return Ok(None);
    }
    let mut tail = [0u8; 16];
    f.seek(SeekFrom::End(-16)).map_err(read_err)?;
    f.read_exact(&mut tail).map_err(read_err)?;
    if &tail[8..] != RUNTIME_MAGIC {
        return Ok(None);
    }
    let len = u64::from_le_bytes(tail[..8].try_into().expect("8 bytes"));
    if len > size - 16 {
        return Err(format!("`{}`: the embedded runtime is truncated", exe.display()));
    }
    let mut lib = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(size - 16 - len)).map_err(read_err)?;
    f.read_exact(&mut lib).map_err(read_err)?;
    let digest = Sha256::digest(&lib);
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let dir = cache.join(hex);
    let path = dir.join(RUNTIME_LIB);
    if fs::metadata(&path).is_ok_and(|m| m.len() == len) {
        return Ok(Some(path));
    }
    let write_err = |e: std::io::Error| format!("cannot write the runtime to `{}`: {e}", dir.display());
    fs::create_dir_all(&dir).map_err(write_err)?;
    // Another `coil package` may be writing the same file: write aside,
    // then rename over.
    let tmp = dir.join(format!(".tmp-{}", std::process::id()));
    fs::write(&tmp, &lib).map_err(write_err)?;
    fs::rename(&tmp, &path).map_err(write_err)?;
    Ok(Some(path))
}

/// The runtime in `kit` for `target` (the kit lists it among its
/// libraries).
#[cfg(not(target_family = "wasm"))]
fn kit_runtime(kit: &Kit, target: Target) -> Result<PathBuf, String> {
    kit.runtime(target).ok_or_else(|| format!("the kit in `{}` lists no `{}` among its libs", kit.dir.display(), target.runtime_lib()))
}

/// A new directory for one link's files.
#[cfg(not(target_family = "wasm"))]
fn link_dir() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!("coil-aot-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
    Ok(dir)
}

/// Added to GNU ld's own script: the bitcode sections of its inputs go.
#[cfg(not(target_family = "wasm"))]
const NO_BITCODE: &str = "SECTIONS { /DISCARD/ : { *(.llvmbc) *(.llvmcmd) } } INSERT BEFORE .text;\n";

/// Whether a Windows executable has a section of LLVM bitcode.
#[cfg(not(target_family = "wasm"))]
fn keeps_bitcode(pe: &[u8]) -> bool {
    let word = |at: usize, n: usize| Some(pe.get(at..at + n)?.iter().rev().fold(0usize, |v, &b| v << 8 | usize::from(b)));
    let sections = || {
        let head = word(0x3c, 4)?;
        let (count, optional) = (word(head + 6, 2)?, word(head + 20, 2)?);
        pe.get(head + 24 + optional..)?.get(..count * 40)
    };
    sections().is_some_and(|table| table.chunks(40).any(|s| s.starts_with(b".llvmbc\0")))
}

/// `cc OBJECT STATIC-LIBS RUNTIME -o EXE LINK-ARGS` with the system
/// libraries the runtime needs. `rt`: `None` on the runtime written in
/// Coil, which the object holds.
#[cfg(not(target_family = "wasm"))]
fn link_with_cc(object: &[u8], rt: Option<&Path>, link: &LinkInputs) -> Result<Vec<u8>, String> {
    let dir = link_dir()?;
    let obj = dir.join("program.o");
    // Named as the linker names it: gcc for Windows adds `.exe` to any other.
    let exe = dir.join(format!("program{}", link.target.exe_suffix()));
    let out = (|| {
        fs::write(&obj, object).map_err(|e| format!("cannot write `{}`: {e}", obj.display()))?;
        let shared = shared_cc_args(link.target, &link.shared, &macos_stubs(link.target, &link.shared, &dir)?);
        let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let cc_run = |linker: &[&str]| {
            std::process::Command::new(&cc)
                .arg(&obj)
                .args(link.statics.iter().map(|s| &s.path))
                .args(&shared)
                .args(rt)
                .arg("-o")
                .arg(&exe)
                .args(linker)
                .args(&link.args)
                .args(link.target.cc_system_libs())
                .args(link.strip.cc_args())
                .output()
                .map_err(|e| format!("cannot run `{}` to link ({e})", cc.to_string_lossy()))
        };
        // lld where `cc` can use it, else the default linker. On Linux a
        // smaller executable (about 40 KB). On windows-gnu it is what drops
        // unreached code at all: GNU ld keeps every `.pdata` entry, and each
        // names a function, so it keeps every function of the runtime (with
        // a runtime built a section per function, `scripts/build_runtime.sh`).
        let lld = link.target.cc_tries_lld() && !link.args.iter().any(|a| a.contains("-fuse-ld"));
        let run = match lld.then(|| cc_run(&["-fuse-ld=lld"])) {
            Some(Ok(run)) if run.status.success() => run,
            _ => cc_run(&[])?,
        };
        // gcc may take GNU ld when it was asked for an lld it does not
        // find, and that keeps the bitcode a Rust static library carries in
        // a section below the image, which Windows does not load.
        let run = if run.status.success() && link.target.os == crate::target::Os::Windows && fs::read(&exe).is_ok_and(|pe| keeps_bitcode(&pe)) {
            let script = dir.join("no-bitcode.ld");
            fs::write(&script, NO_BITCODE).map_err(|e| format!("cannot write `{}`: {e}", script.display()))?;
            cc_run(&[&format!("-Wl,-T,{}", script.display())])?
        } else {
            run
        };
        if !run.status.success() {
            let err = String::from_utf8_lossy(&run.stderr);
            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output");
            return Err(format!("linking with `{}` failed: {first}", cc.to_string_lossy()));
        }
        fs::read(&exe).map_err(|e| format!("cannot read `{}`: {e}", exe.display()))
    })();
    let _ = fs::remove_dir_all(&dir);
    out
}

/// Link `object` for `link.target` with `kit` and lld
/// ([`crate::target::lld_args`]): no C compiler, the kit's startup files
/// and libraries.
#[cfg(not(target_family = "wasm"))]
fn link_with_lld(object: &[u8], kit: &Kit, link: &LinkInputs) -> Result<Vec<u8>, String> {
    if link.target.os == crate::target::Os::Android {
        return Err(format!(
            "an Android app loads a shared library, and the kit links no executable: pass `--emit shared` (or set `CC` to the NDK's clang for `{}` to link an executable)",
            link.target.triple
        ));
    }
    let lld = crate::target::find_lld()?;
    let dir = link_dir()?;
    let obj = dir.join("program.o");
    let exe = dir.join(format!("program{}", link.target.exe_suffix()));
    let out = (|| {
        fs::write(&obj, object).map_err(|e| format!("cannot write `{}`: {e}", obj.display()))?;
        let stubs = macos_stubs(link.target, &link.shared, &dir)?;
        let macos = link.target.os == crate::target::Os::Macos;
        let shared = if macos { stubs } else { link.shared.iter().map(|s| s.path.clone()).collect() };
        let mut extra = link.args.clone();
        if macos && !shared.is_empty() {
            extra.extend(MACOS_RUN_PATHS.iter().flat_map(|p| ["-rpath".to_string(), (*p).to_string()]));
        }
        let objects: Vec<PathBuf> = std::iter::once(obj.clone()).chain(link.statics.iter().map(|s| s.path.clone())).chain(shared).collect();
        let strip = match link.strip {
            StripSymbols::None => None,
            StripSymbols::Debug => Some(false),
            StripSymbols::All => Some(true),
        };
        let args = crate::target::lld_args(link.target, kit, &objects, &exe, crate::target::LldOutput::Exe, strip, &extra);
        let run = std::process::Command::new(&lld).args(&args).output().map_err(|e| format!("cannot run `{}` to link ({e})", lld.display()))?;
        if !run.status.success() {
            let err = String::from_utf8_lossy(&run.stderr);
            let shown: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).take(8).collect();
            return Err(format!("linking for `{}` with `{}` failed:\n{}", link.target.triple, lld.display(), if shown.is_empty() { "no output".to_string() } else { shown.join("\n") }));
        }
        fs::read(&exe).map_err(|e| format!("cannot read `{}`: {e}", exe.display()))
    })();
    let _ = fs::remove_dir_all(&dir);
    out
}

/// The archiver for a static library for `target`: `AR`, else `ar` for the
/// host and `llvm-ar` (beside lld, or on `PATH`) for another target, whose
/// object format the host's `ar` may not index.
#[cfg(not(target_family = "wasm"))]
fn archiver(target: Target) -> std::ffi::OsString {
    if let Some(ar) = std::env::var_os("AR").filter(|a| !a.is_empty()) {
        return ar;
    }
    // A Mac's own `ar` writes Apple's archives.
    let apple = matches!(target.os, crate::target::Os::Macos | crate::target::Os::Ios);
    if target.is_host() || (cfg!(target_vendor = "apple") && apple) {
        return "ar".into();
    }
    let name = format!("llvm-ar{}", std::env::consts::EXE_SUFFIX);
    crate::target::find_lld().ok().and_then(|lld| Some(lld.parent()?.join(&name))).filter(|p| p.is_file()).map_or_else(|| name.into(), Into::into)
}

/// The runtime library `rt` with `object` added (`ar`, or `AR`; see
/// [`archiver`]), or `object` alone when it holds its runtime.
#[cfg(not(target_family = "wasm"))]
fn static_library(object: &[u8], rt: Option<&Path>, target: Target) -> Result<Vec<u8>, String> {
    let dir = link_dir()?;
    let obj = dir.join("coil_program.o");
    let lib = dir.join("libprogram.a");
    let out = (|| {
        fs::write(&obj, object).map_err(|e| format!("cannot write `{}`: {e}", obj.display()))?;
        if let Some(rt) = rt {
            fs::copy(rt, &lib).map_err(|e| format!("cannot copy `{}`: {e}", rt.display()))?;
        }
        let ar = archiver(target);
        let run = std::process::Command::new(&ar)
            .arg("rs")
            .arg(&lib)
            .arg(&obj)
            .output()
            .map_err(|e| format!("cannot run `{}` to make the library ({e}); `AR` names another archiver", ar.to_string_lossy()))?;
        if !run.status.success() {
            let err = String::from_utf8_lossy(&run.stderr);
            let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no output");
            return Err(format!("`{}` failed: {first}", ar.to_string_lossy()));
        }
        fs::read(&lib).map_err(|e| format!("cannot read `{}`: {e}", lib.display()))
    })();
    let _ = fs::remove_dir_all(&dir);
    out
}

/// The JIT runner a package goes on: `--runner`, else this `coil`'s for
/// the host, else the one in `target`'s kit.
fn resolve_runner_path(runner: Option<&Path>, target: Target) -> Result<PathBuf, String> {
    match runner {
        Some(p) => Ok(p.to_path_buf()),
        None if target.is_host() => resolve_default_runner(),
        None => crate::target::find_kit_file(target.triple, &target.runner()).ok_or_else(|| {
            let tried: Vec<String> = target.kit_dirs().iter().map(|d| d.display().to_string()).collect();
            format!("no `{}` for `{target}` (looked in {}); install the target's kit, or pass `--runner`", target.runner(), tried.join(", "))
        }),
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | 0o111);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn sha256_hex_file(path: &Path) -> Result<(String, u64), String> {
    let mut f =
        fs::File::open(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read `{}`: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        size,
    ))
}

/// A static library an AOT package links for an `extern` block (one
/// `--link-static [STEM=]PATH` flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticLink {
    /// The library stem `extern "STEM"` names.
    pub stem: String,
    /// The archive (`libSTEM.a`, `STEM.lib`).
    pub path: PathBuf,
}

/// Parse `[STEM=]PATH`; without `STEM=`, the stem is the file name's
/// (`libsum.a` and `sum.lib` are `sum`).
pub fn parse_static_link(spec: &str) -> Result<StaticLink, String> {
    if let Some((stem, path)) = spec.split_once('=')
        && !stem.is_empty()
        && !stem.contains(['/', '\\'])
    {
        return Ok(StaticLink { stem: stem.to_string(), path: PathBuf::from(path) });
    }
    let path = PathBuf::from(spec);
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("`{spec}` names no file"))?;
    let base = name.strip_suffix(".a").or_else(|| name.strip_suffix(".lib")).ok_or_else(|| format!("`{spec}` is not a static library (`libNAME.a` or `NAME.lib`); give its stem as `STEM={spec}`"))?;
    let stem = base.strip_prefix("lib").filter(|s| !s.is_empty()).unwrap_or(base);
    Ok(StaticLink { stem: stem.to_string(), path })
}

/// A shared library an AOT executable links by name for an `extern` block
/// (an `--ffi-native` row): the OS loader binds its functions at start
/// (`DT_NEEDED`), so no `dload`, pin check or `dlsym` runs for it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedLink {
    /// The library stem `extern "STEM"` names.
    pub stem: String,
    /// The library file linked against (`libSTEM.so`).
    pub path: PathBuf,
    /// The functions `extern` blocks declare in it.
    pub symbols: Vec<String>,
}

/// The shared libraries an AOT executable links: each library an `extern`
/// block names that has an `--ffi-native` row (not a system library, not
/// `--link-static`). The hash is checked here, at link time: a library
/// whose sha256 differs from its pin (`--dload-pin`, `coil.lock`) is an
/// error. At start the loader finds it by name (its soname, on macOS and
/// Windows its file name) beside the executable, in its `lib/` (not on
/// Windows) or on the system's path, and it is trusted.
pub fn shared_links(target: Target, runtime: RuntimeKind, lock: &NativeLock, natives: &[FfiNative], externs: &[(String, String)], statics: &[StaticLink], pins: &[(String, String)]) -> Result<Vec<SharedLink>, String> {
    let mut out: Vec<SharedLink> = Vec::new();
    if !target.links_shared_libraries(runtime == RuntimeKind::Coil) {
        return Ok(out);
    }
    for (lib, _) in externs {
        let stem = dload_request_stem(lib);
        if out.iter().any(|s| s.stem == stem) || statics.iter().any(|s| s.stem == stem) || is_system_ffi_stem(&stem) {
            continue;
        }
        let (Some(row), Some(entry)) = (natives.iter().find(|n| n.name == stem), lock.entries.iter().find(|e| e.stem == stem)) else {
            continue;
        };
        if let Some((_, pin)) = pins.iter().find(|(s, _)| *s == stem)
            && !pin.eq_ignore_ascii_case(&entry.sha256)
        {
            return Err(format!(
                "`{}`: its sha256 is {}, but `{stem}` is pinned to {pin}; the library changed since it was locked",
                row.path.join(&entry.filename).display(),
                entry.sha256
            ));
        }
        let mut symbols: Vec<String> = externs.iter().filter(|(l, _)| dload_request_stem(l) == stem).map(|(_, sym)| sym.clone()).collect();
        symbols.sort_unstable();
        symbols.dedup();
        out.push(SharedLink { stem, path: row.path.join(&entry.filename), symbols });
    }
    Ok(out)
}

/// The `cc` arguments that link `shared` by name. ELF: each one's directory
/// and file (`-L DIR -l:FILE`, so `DT_NEEDED` is its soname, or its file
/// name when it has none), and a run path to the executable's directory and
/// its `lib/`. macOS: the `stubs` of [`macos_stubs`] and the same run path.
/// Windows: the DLL files, from which the linker makes the imports.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
fn shared_cc_args(target: Target, shared: &[SharedLink], stubs: &[PathBuf]) -> Vec<String> {
    use crate::target::Os;
    let mut args = Vec::new();
    match target.os {
        Os::Macos => {
            args.extend(stubs.iter().map(|p| p.display().to_string()));
            if !shared.is_empty() {
                args.extend(MACOS_RUN_PATHS.iter().map(|p| format!("-Wl,-rpath,{p}")));
            }
        }
        Os::Windows => args.extend(shared.iter().map(|s| s.path.display().to_string())),
        _ => {
            for s in shared {
                let dir = s.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
                let file = s.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                args.push(format!("-L{}", dir.display()));
                args.push(format!("-l:{file}"));
            }
            if !shared.is_empty() {
                args.push("-Wl,-rpath,$ORIGIN:$ORIGIN/lib".to_string());
            }
        }
    }
    args
}

/// Where a macOS executable looks for the libraries it links by name.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
const MACOS_RUN_PATHS: [&str; 2] = ["@executable_path", "@executable_path/lib"];

/// On macOS, a text stub per library of `shared`, written to `dir`, that the
/// executable links in the library's place: it names the library
/// `@rpath/FILE`. A dylib names itself with the path it was built for, which
/// the linker would copy into the executable.
#[cfg(not(target_family = "wasm"))]
fn macos_stubs(target: Target, shared: &[SharedLink], dir: &Path) -> Result<Vec<PathBuf>, String> {
    if target.os != crate::target::Os::Macos {
        return Ok(Vec::new());
    }
    shared.iter().enumerate().map(|(i, s)| {
        let path = dir.join(format!("shared{i}.tbd"));
        let file = s.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        fs::write(&path, macos_stub(target, &file, &s.symbols)).map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
        Ok(path)
    }).collect()
}

/// The text stub of the library `file` with the functions `symbols`.
#[cfg(not(target_family = "wasm"))]
fn macos_stub(target: Target, file: &str, symbols: &[String]) -> String {
    let arch = if target.arch == crate::target::Arch::Aarch64 { "arm64" } else { "x86_64" };
    let names: Vec<String> = symbols.iter().map(|s| format!("'_{s}'")).collect();
    format!(
        "--- !tapi-tbd\ntbd-version: 4\ntargets: [ {arch}-macos ]\ninstall-name: '@rpath/{}'\nexports:\n  - targets: [ {arch}-macos ]\n    symbols: [ {} ]\n...\n",
        file.replace('\'', "''"),
        names.join(", ")
    )
}

/// A native library the packaged app loads (one `--ffi-native` flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfiNative {
    /// `dload` stem (e.g. `regex`).
    pub name: String,
    /// Natives cache package name (defaults to `name`).
    pub package: String,
    pub version: String,
    /// Directory holding the platform library file (relative to the cwd).
    pub path: PathBuf,
    /// Transitive sonames expected from the OS (diagnostics only).
    pub requires: Vec<String>,
    /// Install hint when a `requires` soname is missing.
    pub requires_hint: String,
}

/// Parse `name=…,version=…,path=…[,package=…][,requires=a;b][,requires-hint=…]`.
/// `\,` is a literal comma inside a value.
pub fn parse_ffi_native(spec: &str) -> Result<FfiNative, String> {
    let mut fields: Vec<String> = vec![String::new()];
    let mut chars = spec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&',') => {
                chars.next();
                fields.last_mut().expect("one field").push(',');
            }
            ',' => fields.push(String::new()),
            c => fields.last_mut().expect("one field").push(c),
        }
    }
    let (mut name, mut package, mut version, mut path) = (None, None, None, None);
    let mut requires = Vec::new();
    let mut requires_hint = String::new();
    for field in &fields {
        let (key, value) = field
            .split_once('=')
            .ok_or_else(|| format!("`{field}` is not key=value"))?;
        let value = value.to_string();
        match key {
            "name" => name = Some(value),
            "package" => package = Some(value),
            "version" => version = Some(value),
            "path" => path = Some(PathBuf::from(value)),
            "requires" => {
                requires = value
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "requires-hint" => requires_hint = value,
            _ => return Err(format!("unknown key `{key}`")),
        }
    }
    let missing = |key: &str| format!("missing `{key}` in `{spec}`");
    let name = name.ok_or_else(|| missing("name"))?;
    Ok(FfiNative {
        package: package.unwrap_or_else(|| name.clone()),
        version: version.ok_or_else(|| missing("version"))?,
        path: path.ok_or_else(|| missing("path"))?,
        name,
        requires,
        requires_hint,
    })
}

/// Build a [`NativeLock`] from `dload` stems and `--ffi-native` rows.
pub fn build_native_lock(
    target: Target,
    natives: &[FfiNative],
    libraries: &[String],
    linked: &[StaticLink],
) -> Result<NativeLock, String> {
    // Reduce each literal to the stem the runtime dload gate uses
    // (`./native/libtls.so` → `tls`), so one `--ffi-native name=tls` row covers
    // every spelling of that library.
    let mut stems: Vec<(String, String)> = Vec::new();
    for literal in libraries {
        let stem = dload_request_stem(literal);
        if !stems.iter().any(|(s, _)| *s == stem) {
            stems.push((stem, literal.clone()));
        }
    }
    let mut entries = Vec::new();

    for (stem, literal) in &stems {
        // System libraries, and ones linked into the executable, ship
        // with no artifact.
        if is_system_ffi_stem(stem) || linked.iter().any(|l| l.stem == *stem) {
            continue;
        }
        let decl = natives.iter().find(|n| n.name == *stem).ok_or_else(|| {
            let loaded = if literal == stem {
                format!("`{stem}`")
            } else {
                format!("`{literal}` (stem `{stem}`)")
            };
            format!(
                "FFI library {loaded} is loaded but has no `--ffi-native name={stem},…`; \
                     pass one with name/version/path (system libs like `c` need no entry)"
            )
        })?;
        let filename = target.shared_lib_filename(&decl.name);
        let lib_path = decl.path.join(&filename);
        if !lib_path.is_file() {
            return Err(format!(
                "--ffi-native `{stem}`: expected library at `{}`",
                lib_path.display()
            ));
        }
        let (sha256, size) = sha256_hex_file(&lib_path)?;
        entries.push(NativeLockEntry {
            package: decl.package.clone(),
            version: decl.version.clone(),
            stem: decl.name.clone(),
            filename,
            sha256,
            size,
            requires: decl.requires.clone(),
            requires_hint: decl.requires_hint.clone(),
            missing: false,
        });
    }

    // Constant stems only: `--ffi-native` rows the program never loads are ignored.

    Ok(NativeLock {
        os: target.os_name().to_string(),
        arch: target.arch_name().to_string(),
        entries,
    })
}

/// Build a native lock from every `--ffi-native` row (`coil natives dump`).
pub fn native_lock_from_ffi_natives(natives: &[FfiNative]) -> Result<NativeLock, String> {
    let mut entries = Vec::new();
    for decl in natives {
        if is_system_ffi_stem(&decl.name) {
            continue;
        }
        let filename = platform_shared_lib_filename(&decl.name);
        let lib_path = decl.path.join(&filename);
        // The pin is the local file's hash. A file that is not there yet is
        // listed as missing (no hash) so a downloader can fetch it; anything
        // else at that path that is not a readable file is still an error.
        match fs::metadata(&lib_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                entries.push(NativeLockEntry {
                    package: decl.package.clone(),
                    version: decl.version.clone(),
                    stem: decl.name.clone(),
                    filename,
                    sha256: String::new(),
                    size: 0,
                    requires: decl.requires.clone(),
                    requires_hint: decl.requires_hint.clone(),
                    missing: true,
                });
                continue;
            }
            Ok(meta) if meta.is_file() => {}
            _ => {
                return Err(format!(
                    "--ffi-native `{}`: expected library at `{}`",
                    decl.name,
                    lib_path.display()
                ));
            }
        }
        let (sha256, size) = sha256_hex_file(&lib_path)?;
        entries.push(NativeLockEntry {
            package: decl.package.clone(),
            version: decl.version.clone(),
            stem: decl.name.clone(),
            filename,
            sha256,
            size,
            requires: decl.requires.clone(),
            requires_hint: decl.requires_hint.clone(),
            missing: false,
        });
    }
    Ok(NativeLock {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        entries,
    })
}

/// `coil package --target wasm32-wasip1`: `program` with its MIR in the
/// `coil-embed` built for that target, as one `.wasm`. For
/// `wasm32-unknown-emscripten` the module comes with Emscripten's
/// JavaScript, and a page when `output` names one.
#[allow(clippy::too_many_arguments)]
fn package_wasm(
    pipeline: &mut Pipeline,
    target: crate::target::Target,
    mut program: ArchivedProgram,
    bodies: &[compiler::native_mir::NativeBody],
    flags: u32,
    runner: Option<&Path>,
    natives: &[FfiNative],
    link: &LinkInputs,
    output: &str,
) {
    let triple = target.triple;
    let emscripten = triple == crate::package_wasm::EMSCRIPTEN;
    let refuse = |what: &str| format!("{what} cannot be used with `--target {triple}`: a WebAssembly module loads no native libraries");
    if !natives.is_empty() {
        fail_and_exit(pipeline, ErrorCode::IoError, refuse("`--ffi-native`"));
    }
    if link.emit != Emit::Exe {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("`--emit` needs native code, which `--target {triple}` does not have"));
    }
    if flags & PACKAGE_FLAG_USES_FFI != 0 && link.statics.is_empty() && (link.args.is_empty() || triple != crate::package_wasm::EMSCRIPTEN) && !pipeline.extern_symbols().iter().any(|(stem, _)| machine::is_libc_alias(stem) || stem == "m") {
        eprintln!("note: this program uses FFI; on {triple} an FFI call fails unless `--link-static` links its library into the module{}", if triple == crate::package_wasm::EMSCRIPTEN { " (or a `--link-arg` names an Emscripten port, such as `-sUSE_SDL=3`)" } else { "" });
    }
    let threads = triple == crate::package_wasm::THREADS;
    if threads && link.wasm_coil {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("`--runtime coil` cannot be used with `--target {triple}` yet: leave it out to package the wasm runner"));
    }
    #[cfg(not(target_family = "wasm"))]
    if link.wasm_coil {
        let (module, compiled, runtime) = match wasm_coil::module(pipeline, bodies, &program, link) {
            Ok(m) => m,
            Err(gaps) => {
                eprintln!("error: the program cannot run on the runtime written in Coil for {triple}; it needs:");
                for gap in gaps.lines() {
                    eprintln!("  {gap}");
                }
                eprintln!("  help: leave out `--runtime coil` to package the wasm runner");
                exit(1);
            }
        };
        if let Err(e) = fs::write(output, &module) {
            fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write packaged output `{output}`: {e}"));
        }
        let _ = pipeline.finish_reporting();
        eprintln!("packaged `{output}` for {triple} on the runtime written in Coil ({} bytes; {compiled} program and {runtime} runtime functions)", module.len());
        return;
    }
    let runner_path = match crate::package_wasm::find_runner(triple, runner) {
        Ok(p) => p,
        Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
    };
    let runner_bytes = match crate::package_wasm::read_runner(triple, &runner_path) {
        Ok(r) => r,
        Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
    };
    // C libraries (`--link-static`, `--link-arg`): the runner linked again
    // with them, exporting each C function the program declares (#3515).
    // The C library (`extern "c"`, `extern "m"`) is wasi-libc, which every
    // link has.
    let c_library = |stem: &str| machine::is_libc_alias(stem) || stem == "m";
    let externs = pipeline.extern_symbols();
    let linked = !(link.statics.is_empty() && link.args.is_empty()) || externs.iter().any(|(stem, _)| c_library(stem));
    let mut script = if emscripten {
        match crate::package_wasm::runner_script(&runner_path).and_then(|p| fs::read_to_string(&p).map_err(|e| format!("cannot read `{}`: {e}", p.display()))) {
            Ok(s) => Some(s),
            Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
        }
    } else {
        None
    };
    if threads && linked {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("C libraries cannot be linked into a `--target {triple}` program yet (#3519): package it for wasm32-wasip1"));
    }
    if emscripten && linked && crate::package_wasm::shares_memory(&runner_bytes) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("C libraries cannot be linked into a `--target {triple} --threads` program yet (#3519): leave out `--threads`"));
    }
    let mut c_functions: Vec<(String, String)> = Vec::new();
    let runner_bytes = if !linked {
        runner_bytes
    } else {
        let libraries: Vec<PathBuf> = link.statics.iter().map(|s| s.path.clone()).collect();
        let linked: std::collections::BTreeSet<&str> = link.statics.iter().map(|s| s.stem.as_str()).collect();
        // On Emscripten a library can come from a `--link-arg` too (a port:
        // `-sUSE_SDL=3`), so each C function the program calls is linked.
        let called: std::collections::BTreeSet<&str> = if emscripten {
            bodies
                .iter()
                .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
                .filter_map(|i| match i {
                    compiler::native_mir::MirInst::ExternCall { sig, .. } => Some(sig.symbol.as_str()),
                    _ => None,
                })
                .collect()
        } else {
            Default::default()
        };
        c_functions = externs.iter().filter(|(stem, sym)| linked.contains(stem.as_str()) || c_library(stem) || called.contains(sym.as_str())).cloned().collect();
        let symbols: Vec<String> = c_functions.iter().map(|(_, sym)| sym.clone()).collect();
        if emscripten {
            // emcc links Emscripten's C library and its script with it.
            match crate::package_wasm::link_runner_emscripten(&runner_path, &libraries, &link.args, &symbols) {
                Ok((module, linked_script)) => {
                    script = Some(linked_script);
                    module
                }
                Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
            }
        } else {
            let lld = match crate::target::find_lld() {
                Ok(l) => l,
                Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
            };
            match crate::package_wasm::link_runner(&runner_path, &runner_bytes, &lld, &libraries, &link.args, &symbols) {
                Ok(r) => r,
                Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
            }
        }
    };
    // Compiled code (`docs/internals/wasm.md`, "Compiled code"), the
    // default; `--no-aot` or `COIL_WASM_CODEGEN=0` packages the interpreter
    // alone.
    let compile = !link.no_aot && std::env::var_os("COIL_WASM_CODEGEN").is_none_or(|v| v != "0");
    add_native_mir(pipeline, &mut program, bodies, compile);
    let (runner_bytes, code) = if compile {
        let trace_main = program.main.filter(|_| pipeline.memory() == common::MemoryStrategy::MarkSweep);
        match coil_wasm::compile_for_main(&runner_bytes, &program.native_mir, pipeline.registered_strategy().is_some(), trace_main) {
            Ok(c) => {
                if std::env::var_os("COIL_WASM_REFUSALS").is_some() {
                    for (name, why) in &c.refused {
                        eprintln!("note: `{name}` runs on the interpreter: {why}");
                    }
                }
                eprintln!("compiled {} bodies to wasm; {} run on the interpreter", c.compiled, c.refused.len());
                (c.module, c.table)
            }
            Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, format!("wasm code for the package failed ({e})")),
        }
    } else {
        (runner_bytes, Vec::new())
    };
    // Each `extern fn` exported from the module by its C name (#3516).
    let exports = pipeline.exports();
    let runner_bytes = if exports.is_empty() {
        runner_bytes
    } else {
        let pcs: std::collections::HashMap<String, u32> = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
        let mut wanted = Vec::with_capacity(exports.len());
        for x in &exports {
            let Some(&pc) = pcs.get(&x.function) else {
                fail_and_exit(pipeline, ErrorCode::IoError, format!("`extern fn {}` has no body", x.symbol));
            };
            wanted.push(coil_wasm::WasmExport { symbol: &x.symbol, pc, sig: &x.sig });
        }
        match coil_wasm::add_exports(&runner_bytes, &wanted) {
            Ok(m) => m,
            Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, format!("runner `{}`: {e}", runner_path.display())),
        }
    };
    // What C calls go through: a call stub per signature, and the linked
    // functions in the table (#3515).
    let (runner_bytes, link_table) = if linked {
        match crate::package_wasm::add_c_calls(&runner_bytes, bodies, &pipeline.archived_struct_layouts(), &c_functions) {
            Ok(r) => r,
            Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
        }
    } else {
        (runner_bytes, Vec::new())
    };
    let archive = payload_bytes(pipeline, &program);
    let package = append_package_payload_with_natives(&[], &archive, None, flags, ARCHIVE_VERSION);
    let (runner_bytes, code) = if pipeline.memory() == common::MemoryStrategy::MarkSweep {
        crate::package_wasm::with_proof(runner_bytes, code, &program.native_mir)
    } else {
        (runner_bytes, code)
    };
    let mut module = match crate::package_wasm::embed_package(&runner_bytes, &package, &code, &link_table) {
        Ok(m) => m,
        Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, format!("runner `{}`: {msg}", runner_path.display())),
    };
    if !exports.is_empty()
        && let Err(msg) = crate::package_wasm::mark_exports(&mut module, exports.len() as u32)
    {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("runner `{}`: {msg}", runner_path.display()));
    }
    let written = match &script {
        None => fs::write(output, &module).map_err(|e| format!("cannot write packaged output `{output}`: {e}")),
        Some(script) => write_emscripten(Path::new(output), &runner_path, script, &module),
    };
    if let Err(msg) = written {
        fail_and_exit(pipeline, ErrorCode::IoError, msg);
    }
    if let Err(e) = pipeline.finish_reporting() {
        pipeline.emit_spanless_warning(ErrorCode::IoError, format!("failed to flush diagnostics: {e}"));
        let _ = pipeline.finish_reporting();
    }
    eprintln!("packaged `{output}` for {triple} ({} bytes; runner {})", module.len(), runner_path.display());
}

/// Write an Emscripten package for `output` (`EmscriptenFiles`): the module,
/// the runner's `script` loading it by its new name, and the page.
fn write_emscripten(output: &Path, runner: &Path, script: &str, module: &[u8]) -> Result<(), String> {
    let files = crate::package_wasm::EmscriptenFiles::of(output);
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
    // Emscripten's script names the module it was linked with.
    let linked = format!("{}.wasm", runner.file_stem().and_then(|s| s.to_str()).unwrap_or("coil_embed"));
    let linked = if script.contains(&linked) { linked } else { "coil_embed.wasm".to_string() };
    if !script.contains(&linked) {
        return Err(format!("the Emscripten script beside `{}` does not load `{linked}`", runner.display()));
    }
    let script = script.replace(&linked, &name(&files.module));
    // A threaded runner's script makes the shared memory the module
    // imports (#3519): at least as large as packaging made it.
    let script = crate::package_wasm::fit_script_memory(&script, module)?;
    let write = |p: &Path, bytes: &[u8]| fs::write(p, bytes).map_err(|e| format!("cannot write packaged output `{}`: {e}", p.display()));
    write(&files.module, module)?;
    write(&files.script, script.as_bytes())?;
    if let Some(page) = &files.page {
        let title = output.file_stem().and_then(|s| s.to_str()).unwrap_or("coil");
        write(page, crate::package_wasm::page(title, &name(&files.script), crate::package_wasm::shares_memory(module)).as_bytes())?;
    }
    Ok(())
}

pub fn cmd_package(
    pipeline: &mut Pipeline,
    filename: &str,
    output: &str,
    runner: Option<&Path>,
    natives: &[FfiNative],
    check_native: bool,
    link: &LinkInputs,
) {
    let aot = link.aot;
    let target = link.target;
    let wasi = target.is_wasm();
    // An object that holds its runtime needs only a C compiler to link.
    let own_runtime = aot && link.runtime == RuntimeKind::Coil;
    if target.os == crate::target::Os::Ios
        && let Some(why) = ios_refusal(link.emit, aot, link.runtime)
    {
        fail_and_exit(pipeline, ErrorCode::IoError, why);
    }
    if let Some(custom) = target.custom
        && let Some(why) = custom_refusal(custom, link.emit, aot)
    {
        fail_and_exit(pipeline, ErrorCode::IoError, why);
    }
    if !own_runtime && !target.is_host() && target.cross.is_none() && !wasi && target.custom.is_none() {
        fail_and_exit(pipeline, ErrorCode::IoError, only_on_its_host(target));
    }
    if link.emit != Emit::Exe && !aot {
        fail_and_exit(pipeline, ErrorCode::IoError, "`--emit` needs native code; it cannot be used with `--no-aot` or `--runner`".to_string());
    }
    if !aot && (wasi || link.runtime == RuntimeKind::Rust) && link.target_cpu != common::TargetCpu::Baseline {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            "`--target-cpu` sets the CPU of code compiled here; the runner of `--no-aot --runtime rust` compiles for the CPU it runs on".to_string(),
        );
    }
    #[cfg(not(target_family = "wasm"))]
    if !wasi
        && let Err(e) = coil_native::check_target_cpu(&link.target_cpu, target.backend_triple().as_deref())
    {
        fail_and_exit(pipeline, ErrorCode::IoError, e);
    }
    if matches!(link.emit, Emit::Obj | Emit::Lib) && !link.args.is_empty() {
        fail_and_exit(pipeline, ErrorCode::IoError, "`--link-arg` goes to the link of an executable or a shared library; `--emit obj` and `lib` leave that link to you".to_string());
    }
    if link.emit == Emit::Shared {
        if !matches!(target.os, crate::target::Os::Linux | crate::target::Os::Android) {
            fail_and_exit(pipeline, ErrorCode::IoError, format!("`--emit shared` links an ELF shared library, for Linux and Android; for `{target}` use `--emit lib` and link it yourself"));
        }
        if link.runtime != RuntimeKind::Coil {
            fail_and_exit(pipeline, ErrorCode::IoError, "`--emit shared` links the runtime written in Coil; it cannot be used with `--runtime rust`".to_string());
        }
    }
    if !aot && !wasi && !link.statics.is_empty() {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            "`--link-static` links into the AOT executable; it cannot be used with `--no-aot` or `--runner`".to_string(),
        );
    }
    // Both kinds of executable are made from this compile's MIR.
    #[cfg(not(target_family = "wasm"))]
    {
        pipeline.set_runs_mir();
        compiler::native_mir::start_native_capture();
        // A wasm package's compiled code calls only bodies with an entry
        // id, which a `$words` twin has only as a MarkSweep managed pair
        // (`package_wasm::twin_entries`): without twins every body there
        // compiles, its tuples made as objects.
        // A module on the runtime written in Coil has none under any strategy.
        // `COIL_WASM_WIDE_TWINS=1` keeps them, for the scripts that test
        // mixed packages (`scripts/wasm_package_smoke.sh`).
        let keep = std::env::var_os("COIL_WASM_WIDE_TWINS").is_some_and(|v| v == "1");
        compiler::native_mir::set_wide_twins(!wasi || keep || (pipeline.memory() == common::MemoryStrategy::MarkSweep && !link.wasm_coil));
    }
    // A module on the runtime written in Coil has one thread: no loop is
    // split across workers.
    if link.wasm_coil {
        pipeline.set_auto_par(false);
    }
    let program = compile_program(pipeline, filename);
    // Notes below and errors go to a clean line.
    crate::end_compile_progress();
    let mut program = match program {
        Ok(p) => p,
        Err(()) => {
            let _ = pipeline.finish_reporting();
            exit(1);
        }
    };
    let bodies = compiler::native_mir::take_native_capture();
    let (uses_ffi, libraries) = compiler::native_mir::ffi_use(&bodies, &program.strings);
    let mut flags = 0u32;
    if uses_ffi {
        flags |= PACKAGE_FLAG_USES_FFI;
    }

    if target.is_wasm() {
        package_wasm(pipeline, target, program, &bodies, flags, runner, natives, link, output);
        return;
    }

    let native_lock = match build_native_lock(target, natives, &libraries, &link.statics) {
        Ok(lock) => lock,
        Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
    };

    let mut with_shared;
    let link = if aot {
        let shared = match shared_links(target, link.runtime, &native_lock, natives, &pipeline.extern_symbols(), &link.statics, &pipeline.dload_native_pins()) {
            Ok(s) => s,
            Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
        };
        with_shared = link.clone();
        with_shared.shared = shared;
        with_shared.args.extend(framework_link_args(target, &pipeline.extern_symbols()));
        &with_shared
    } else {
        link
    };
    if !link.shared.is_empty() {
        let names: Vec<String> = link.shared.iter().map(|l| l.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()).collect();
        let lib = if target.os == crate::target::Os::Windows { "" } else { ", in its lib/" };
        eprintln!("note: linking `{}` by name: the target's loader finds it beside {output}{lib} or on the system's library path", names.join("`, `"));
    }
    if !link.statics.is_empty() {
        let stems: Vec<&str> = link.statics.iter().map(|l| l.stem.as_str()).collect();
        eprintln!("note: linking `{}` into the executable statically", stems.join("`, `"));
    } else if uses_ffi && native_lock.entries.is_empty() {
        // FFI opcodes present but only system libs (or dynamic dload) — OK for libc-only.
        eprintln!(
            "note: this program uses FFI; only system libraries were detected. \
             Userland natives need `--ffi-native` and the library on the target."
        );
    } else if let opened = native_lock.entries.iter().filter(|e| !link.shared.iter().any(|s| s.stem == e.stem)).count()
        && opened > 0
    {
        eprintln!(
            "note: {opened} native artifact(s) declared; the target needs them in the natives \
             cache, beside {output} or in its lib/"
        );
    }

    let base_dir = Path::new(filename)
        .parent()
        .filter(|p| !p.as_os_str().is_empty());
    if check_native && uses_ffi && !target.is_host() {
        eprintln!("note: `--check-native` looks for libraries on this machine; skipped for `{target}`");
    } else if check_native && uses_ffi {
        let libs = libraries;
        let gate = library_gate(pipeline);
        let search = pipeline.ffi_search_path_bufs();
        // A library linked statically has no file to find on the target.
        let linked = |name: &str| link.statics.iter().any(|l| l.stem == machine::dload_request_stem(name));
        for name in libs.iter().filter(|n| !linked(n)) {
            if let Err(e) = machine::resolve_library(name, base_dir, &search, &gate) {
                fail_and_exit(
                    pipeline,
                    ErrorCode::IoError,
                    format!("packaging check failed for `{name}`: {e}"),
                );
            }
        }
    }

    // The executable the payload goes on: one linked from native code for
    // the program, or the JIT runner (`--no-aot`, `--runner`, or when
    // linking is not possible here).
    // An AOT executable starts in its own code: `__start` runs the startup
    // and `main`, and the payload is data only.
    let start = aot.then(|| with_native_start(pipeline, &bodies, &program));
    let aot_bodies = start.as_ref().map_or(&[][..], |(b, _)| b.as_slice());
    let package = start.as_ref().map(|(_, data)| {
        // The runtime written in Coil reads no archive.
        let archive = if link.runtime == RuntimeKind::Coil { Vec::new() } else { payload_bytes(pipeline, data) };
        let lock = (!native_lock.entries.is_empty()).then(|| native_lock.to_json());
        linked_package(&archive, lock.as_deref().map(str::as_bytes), flags, ARCHIVE_VERSION)
    });
    if link.emit != Emit::Exe {
        write_linkable(pipeline, aot_bodies, link, package.as_deref().unwrap_or_default(), &program, output);
        return;
    }
    let linked = package.as_deref().and_then(|p| link_aot_executable(pipeline, aot_bodies, link, p, &program));
    if let Some((packaged, compiled, rt)) = linked {
        if let Err(e) = fs::write(output, &packaged) {
            fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write packaged output `{}`: {e}", output));
        }
        make_executable(Path::new(output));
        if let Err(e) = pipeline.finish_reporting() {
            pipeline.emit_spanless_warning(ErrorCode::IoError, format!("failed to flush diagnostics: {e}"));
            let _ = pipeline.finish_reporting();
        }
        eprintln!(
            "packaged `{}` for {} ({} bytes; native code for {} functions, runtime {})",
            output,
            target.triple,
            packaged.len(),
            compiled,
            rt.display()
        );
        return;
    }
    let runner_path = match resolve_runner_path(runner, target) {
        Ok(p) => p,
        Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
    };
    let runner_bytes = match fs::read(&runner_path) {
        Ok(b) => b,
        Err(e) => fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            format!("cannot read runner `{}`: {e}", runner_path.display()),
        ),
    };

    if is_packaged_executable(&runner_bytes) {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            format!(
                "runner `{}` is already a packaged executable; use an unpackaged `coil-embed` \
                 binary as the template",
                runner_path.display()
            ),
        );
    }

    if !coil_cli::is_coil_embed_runner(&runner_bytes) {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            format!(
                "runner `{}` is not a `coil-embed` binary; only `coil-embed` runs packaged programs",
                runner_path.display()
            ),
        );
    }

    // On the runtime written in Coil the runner maps code compiled here;
    // the Rust runtime's compiles the program's MIR when it starts.
    let archive_bytes = match link.runtime {
        RuntimeKind::Coil => runner_image(pipeline, &bodies, link, flags, &program),
        RuntimeKind::Rust => {
            add_native_mir(pipeline, &mut program, &bodies, false);
            payload_bytes(pipeline, &program)
        }
    };
    let lock_json = if native_lock.entries.is_empty() {
        None
    } else {
        Some(native_lock.to_json())
    };
    let packaged = append_package_payload_with_natives(
        &runner_bytes,
        &archive_bytes,
        lock_json.as_deref().map(|s| s.as_bytes()),
        flags,
        ARCHIVE_VERSION,
    );

    if let Err(e) = fs::write(output, &packaged) {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            format!("cannot write packaged output `{}`: {e}", output),
        );
    }
    make_executable(Path::new(output));

    if let Err(e) = pipeline.finish_reporting() {
        pipeline.emit_spanless_warning(
            ErrorCode::IoError,
            format!("failed to flush diagnostics: {e}"),
        );
        let _ = pipeline.finish_reporting();
    }

    eprintln!(
        "packaged `{}` for {}-{} ({} bytes; runner {})",
        output,
        std::env::consts::OS,
        std::env::consts::ARCH,
        packaged.len(),
        runner_path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitcode_in_a_windows_executable_is_seen() {
        let pe = |names: [&[u8]; 2]| {
            let mut pe = vec![0u8; 0x80 + 24 + 16];
            pe[0x3c] = 0x80;
            pe[0x80 + 6] = 2;
            pe[0x80 + 20] = 16;
            for name in names {
                let mut section = name.to_vec();
                section.resize(40, 0);
                pe.extend(section);
            }
            pe
        };
        assert!(keeps_bitcode(&pe([b".text", b".llvmbc"])));
        assert!(!keeps_bitcode(&pe([b".text", b".data"])));
        assert!(!keeps_bitcode(b"MZ"));
    }

    #[test]
    fn static_link_stem_comes_from_the_file_or_the_flag() {
        let l = parse_static_link("deps/libsum.a").unwrap();
        assert_eq!((l.stem.as_str(), l.path.as_path()), ("sum", Path::new("deps/libsum.a")));
        assert_eq!(parse_static_link("sum.lib").unwrap().stem, "sum");
        let l = parse_static_link("plugin=out/libplugin-x86.a").unwrap();
        assert_eq!((l.stem.as_str(), l.path.as_path()), ("plugin", Path::new("out/libplugin-x86.a")));
        assert!(parse_static_link("libsum.so").is_err());
    }

    /// The path `cc` gets for the runtime has no `\\?\` verbatim prefix
    /// (what `fs::canonicalize` returns on Windows): GNU ld and lld behind
    /// MinGW gcc cannot open one (#3250). UNC shares keep theirs.
    #[test]
    fn runtime_path_for_cc_drops_the_verbatim_prefix() {
        assert_eq!(plain_path(PathBuf::from(r"\\?\D:\a\bin\libcoil.a")), PathBuf::from(r"D:\a\bin\libcoil.a"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\c:\x")), PathBuf::from(r"c:\x"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\UNC\host\share\x")), PathBuf::from(r"\\?\UNC\host\share\x"));
        assert_eq!(plain_path(PathBuf::from("/usr/lib/libcoil.a")), PathBuf::from("/usr/lib/libcoil.a"));
    }

    /// A runtime appended to `coil` (`scripts/embed_runtime.py`'s layout) is
    /// written to the cache once and found there after; a binary without
    /// one has none, and a cut-off one is an error.
    #[test]
    fn embedded_runtime_is_cached_by_content() {
        let dir = std::env::temp_dir().join(format!("coil_embedded_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (exe, cache) = (dir.join("coil"), dir.join("cache"));
        let lib = b"!<arch>\nruntime objects".to_vec();
        let mut image = b"\x7fELF the compiler".to_vec();
        fs::write(&exe, &image).unwrap();
        assert_eq!(embedded_runtime(&exe, &cache).unwrap(), None);
        image.extend_from_slice(&lib);
        image.extend_from_slice(&(lib.len() as u64).to_le_bytes());
        image.extend_from_slice(RUNTIME_MAGIC);
        fs::write(&exe, &image).unwrap();
        let path = embedded_runtime(&exe, &cache).unwrap().expect("embedded runtime");
        assert!(path.starts_with(&cache));
        assert_eq!(fs::read(&path).unwrap(), lib);
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(embedded_runtime(&exe, &cache).unwrap(), Some(path.clone()));
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified, "reused, not rewritten");
        let mut cut = image[..4].to_vec();
        cut.extend_from_slice(&image[image.len() - 16..]);
        fs::write(&exe, &cut).unwrap();
        assert!(embedded_runtime(&exe, &cache).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The runtime beside `coil` under its current name wins, then the copy
    /// embedded in `coil`, then a file under the old `libcoil_rt` name; with
    /// none of them the error names the file a release ships.
    #[test]
    fn runtime_lookup_prefers_the_shipped_file() {
        let dir = std::env::temp_dir().join(format!("coil_find_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (exe, cache) = (dir.join("coil"), dir.join("cache"));
        fs::write(&exe, b"\x7fELF the compiler").unwrap();
        let err = find_runtime(&exe, Some(&cache)).unwrap_err();
        assert!(err.contains(RUNTIME_LIB), "{err}");

        fs::write(dir.join(LEGACY_RUNTIME_LIB), b"!<arch>\nold").unwrap();
        assert_eq!(find_runtime(&exe, Some(&cache)).unwrap(), dir.join(LEGACY_RUNTIME_LIB));

        let lib = b"!<arch>\nembedded".to_vec();
        let mut image = b"\x7fELF the compiler".to_vec();
        image.extend_from_slice(&lib);
        image.extend_from_slice(&(lib.len() as u64).to_le_bytes());
        image.extend_from_slice(RUNTIME_MAGIC);
        fs::write(&exe, &image).unwrap();
        let embedded = find_runtime(&exe, Some(&cache)).unwrap();
        assert!(embedded.starts_with(&cache) && embedded.ends_with(RUNTIME_LIB), "{}", embedded.display());

        fs::write(dir.join(RUNTIME_LIB), b"!<arch>\nshipped").unwrap();
        assert_eq!(find_runtime(&exe, Some(&cache)).unwrap(), dir.join(RUNTIME_LIB));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Project-mode `coil natives dump` lists a row whose local file is not
    /// there yet as missing instead of failing, so a downloader can fetch it;
    /// a file that is there is still hashed (coil-lang#1657).
    #[test]
    fn native_lock_from_ffi_natives_lists_missing_rows() {
        let dir = std::env::temp_dir().join(format!("coil_dump_missing_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let here = platform_shared_lib_filename("here");
        fs::write(dir.join(&here), b"abc").unwrap();
        let gone = platform_shared_lib_filename("gone");
        // A directory where the library should be is still an error.
        fs::create_dir_all(dir.join("odd").join(platform_shared_lib_filename("odd"))).unwrap();
        let row = |name: &str, path: &Path| {
            parse_ffi_native(&format!("name={name},version=1.0.0,path={}", path.display())).unwrap()
        };
        let lock = native_lock_from_ffi_natives(&[row("here", &dir), row("gone", &dir)]);
        let odd = native_lock_from_ffi_natives(&[row("odd", &dir.join("odd"))]);
        let _ = fs::remove_dir_all(&dir);

        let lock = lock.expect("a missing local file is listed, not an error");
        assert_eq!(lock.entries.len(), 2);
        let (h, g) = (&lock.entries[0], &lock.entries[1]);
        assert!(!h.missing);
        assert_eq!(h.size, 3);
        assert_eq!(
            h.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(g.missing);
        assert_eq!((g.filename.as_str(), g.sha256.as_str(), g.size), (gone.as_str(), "", 0));

        let tsv = lock.to_tsv();
        assert!(tsv.contains(&format!("here\t1.0.0\t{here}\t{}\t3\n", h.sha256)), "{tsv}");
        assert!(tsv.contains(&format!("gone\t1.0.0\t{gone}\t\t\tmissing\n")), "{tsv}");
        let back = NativeLock::from_json(&lock.to_json()).expect("json round trip");
        assert_eq!(back, lock);

        assert!(odd.is_err(), "a directory at the library path must not pass");
    }

}
