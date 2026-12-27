//! `coil package --target wasm32-wasip1 --runtime coil`: one standalone
//! module of compiled code on the runtime written in Coil, with no Rust
//! runtime and no interpreter in it (`docs/internals/wasm.md`, "On the
//! runtime written in Coil"). What the program needs that the module
//! cannot have stops the package with the list; nothing falls back.
use std::collections::{BTreeSet, HashMap};

use compiler::Pipeline;
use compiler::native_mir::NativeBody;
use common::ArchivedProgram;

use super::{LinkInputs, coil_runtime, start_id, with_native_start};

/// A packaged program: its module, Emscripten's script that loads it, and
/// how many bodies of the program and the runtime it has.
pub(super) struct Packaged {
    pub module: Vec<u8>,
    pub script: Option<String>,
    pub compiled: usize,
    pub runtime: usize,
}

/// The module for the program just compiled, or what it lacks.
pub(super) fn module(pipeline: &mut Pipeline, bodies: &[NativeBody], program: &ArchivedProgram, link: &LinkInputs) -> Result<Packaged, String> {
    let (all, _data) = with_native_start(pipeline, bodies, program);
    let hooks = pipeline.strategy_overrides();
    let threads = link.threads || link.target.triple == crate::package_wasm::THREADS;
    // Emscripten's module has the WASI functions (scripts/wasm/web_base.c).
    let target = crate::target::Target::parse(if threads { crate::package_wasm::THREADS } else { crate::package_wasm::TRIPLE })?;
    let runtime = coil_runtime::bodies(target, start_id(bodies) + 1, pipeline.memory(), hooks, false)?;
    let mut debug = pipeline.program_debug_full();
    let mut pcs: HashMap<String, u32> = debug.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    pcs.insert(coil_native::START_NAME.to_string(), start_id(bodies));
    // Past every other body: the symbols stay sorted by id.
    debug.fn_symbols.push(common::FnDebugSym { name: coil_native::START_NAME.to_string(), body_id: start_id(bodies) });
    let rt = coil_native::coil_rt_state();
    let layout = coil_wasm::coil_rt::RtLayout {
        classes_at: rt.classes_at,
        max_classes: rt.max_classes,
        tail: rt.tail,
        options_at: rt.options_at,
        born_at: rt.born_at,
        task_main: rt.task_main,
        cycles_at: rt.cycles_at,
        threads_at: rt.threads_at,
        structs_at: rt.structs_at,
        linked_at: rt.linked_at,
        thunks_at: rt.thunks_at,
        trace_sites: rt.trace_sites,
        global_bytes: rt.global_bytes,
        class_slots: rt.class_slots,
    };
    // The C it calls: the C library's functions (`extern "c"`, `extern "m"`)
    // and those of the libraries `--link-static` names.
    let externs = pipeline.extern_symbols();
    let statics: Vec<&str> = link.statics.iter().map(|s| s.stem.as_str()).collect();
    let web = link.target.os == crate::target::Os::Emscripten;
    // On Emscripten a library can come from a `--link-arg` too (a port:
    // `-sUSE_SDL=3`), so each C function the program calls is linked.
    let called: BTreeSet<&str> = bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| if let compiler::native_mir::MirInst::ExternCall { sig, .. } = i { Some(sig.symbol.as_str()) } else { None })
        .collect();
    let (functions, others): (Vec<(String, String)>, Vec<_>) = externs
        .into_iter()
        .partition(|(stem, symbol)| statics.contains(&stem.as_str()) || machine::is_libc_alias(stem) || stem == "m" || web && called.contains(symbol.as_str()));
    let mut script = None;
    // A library none of whose functions it calls adds nothing.
    let c_module = if web {
        // Emscripten's own is always there.
        let symbols: Vec<String> = functions.iter().map(|f| f.1.clone()).collect();
        let libraries: Vec<std::path::PathBuf> = link.statics.iter().map(|s| s.path.clone()).collect();
        let (module, js) = crate::package_wasm::web_module(threads, &libraries, &link.args, &symbols)?;
        script = Some(js);
        Some(module)
    } else if functions.is_empty() {
        None
    } else if threads {
        return Err(format!("C libraries, which cannot be linked into a `--target {}` program yet (#3519): package it for wasm32-wasip1", link.target.triple));
    } else {
        let mut names = coil_wasm::coil_rt::c_exports();
        names.extend(functions.iter().map(|f| f.1.clone()));
        let libraries: Vec<std::path::PathBuf> = link.statics.iter().map(|s| s.path.clone()).collect();
        Some(crate::package_wasm::link_c(&libraries, &link.args, &names)?)
    };
    let input = coil_wasm::coil_rt::Input {
        program: &all,
        pcs: &pcs,
        start: coil_native::START_NAME,
        runtime: &runtime,
        strings: &program.strings,
        constants: &program.constants,
        class_kinds: &pipeline.class_word_kinds(),
        options: pipeline.memory_options(),
        debug: &debug,
        custom_strategy: pipeline.registered_strategy().is_some(),
        memory: pipeline.memory(),
        cycles: coil_native::may_cycle(&all),
        exports: &pipeline.exports(),
        structs: &pipeline.archived_struct_layouts(),
        c: c_module.as_ref().map(|module| coil_wasm::coil_rt::C { module, web, functions: &functions, uncalled: if web { &others } else { &[] } }),
        threads,
        layout,
    };
    let out = coil_wasm::coil_rt::build(&input)?;
    Ok(Packaged { module: out.module, script, compiled: out.program, runtime: out.runtime })
}
