//! `coil package` — compile entry and append to a runner template.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;

use coil_cli::resolve_default_runner;
use common::{
    append_package_payload_with_natives, dload_request_stem,
    is_packaged_executable, is_system_ffi_stem, ArchivedProgram,
    NativeLock, NativeLockEntry, ARCHIVE_VERSION, PACKAGE_FLAG_USES_FFI,
};
#[cfg(not(target_family = "wasm"))]
use common::linked_package;
use compiler::Pipeline;
use coil_cli::libraries::platform_shared_lib_filename;
use reporting::ErrorCode;
use sha2::{Digest, Sha256};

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

/// Write the runtimes this `coil` can carry ([`coil_runtime::write_carried`]).
pub fn write_carried_runtime(out: &Path) -> Result<(), String> {
    coil_runtime::write_carried(Target::host().ok_or("this host has no native target")?.runtime(), out)
}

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

/// A package has no interpreter: a body native code refuses is an error.
#[cfg(not(target_family = "wasm"))]
fn refused_exit(refused: &[(String, String)]) -> ! {
    for (name, why) in refused {
        eprintln!("error: `{name}` cannot compile to native code: {why}");
    }
    eprintln!("  help: a package has no interpreter; `coil FILE` still runs the program");
    exit(1);
}

#[cfg(not(target_family = "wasm"))]
pub(crate) use coil_host::native::{Inputs as AotInputs, gap_report, has_byte_hooks, note_unused_hooks, start_id};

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
    let library = |lib: &str| common::system_library(lib).or_else(|| common::system_library(&coil_cli::libraries::dload_request_stem(lib)));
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
            let stem = coil_cli::libraries::dload_request_stem(&lib);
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
        byte_hooks: has_byte_hooks(pipeline.strategy_overrides()),
        memory_options: pipeline.memory_options(),
        strings: program.strings.clone(),
        structs: pipeline.archived_struct_layouts(),
        class_kinds: pipeline.class_word_kinds(),
        constants: program.constants.clone(),
        // `-O size` keeps every call; `-O 0` and `-O 1` keep code as written.
        inline_runtime: matches!(pipeline.opt_level(), compiler::OptLevel::Standard | compiler::OptLevel::Aggressive),
        cow_report: false,
        stops: None,
        report_debug: Some({
            // What `-g` keeps (`-g0` nothing: a panic names no place and
            // no function). The native start is a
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
    match compiled_image(pipeline, &bodies, link, flags, &data) {
        Ok(image) => image,
        Err(e) => {
            eprintln!("error: {e}");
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

/// Whether an executable for `target` links the system library an
/// `extern "lib"` block names ([`common::SystemLibrary`]), so the linker
/// binds its functions: the C library always; a Windows system DLL on
/// Windows (the runtime links `kernel32` already); a macOS framework when
/// `cc` links on a Mac ([`framework_link_args`]). Any other is bound when
/// the program starts, from where the system keeps it, and is an error
/// when called on a system without it.
fn links_system_library(target: Target, lib: &str) -> bool {
    use crate::target::Os;
    let named = common::system_library(lib).or_else(|| common::system_library(&coil_cli::libraries::dload_request_stem(lib)));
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

/// What an AOT executable is made from: `bodies` with `__start`
/// (`coil_runtime::start_body`), and `program` as data only, whose `main`
/// is `__start` and whose startup is empty.
#[cfg(not(target_family = "wasm"))]
fn with_native_start(pipeline: &mut Pipeline, bodies: &[compiler::native_mir::NativeBody], program: &ArchivedProgram) -> (Vec<compiler::native_mir::NativeBody>, ArchivedProgram) {
    let ids = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    let start = match coil_runtime::start_body(bodies, &ids, &program.startup, program.main) {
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

/// Link `object`, which holds its runtime, with `cc`, or lld with the
/// target's kit. A host that cannot link one fails the package: the runner is
/// several times larger, so it is packaged only when asked for (`--no-aot`).
#[cfg(not(target_family = "wasm"))]
fn link_aot_executable(object: &[u8], link: &LinkInputs) -> Vec<u8> {
    // An Android kit links shared libraries only: an executable (a
    // test, a tool for `adb shell`) links with the NDK's clang in `CC`.
    let android_cc = link.target.os == crate::target::Os::Android && std::env::var_os("CC").is_some_and(|cc| !cc.is_empty());
    let linked = match coil_runtime_kit(link.target) {
        _ if android_cc => link_with_cc(object, link),
        Ok(None) => link_with_cc(object, link),
        Ok(Some(kit)) => link_with_lld(object, &kit, link),
        Err(e) => Err(e),
    };
    match linked {
        Ok(exe) => exe,
        Err(why) => {
            // Static libraries link only into an AOT executable.
            if !link.statics.is_empty() {
                eprintln!("error: {why}; `--link-static` needs the AOT executable");
            } else if !link.target.is_host() {
                eprintln!("error: {why}");
            } else {
                eprintln!("error: {why}; pass `--no-aot` to package the JIT runner instead");
            }
            exit(1);
        }
    }
}

/// [`aot_object`] with the runtime written in Coil, or why the program
/// cannot have it.
#[cfg(not(target_family = "wasm"))]
fn coil_runtime_object(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, package: &[u8], program: &ArchivedProgram) -> Result<coil_native::AotObject, String> {
    let all = with_coil_runtime(bodies, link, pipeline.memory(), pipeline.strategy_overrides())?;
    let bodies = &all[..];
    let object = aot_object(pipeline, bodies, link, package, program)?;
    if let Some(gaps) = coil_runtime_gaps(bodies, &object) {
        return Err(gaps);
    }
    Ok(object)
}

/// `bodies` with the runtime written in Coil's.
#[cfg(not(target_family = "wasm"))]
/// They run under `memory` and call its strategy's `hooks`.
pub(crate) fn with_coil_runtime(bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, memory: common::MemoryStrategy, hooks: &[&str]) -> Result<Vec<compiler::native_mir::NativeBody>, String> {
    let mut all = bodies.to_vec();
    // Past the program's labels, and its start's id ([`start_id`]).
    all.extend(coil_runtime::bodies(link.target.runtime(), start_id(bodies) + 1, memory, hooks, link.emit != Emit::Exe)?);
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
fn ios_refusal(emit: Emit, aot: bool) -> Option<String> {
    if !aot {
        return Some("an iOS app may not make executable memory, so `--no-aot` and `--runner` (the JIT) cannot be used for iOS; use `--emit lib`".to_string());
    }
    if !matches!(emit, Emit::Lib | Emit::Obj) {
        return Some(
            "an iOS app is linked and signed in Xcode: use `--emit lib` (`aarch64-apple-ios` for devices, `aarch64-apple-ios-sim` for the simulator) and add the library and its header to the Xcode project".to_string(),
        );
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

/// What links an object for `target`, which holds its runtime: the target's
/// kit, or a C compiler (`None`: the host's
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
        Ok(kit) => Ok(Some(kit)),
        Err(_) if std::env::var_os("CC").is_some_and(|cc| !cc.is_empty()) => Ok(None),
        Err(e) => Err(format!("{e}; or set `CC` to a C compiler for that target")),
    }
}

/// What the object needs that the runtime written in Coil does not have, as
/// the error that stops the package (`None`: nothing). A body with no
/// native code stops it too.
#[cfg(not(target_family = "wasm"))]
fn coil_runtime_gaps(bodies: &[compiler::native_mir::NativeBody], object: &coil_native::AotObject) -> Option<String> {
    let names: Vec<&str> = bodies.iter().map(|b| b.name.as_str()).collect();
    let surface = match coil_native::runtime_surface::runtime_imports(&object.bytes, &names) {
        Ok(s) => s,
        Err(e) => return Some(e),
    };
    gap_report(&surface, &object.host_calls, &object.refused)
}

/// `--emit obj` and `--emit lib`: write what the caller's own link takes,
/// and say how to link it.
#[cfg(not(target_family = "wasm"))]
fn write_linkable(pipeline: &mut Pipeline, built: &Built, link: &LinkInputs, output: &str) {
    // Another target's object needs no kit to be written, only to be
    // linked: without one, say where it comes from.
    let mut kit_missing = None;
    let ios = link.target.os == crate::target::Os::Ios;
    // Xcode, or the platform's own tools, link it.
    let kit = if ios || link.target.custom.is_some() { Ok(None) } else { coil_runtime_kit(link.target) };
    let kit = kit.unwrap_or_else(|e| {
        kit_missing = Some(e);
        None
    });
    let bytes = match link.emit {
        Emit::Lib => static_library(&built.object, link.target),
        Emit::Shared => match &kit_missing {
            // A shared library is linked here: it needs the kit, or `CC`.
            Some(why) => Err(why.clone()),
            None => {
                let name = Path::new(output).file_name().and_then(|n| n.to_str()).unwrap_or("libcoil.so");
                shared_library(&built.object, kit.as_ref(), link, name, &built.exports)
            }
        },
        _ => Ok(built.object.clone()),
    };
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => fail_and_exit(pipeline, ErrorCode::IoError, e),
    };
    if let Err(e) = fs::write(output, &bytes) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write `{output}`: {e}"));
    }
    let header = header_path(Path::new(output));
    if let Err(e) = fs::write(&header, &built.header) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write `{}`: {e}", header.display()));
    }
    // The runtime written in Coil reaches a system it has no layer of its
    // own for through the functions this header declares.
    let platform = link.target.os == crate::target::Os::Other;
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
        built.functions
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
    if link.target.custom.is_some() {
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
        let objects: Vec<PathBuf> = std::iter::once(PathBuf::from(output)).chain(link.statics.iter().map(|s| s.path.clone())).chain(link.shared.iter().map(|s| s.path.clone())).collect();
        let lld = crate::target::find_lld().map_or_else(|_| "ld.lld".to_string(), |p| p.display().to_string());
        let args = crate::target::lld_args(link.target, kit, &objects, Path::new(&format!("app{}", link.target.exe_suffix())), crate::target::LldOutput::Exe, None, &[]);
        eprintln!("link it with: {lld} {}", args.join(" "));
        return;
    }
    let statics: Vec<String> = link.statics.iter().map(|s| s.path.display().to_string()).collect();
    let files: Vec<PathBuf> = link.shared.iter().map(|s| s.path.clone()).collect();
    let shared = shared_cc_args(link.target, &link.shared, &files);
    let line = [vec!["cc".to_string(), output.to_string()], statics, shared, vec!["-o".to_string(), "app".to_string()], link.target.cc_system_libs().iter().map(|l| (*l).to_string()).collect()].concat();
    eprintln!("link it with: {}", line.join(" "));
}

/// What a shared library (`--emit shared`) exports: the program's `extern
/// fn`s, and `main` when the program has one, else the embedding API,
/// which a library defines only without a `main`. Every other symbol, the
/// runtime's included, stays inside it.
#[cfg(not(target_family = "wasm"))]
fn shared_exports(exports: &[common::ExportedFn], main: bool) -> Vec<String> {
    let mut names: Vec<String> = exports.iter().map(|x| x.symbol.clone()).collect();
    if main {
        names.push("main".to_string());
    } else {
        names.push("coil_runtime_new".to_string());
        names.extend(common::RUNTIME_EMBED_ENTRIES.iter().map(|&(symbol, _, _)| symbol.to_string()));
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
const PLATFORM_HEADER: &str = include_str!("../compiler/src/prelude/coil_platform.h");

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

/// How a package's executable is made.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkInputs {
    /// Link native code for the program (an AOT executable); `false` with
    /// `--no-aot` or `--runner` (the runner maps the program's code), and
    /// for a program this process runs.
    pub aot: bool,
    /// `--threads`: Emscripten's web workers.
    pub threads: bool,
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

/// `cc OBJECT STATIC-LIBS -o EXE LINK-ARGS` with the system libraries the
/// runtime needs.
#[cfg(not(target_family = "wasm"))]
fn link_with_cc(object: &[u8], link: &LinkInputs) -> Result<Vec<u8>, String> {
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

/// A static library of `object`, which holds its runtime (`ar`, or `AR`; see
/// [`archiver`]).
#[cfg(not(target_family = "wasm"))]
fn static_library(object: &[u8], target: Target) -> Result<Vec<u8>, String> {
    let dir = link_dir()?;
    let obj = dir.join("coil_program.o");
    let lib = dir.join("libprogram.a");
    let out = (|| {
        fs::write(&obj, object).map_err(|e| format!("cannot write `{}`: {e}", obj.display()))?;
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
pub fn shared_links(target: Target, lock: &NativeLock, natives: &[FfiNative], externs: &[(String, String)], statics: &[StaticLink], pins: &[(String, String)]) -> Result<Vec<SharedLink>, String> {
    let mut out: Vec<SharedLink> = Vec::new();
    if !target.links_shared_libraries() {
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

/// `coil package` for a wasm target: `program` as one `.wasm` of compiled
/// code on the runtime written in Coil (`docs/internals/wasm.md`,
/// "Packaged programs"). For `wasm32-unknown-emscripten` it comes with
/// Emscripten's JavaScript, and a page when `output` names one.
#[cfg(not(target_family = "wasm"))]
fn package_wasm(pipeline: &mut Pipeline, program: &ArchivedProgram, bodies: &[compiler::native_mir::NativeBody], link: &LinkInputs, output: &str, mut built: Built, cache: Option<Cache>) {
    let triple = link.target.triple;
    let wasm_coil::Packaged { module, script, compiled, runtime, c } = match wasm_coil::module(pipeline, bodies, program, link) {
        Ok(m) => m,
        Err(gaps) => {
            eprintln!("error: the program cannot be packaged for {triple}; it needs:");
            for gap in gaps.lines() {
                eprintln!("  {gap}");
            }
            exit(1);
        }
    };
    (built.object, built.functions, built.runtime) = (module, compiled as u32, runtime as u32);
    write_wasm(pipeline, &built, script.as_deref(), link, output);
    // The C a module holds comes from files and tools the cache does not see.
    if !c && let Some(cache) = cache {
        cache.store(pipeline, &built);
    }
}

/// Write the module in `built`, with Emscripten's `script` that loads it.
#[cfg(not(target_family = "wasm"))]
fn write_wasm(pipeline: &mut Pipeline, built: &Built, script: Option<&str>, link: &LinkInputs, output: &str) {
    let triple = link.target.triple;
    let emscripten = triple == crate::package_wasm::EMSCRIPTEN;
    if built.uses_ffi && link.statics.is_empty() && (link.args.is_empty() || !emscripten) && !built.externs.iter().any(|(stem, _)| coil_cli::libraries::is_libc_alias(stem) || stem == "m") {
        eprintln!("note: this program uses FFI; on {triple} an FFI call fails unless `--link-static` links its library into the module{}", if emscripten { " (or a `--link-arg` names an Emscripten port, such as `-sUSE_SDL=3`)" } else { "" });
    }
    let written = match script {
        None => fs::write(output, &built.object).map_err(|e| format!("cannot write packaged output `{output}`: {e}")),
        Some(script) => write_emscripten(Path::new(output), script, &built.object),
    };
    if let Err(msg) = written {
        fail_and_exit(pipeline, ErrorCode::IoError, msg);
    }
    let _ = pipeline.finish_reporting();
    eprintln!("packaged `{output}` for {triple} ({} bytes; {} program and {} runtime functions)", built.object.len(), built.functions, built.runtime);
}

/// What a wasm package cannot be asked for: a module loads no native
/// library, and it is neither linked nor run by a runner.
fn wasm_refusal(target: Target, natives: &[FfiNative], runner: Option<&Path>, link: &LinkInputs) -> Option<String> {
    let triple = target.triple;
    let refuse = |what: &str, why: &str| Some(format!("{what} cannot be used with `--target {triple}`: {why}"));
    if runner.is_some() || !link.aot {
        return refuse("`--no-aot` and `--runner`", "a WebAssembly module is always the program's compiled code");
    }
    if !natives.is_empty() {
        return refuse("`--ffi-native`", "a WebAssembly module loads no native libraries");
    }
    if link.emit != Emit::Exe {
        return Some(format!("`--emit` needs native code, which `--target {triple}` does not have"));
    }
    if link.target_cpu != common::TargetCpu::Baseline {
        return Some("`--target-cpu` sets the CPU of native code; a wasm package has none".to_string());
    }
    None
}

/// Write an Emscripten package for `output` (`EmscriptenFiles`): the module,
/// the `script` emcc wrote loading it by its new name, and the page.
#[cfg(not(target_family = "wasm"))]
fn write_emscripten(output: &Path, script: &str, module: &[u8]) -> Result<(), String> {
    let files = crate::package_wasm::EmscriptenFiles::of(output);
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
    // Emscripten's script names the module it was linked with.
    let Some(linked) = ["coil-web.wasm", "coil-web-threads.wasm"].into_iter().find(|l| script.contains(l)) else {
        return Err("the Emscripten script does not load its module by a name `coil` knows".to_string());
    };
    let script = script.replace(linked, &name(&files.module));
    // The script of a program with threads makes the shared memory the module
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

/// What the rest of `coil package` needs of the program's compile: its code
/// for the target, and what it links. The package cache
/// (`docs/internals/build-cache.md`) keeps it, so a program that did not
/// change is only linked again.
#[derive(Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
struct Built {
    /// Whether it calls C, and the libraries it opens by name.
    uses_ffi: bool,
    libraries: Vec<String>,
    /// Each C function it declares: library and symbol.
    externs: Vec<(String, String)>,
    /// Whether it has a `main`.
    main: bool,
    /// What a shared library exports ([`shared_exports`]) and the C header,
    /// for `--emit`.
    exports: Vec<String>,
    header: String,
    /// The hooks its memory strategy overrides.
    hooks: Vec<String>,
    /// The libraries `object` was compiled to find ([`Built::found`]).
    found: String,
    /// The object to link, the image the runner maps (`--no-aot`), or the
    /// wasm module.
    object: Vec<u8>,
    /// How many functions of the program and, in a wasm module, of the
    /// runtime `object` has.
    functions: u32,
    runtime: u32,
}

impl Built {
    /// All but the code of the program `pipeline` just compiled.
    fn of(pipeline: &Pipeline, bodies: &[compiler::native_mir::NativeBody], program: &ArchivedProgram) -> Self {
        let (uses_ffi, libraries) = compiler::native_mir::ffi_use(bodies, &program.strings);
        Built {
            uses_ffi,
            libraries,
            externs: pipeline.extern_symbols(),
            main: program.main.is_some(),
            hooks: pipeline.strategy_overrides().iter().map(|h| h.to_string()).collect(),
            ..Default::default()
        }
    }

    /// What `--emit` writes for a host beside the code.
    #[cfg(not(target_family = "wasm"))]
    fn export(&mut self, pipeline: &Pipeline, output: &str) {
        let exports = pipeline.exports();
        self.header = c_header(&header_path(Path::new(output)), &exports, &pipeline.archived_struct_layouts());
        self.exports = shared_exports(&exports, self.main);
    }

    /// The program's native libraries, and `link` with those it links by
    /// name.
    fn links(&self, pipeline: &Pipeline, natives: &[FfiNative], link: &LinkInputs) -> Result<(NativeLock, LinkInputs), String> {
        let lock = build_native_lock(link.target, natives, &self.libraries, &link.statics)?;
        let mut link = link.clone();
        if link.aot {
            link.shared = shared_links(link.target, &lock, natives, &self.externs, &link.statics, &pipeline.dload_native_pins())?;
            link.args.extend(framework_link_args(link.target, &self.externs));
        }
        Ok((lock, link))
    }

    /// What the code depends on past the program and the flags: the payload
    /// lists `lock`, and a function of a library linked by name is bound by
    /// the linker.
    fn found(lock: &NativeLock, link: &LinkInputs) -> String {
        format!("{}{:?}", lock.to_json(), link.shared.iter().map(|s| &s.stem).collect::<Vec<_>>())
    }

    fn flags(&self) -> u32 {
        if self.uses_ffi { PACKAGE_FLAG_USES_FFI } else { 0 }
    }
}

/// A package's entry in the package cache.
pub struct Cache<'a> {
    entry: crate::BuildCache,
    filename: &'a str,
}

impl<'a> Cache<'a> {
    /// The entry for packaging `filename` with `options` (what changes its
    /// compile, `None` with the cache off) as `link` says.
    pub fn new(options: Option<&str>, filename: &'a str, output: &str, link: &LinkInputs) -> Option<Self> {
        #[cfg(not(target_family = "wasm"))]
        let host = coil_native::image_fingerprint().ok()?;
        #[cfg(target_family = "wasm")]
        let host = "";
        let options = format!(
            "{:?}",
            (
                options?,
                (link.aot, link.threads, link.emit),
                link.statics.iter().map(|s| &s.stem).collect::<Vec<_>>(),
                // Only an executable that keeps its symbols has DWARF, and
                // the header is named after the output.
                link.strip == StripSymbols::None,
                (link.emit != Emit::Exe).then_some(output),
                (&link.target_cpu, link.target, host),
            )
        );
        Some(Self { entry: crate::BuildCache::of_package(&options, filename)?, filename })
    }

    /// The kept package and the diagnostics of its compile.
    fn load(&self) -> Option<(Built, Vec<u8>)> {
        let hit = self.entry.load()?;
        let mut bytes = rkyv::util::AlignedVec::<16>::with_capacity(hit.archive.len());
        bytes.extend_from_slice(&hit.archive);
        Some((rkyv::from_bytes::<Built, rkyv::rancor::Error>(&bytes).ok()?, hit.report))
    }

    /// Keep `built`. After the output is written: a new file beside a source
    /// is a change to what the entry lists.
    fn store(&self, pipeline: &Pipeline, built: &Built) {
        if let Ok(bytes) = rkyv::to_bytes::<rkyv::rancor::Error>(built) {
            self.entry.store(pipeline, self.filename, &bytes);
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub fn cmd_package(
    pipeline: &mut Pipeline,
    filename: &str,
    output: &str,
    runner: Option<&Path>,
    natives: &[FfiNative],
    check_native: bool,
    link: &LinkInputs,
    cache: Option<Cache>,
) {
    let aot = link.aot;
    let target = link.target;
    let wasi = target.is_wasm();
    if target.os == crate::target::Os::Ios
        && let Some(why) = ios_refusal(link.emit, aot)
    {
        fail_and_exit(pipeline, ErrorCode::IoError, why);
    }
    if let Some(custom) = target.custom
        && let Some(why) = custom_refusal(custom, link.emit, aot)
    {
        fail_and_exit(pipeline, ErrorCode::IoError, why);
    }
    // An object, which holds its runtime, needs only a C compiler to link.
    if !aot && !target.is_host() && target.cross.is_none() && !wasi {
        fail_and_exit(pipeline, ErrorCode::IoError, only_on_its_host(target));
    }
    if link.emit != Emit::Exe && !aot {
        fail_and_exit(pipeline, ErrorCode::IoError, "`--emit` needs native code; it cannot be used with `--no-aot` or `--runner`".to_string());
    }
    if wasi && let Some(why) = wasm_refusal(target, natives, runner, link) {
        fail_and_exit(pipeline, ErrorCode::IoError, why);
    }
    #[cfg(target_family = "wasm")]
    if wasi {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("a package for `{target}` needs a native host"));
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
    if link.emit == Emit::Shared && !matches!(target.os, crate::target::Os::Linux | crate::target::Os::Android) {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("`--emit shared` links an ELF shared library, for Linux and Android; for `{target}` use `--emit lib` and link it yourself"));
    }
    if !aot && !link.statics.is_empty() {
        fail_and_exit(
            pipeline,
            ErrorCode::IoError,
            "`--link-static` links into the AOT executable; it cannot be used with `--no-aot` or `--runner`".to_string(),
        );
    }
    // The kept package, if it was compiled to find the libraries as they are.
    let kept = cache.as_ref().and_then(Cache::load).and_then(|(built, report)| {
        if wasi {
            return Some((built, report, NativeLock { os: String::new(), arch: String::new(), entries: Vec::new() }, link.clone()));
        }
        let (lock, link) = built.links(pipeline, natives, link).ok()?;
        (built.found == Built::found(&lock, &link)).then_some((built, report, lock, link))
    });
    let (mut built, native_lock, link, compiled) = if let Some((built, report, lock, link)) = kept {
        crate::end_compile_progress();
        crate::repeat_report(&report);
        if std::env::var_os("COIL_NATIVE_STATS").is_some() {
            eprintln!("native: code from the package cache");
        }
        #[cfg(not(target_family = "wasm"))]
        if wasi {
            write_wasm(pipeline, &built, None, &link, output);
            return;
        }
        (built, lock, link, None)
    } else {
        // Both kinds of executable are made from this compile's MIR.
        #[cfg(not(target_family = "wasm"))]
        {
            pipeline.set_runs_mir();
            compiler::native_mir::start_native_capture();
            // A wasm package's tuples are objects: it has no `$words` twins.
            compiler::native_mir::set_wide_twins(!wasi);
        }
        // Nor is a loop split across workers there.
        if wasi {
            pipeline.set_auto_par(false);
        }
        let program = compile_program(pipeline, filename);
        // Notes below and errors go to a clean line.
        crate::end_compile_progress();
        let program = match program {
            Ok(p) => p,
            Err(()) => {
                let _ = pipeline.finish_reporting();
                exit(1);
            }
        };
        let bodies = compiler::native_mir::take_native_capture();
        let mut built = Built::of(pipeline, &bodies, &program);
        #[cfg(not(target_family = "wasm"))]
        if link.emit != Emit::Exe {
            built.export(pipeline, output);
        }
        #[cfg(not(target_family = "wasm"))]
        if wasi {
            package_wasm(pipeline, &program, &bodies, link, output, built, cache);
            return;
        }
        let (lock, link) = match built.links(pipeline, natives, link) {
            Ok(links) => links,
            Err(msg) => fail_and_exit(pipeline, ErrorCode::IoError, msg),
        };
        built.found = Built::found(&lock, &link);
        (built, lock, link, Some((bodies, program)))
    };
    let link = &link;
    let uses_ffi = built.uses_ffi;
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

    if check_native && uses_ffi && !target.is_host() {
        eprintln!("note: `--check-native` looks for libraries on this machine; skipped for `{target}`");
    }
    #[cfg(not(target_family = "wasm"))]
    if check_native && uses_ffi && target.is_host() {
        let base_dir = Path::new(filename).parent().filter(|p| !p.as_os_str().is_empty());
        let gate = coil_host::pipeline_dload_gate(pipeline);
        let search = pipeline.ffi_search_path_bufs();
        // A library linked statically has no file to find on the target.
        let linked = |name: &str| link.statics.iter().any(|l| l.stem == coil_cli::libraries::dload_request_stem(name));
        for name in built.libraries.iter().filter(|n| !linked(n)) {
            if let Err(e) = coil_cli::libraries::resolve_library(name, base_dir, &search, &gate) {
                fail_and_exit(pipeline, ErrorCode::IoError, format!("packaging check failed for `{name}`: {e}"));
            }
        }
    }

    if link.emit == Emit::Exe && aot && !built.main {
        fail_and_exit(pipeline, ErrorCode::IoError, format!("`{filename}` has no `main`, which an executable starts with; `--emit lib` makes a library"));
    }
    #[cfg(not(target_family = "wasm"))]
    {
        note_unused_hooks(&built.hooks.iter().map(String::as_str).collect::<Vec<_>>());
        for s in &link.statics {
            if !built.externs.iter().any(|(lib, _)| dload_request_stem(lib) == s.stem) {
                eprintln!("warning: `--link-static {}`: no `extern \"{}\"` block declares a function", s.path.display(), s.stem);
            }
        }
    }
    let kept = compiled.is_none();
    if let Some((bodies, program)) = compiled {
        if aot {
            #[cfg(not(target_family = "wasm"))]
            {
                // An AOT executable starts in its own code: `__start` runs the
                // startup and `main`, and the payload is data only.
                let (bodies, _) = with_native_start(pipeline, &bodies, &program);
                let lock = (!native_lock.entries.is_empty()).then(|| native_lock.to_json());
                let package = linked_package(&[], lock.as_deref().map(str::as_bytes), built.flags(), ARCHIVE_VERSION);
                match coil_runtime_object(pipeline, &bodies, link, &package, &program) {
                    Ok(object) => (built.object, built.functions) = (object.bytes, object.compiled.len() as u32),
                    // Nothing falls back, to the JIT runner neither.
                    Err(e) => {
                        eprintln!("error: {e}");
                        exit(1);
                    }
                }
            }
        } else {
            // The runner maps code compiled here.
            built.object = runner_image(pipeline, &bodies, link, built.flags(), &program);
        }
    }
    let store = |pipeline: &Pipeline| {
        if let Some(cache) = cache.as_ref().filter(|_| !kept) {
            cache.store(pipeline, &built);
        }
    };
    // The executable the payload goes on: one linked from native code for
    // the program, or the JIT runner (`--no-aot`, `--runner`).
    #[cfg(not(target_family = "wasm"))]
    if link.emit != Emit::Exe {
        write_linkable(pipeline, &built, link, output);
        store(pipeline);
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    if aot {
        let packaged = link_aot_executable(&built.object, link);
        if let Err(e) = fs::write(output, &packaged) {
            fail_and_exit(pipeline, ErrorCode::IoError, format!("cannot write packaged output `{}`: {e}", output));
        }
        make_executable(Path::new(output));
        store(pipeline);
        if let Err(e) = pipeline.finish_reporting() {
            pipeline.emit_spanless_warning(ErrorCode::IoError, format!("failed to flush diagnostics: {e}"));
            let _ = pipeline.finish_reporting();
        }
        eprintln!(
            "packaged `{}` for {} ({} bytes; native code for {} functions)",
            output,
            target.triple,
            packaged.len(),
            built.functions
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

    let lock_json = if native_lock.entries.is_empty() {
        None
    } else {
        Some(native_lock.to_json())
    };
    let packaged = append_package_payload_with_natives(
        &runner_bytes,
        &built.object,
        lock_json.as_deref().map(|s| s.as_bytes()),
        built.flags(),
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
    store(pipeline);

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
