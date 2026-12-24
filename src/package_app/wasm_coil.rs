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
    // MarkSweep finds its roots on the stack, which a module cannot scan.
    if pipeline.memory() == common::MemoryStrategy::MarkSweep {
        return Err("the memory strategy `MarkSweep`: a module on the runtime written in Coil has no stack to scan for roots".to_string());
    }
    let (all, _data) = with_native_start(pipeline, bodies, program);
    let hooks = pipeline.strategy_overrides();
    let runtime = coil_runtime::bodies(link.target, start_id(bodies) + 1, pipeline.memory(), hooks, false)?;
    let debug = pipeline.program_debug_full();
    let mut pcs: HashMap<String, u32> = debug.fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    pcs.insert(coil_native::START_NAME.to_string(), start_id(bodies));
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
        trace_sites: rt.trace_sites,
        global_bytes: rt.global_bytes,
        class_slots: rt.class_slots,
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
        cycles: coil_native::may_cycle(&all),
        layout,
    };
    let out = coil_wasm::coil_rt::build(&input)?;
    Ok((out.module, out.program, out.runtime))
}
