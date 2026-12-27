//! A program compiled for this process: its code and the runtime written in
//! Coil in memory, as `coil package` links them
//! (docs/internals/coil-runtime-aot.md, "On the JIT"). `coil FILE`, `coil
//! run X.ccoil` and `coil debug` run it.
use std::collections::HashMap;
use std::path::PathBuf;

use compiler::native_mir::NativeBody;

/// What native code for a program is made from, besides its bodies.
pub struct Inputs {
    /// Function name to body id, with the native start's.
    pub pcs: HashMap<String, u32>,
    /// The `extern` functions the code binds, as `(stem, symbol)`.
    pub linked: Vec<(String, String)>,
    /// They are every one the program declares.
    pub all_linked: bool,
    /// The ones among them whose library the process that maps the code
    /// opens, by the library's name in the program: none in an executable
    /// `coil package` links.
    pub opened: Vec<(String, String)>,
    pub entry: coil_native::AotEntryPoints,
}

/// A program as its archive holds it, for [`prepare`].
pub struct Program<'a> {
    pub startup: &'a [common::StartupOp],
    pub main: Option<u32>,
    pub memory: common::MemoryStrategy,
    pub memory_options: common::MemoryOptions,
    pub strategy_hooks: Vec<&'a str>,
    pub externs: &'a [(String, String)],
    pub exports: Vec<common::ExportedFn>,
    pub debug: common::ProgramDebug,
    pub strings: &'a [String],
    pub constants: &'a [u64],
    pub struct_layouts: &'a [common::CStructLayout],
    pub class_word_kinds: &'a [common::ClassWordKinds],
}

/// The body id of a program's native start: past every body's of the
/// program.
pub fn start_id(bodies: &[NativeBody]) -> u32 {
    bodies.iter().filter(|b| !common::is_runtime_body(&b.name)).filter_map(|b| b.entry).map(|l| l.0 + 1).max().unwrap_or(0) + 1
}

/// Whether a strategy's `hooks` hand out the program's buffers.
pub fn has_byte_hooks(hooks: &[&str]) -> bool {
    hooks.iter().any(|h| h.ends_with("::alloc_bytes"))
}

/// Say which of the strategy's hooks the runtime written in Coil never calls.
pub fn note_unused_hooks(hooks: &[&str]) {
    let none: Vec<String> = hooks.iter().filter(|h| !compiler::macros::RT_HOOKS.iter().any(|(name, _)| h.rsplit("::").next() == Some(name))).map(|h| format!("`{h}`")).collect();
    if !none.is_empty() {
        eprintln!("note: the Coil runtime never calls the strategy's {}: its heap has no old space and gives no pages back", none.join(", "));
    }
}

/// Where this process has the functions of an `extern "lib"` block.
#[derive(PartialEq)]
enum Library {
    /// Among its own: the C library's.
    Own,
    /// In a library it opens.
    Opened,
    /// Nowhere: another system's library. A call of one is an error.
    Other,
}

fn library(name: &str) -> Library {
    let system = common::system_library(name).or_else(|| common::system_library(&coil_cli::libraries::dload_request_stem(name)));
    match system {
        Some(common::SystemLibrary::C) => Library::Own,
        Some(common::SystemLibrary::WindowsDll(_)) if !cfg!(windows) => Library::Other,
        Some(common::SystemLibrary::Framework(_)) if !cfg!(target_os = "macos") => Library::Other,
        _ => Library::Opened,
    }
}

/// The bodies of `program` with its native start and the runtime's, and what
/// native code for them is made from.
pub fn prepare(mut bodies: Vec<NativeBody>, mut pcs: HashMap<String, u32>, program: &Program<'_>) -> Result<(Vec<NativeBody>, Inputs), String> {
    let failed = |e: String| format!("native start failed ({e})");
    let start = coil_runtime::start_body(&bodies, &pcs, program.startup, program.main).map_err(failed)?;
    let id = start_id(&bodies);
    bodies.push(start);
    // A program compiled with a body per test case starts each of them too,
    // from the same module.
    let cases = coil_runtime::case_starts(&bodies, &pcs, program.startup).map_err(failed)?;
    let first = pcs.values().max().map_or(0, |&m| m + 1).max(id + 1);
    for (case, pc) in cases.into_iter().zip(first..) {
        pcs.insert(case.name.clone(), pc);
        bodies.push(case);
    }
    pcs.insert(coil_native::START_NAME.to_string(), id);
    let hooks = &program.strategy_hooks;
    note_unused_hooks(hooks);
    let host = coil_runtime::Target { triple: coil_runtime::HOST_TRIPLE, facts: None };
    // Past the program's labels, and its start's id.
    bodies.extend(coil_runtime::bodies(host, start_id(&bodies) + 1, program.memory, hooks, false)?);
    let mut debug = program.debug.clone();
    debug.fn_symbols.push(common::FnDebugSym { name: coil_native::START_NAME.to_string(), body_id: id });
    let entry = coil_native::AotEntryPoints {
        // A file with no `main` still initializes its statics.
        main: true,
        exports: program.exports.clone(),
        debug: None,
        target_cpu: common::TargetCpu::Native,
        target: None,
        byte_hooks: has_byte_hooks(hooks),
        memory_options: program.memory_options,
        report_debug: Some(debug),
        strings: program.strings.to_vec(),
        constants: program.constants.to_vec(),
        structs: program.struct_layouts.to_vec(),
        class_kinds: program.class_word_kinds.to_vec(),
        // An archive's MIR is optimized as it was built: take the runtime's
        // small bodies in place, as an optimized package does.
        inline_runtime: true,
        cow_report: false,
        stops: None,
    };
    let opened = program.externs.iter().filter(|(lib, _)| library(lib) == Library::Opened).cloned().collect();
    let linked: Vec<_> = program
        .externs
        .iter()
        .filter(|(lib, _)| library(lib) != Library::Other)
        .map(|(lib, symbol)| (coil_cli::libraries::dload_request_stem(lib), symbol.clone()))
        .collect();
    let all_linked = linked.len() == program.externs.len();
    Ok((bodies, Inputs { pcs, linked, all_linked, opened, entry }))
}

/// Opens the libraries of a program next to `base` or in `search` for its
/// code to call, as `gate` allows.
pub fn opener(gate: coil_cli::libraries::DloadGate, base: Option<PathBuf>, search: Vec<PathBuf>) -> impl FnMut(&str, &str) -> Result<usize, String> {
    let mut libraries = coil_cli::libraries::OpenLibraries::new(gate, base, search);
    move |library, symbol| libraries.symbol(library, symbol)
}

/// The linked package of `bodies`, whose code uses the program's `strings`.
pub fn package(bodies: &[NativeBody], strings: &[String]) -> Vec<u8> {
    let (uses_ffi, _) = compiler::native_mir::ffi_use(bodies, strings);
    common::linked_package(&[], None, if uses_ffi { common::PACKAGE_FLAG_USES_FFI } else { 0 }, common::ARCHIVE_VERSION)
}

/// Why the program in `jit` does not run: it names what neither it nor this
/// process has.
pub fn missing(jit: &coil_native::CoilJit) -> Option<String> {
    // A runtime entry with no Coil body, or a C function this process does
    // not have.
    let (runtime, c): (Vec<&String>, Vec<&String>) = jit.unbound.iter().partition(|s| coil_native::runtime_surface::is_runtime_symbol(s));
    let surface: coil_native::runtime_surface::Surface = runtime.into_iter().map(|s| (s.clone(), std::iter::once("native code".to_string()).collect())).collect();
    if let Some(why) = gap_report(&surface, &jit.host_calls, &jit.refused) {
        return Some(why);
    }
    // First: a function of a library that is not there is also one this
    // process does not have.
    if !jit.unopened.is_empty() {
        return Some(jit.unopened.join("; "));
    }
    if !c.is_empty() {
        let names: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
        return Some(format!("the program calls C functions this process does not have: {}", names.join(", ")));
    }
    None
}

/// The error that stops a program on the runtime written in Coil, from the
/// runtime symbols its code names with no Coil body (`surface`), the host
/// natives it calls (`host_calls`, the ones with no body count) and the
/// bodies native code refused. `None`: nothing stops it.
pub fn gap_report(surface: &coil_native::runtime_surface::Surface, host_calls: &[(u16, String)], refused: &[(String, String)]) -> Option<String> {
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
    if surface.is_empty() && hosts.is_empty() {
        let lines: Vec<String> = refused.iter().map(|(name, reason)| format!("`{name}` has no native code: {reason}")).collect();
        return Some(lines.join("\nerror: "));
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
