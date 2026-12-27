//! `coil package --target wasm32-wasip1 --runtime coil`: one standalone
//! module of compiled code on the runtime written in Coil, with no Rust
//! runtime and no interpreter in it (`docs/internals/wasm.md`, "On the
//! runtime written in Coil"). What the program needs that the module
//! cannot have stops the package with the list; nothing falls back.
use std::collections::HashMap;

use compiler::Pipeline;
use compiler::native_mir::NativeBody;
use common::ArchivedProgram;

use super::{LinkInputs, coil_runtime, start_id, with_native_start};

/// The module for the program just compiled, or what it lacks.
pub(super) fn module(pipeline: &mut Pipeline, bodies: &[NativeBody], program: &ArchivedProgram, link: &LinkInputs) -> Result<(Vec<u8>, usize, usize), String> {
    let (all, _data) = with_native_start(pipeline, bodies, program);
    let hooks = pipeline.strategy_overrides();
    let runtime = coil_runtime::bodies(link.target, start_id(bodies) + 1, pipeline.memory(), hooks, false)?;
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
    let functions: Vec<(String, String)> = externs.into_iter().filter(|(stem, _)| statics.contains(&stem.as_str()) || machine::is_libc_alias(stem) || stem == "m").collect();
    // A library none of whose functions it calls adds nothing.
    let c_module = if functions.is_empty() {
        None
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
        c: c_module.as_ref().map(|module| coil_wasm::coil_rt::C { module, functions: &functions }),
        layout,
    };
    let out = coil_wasm::coil_rt::build(&input)?;
    Ok((out.module, out.program, out.runtime))
}
