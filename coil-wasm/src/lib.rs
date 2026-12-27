//! Coil's MIR as WebAssembly (`docs/internals/wasm.md`).
//!
//! [`coil_rt`] makes a packaged program's module (`coil package --target
//! wasm32-wasip1`): its bodies and the runtime written in Coil, compiled, with
//! no runtime of ours besides. [`standalone`] compiles a program's bodies
//! for a runtime that already runs, `coil` built for wasm (the
//! playground's compiler); there a body the emitter refuses runs on the MIR
//! interpreter. Compiled code is one more backend of the native ABI in both:
//! it calls the runtime's `coil_native_*` helpers and stops through
//! `NativeCtx::bail` as native code does.

use std::collections::HashMap;

use compiler::native_mir::Label;
use machine::native::NativeSite;

#[cfg(not(target_family = "wasm"))]
mod ccall;
mod cfg;
#[cfg(not(target_family = "wasm"))]
pub mod coil_rt;
mod emit;
#[cfg_attr(target_family = "wasm", allow(dead_code))]
mod enc;
#[cfg(not(target_family = "wasm"))]
mod exports;
#[cfg(not(target_family = "wasm"))]
mod externs;
#[cfg(not(target_family = "wasm"))]
mod hooks;
#[cfg(target_family = "wasm")]
pub mod loader;
#[cfg(not(target_family = "wasm"))]
mod module;
mod park;
#[cfg(not(target_family = "wasm"))]
mod pow_data;
mod roots;
mod standalone;

pub use enc::FuncType;
pub use standalone::{Standalone, compile_standalone};

/// The engine stack compiled code may take, in bytes as each function's
/// frame is estimated: a call past it runs on the interpreter instead, whose
/// frames are on the heap, as an engine's stack overflow cannot be caught.
/// Below wasmtime's default 512 KiB and Node's about 1 MiB, with room for
/// the runtime's own frames.
pub const STACK_BUDGET: i32 = 256 * 1024;

/// Every body [`emit`] takes, lowered: the functions after `env.fold_mul`.
struct Lowered {
    callees: Vec<emit::Callee>,
    /// `(body, code)`.
    funcs: Vec<(usize, Vec<u8>)>,
    sites: Vec<NativeSite>,
    data: Vec<u64>,
    refused: Vec<Option<String>>,
}

fn lower_all(env: &mut emit::Env, bodies: &[compiler::native_mir::NativeBody], pcs: &HashMap<String, u32>) -> Lowered {
    let callees: Vec<emit::Callee> = bodies
        .iter()
        .map(|b| emit::Callee {
            pc: pcs.get(&b.name).copied(),
            func: None,
            params: b.mir.params.len(),
            words: emit::ret_words(&b.mir),
            is_drop: b.name.ends_with("::drop") && b.mir.params.len() == 1,
            may_park: false,
        })
        .collect();
    let by_label: HashMap<Label, usize> = bodies.iter().enumerate().filter_map(|(i, b)| b.entry.map(|l| (l, i))).collect();
    // Which bodies get code: those the emitter takes whole that have an
    // entry the runtime can name.
    let mut refused: Vec<Option<String>> = bodies
        .iter()
        .zip(&callees)
        .map(|(b, c)| match c.pc {
            None => Some("no entry id".to_string()),
            Some(_) if env.coil_rt => emit::coil_rt_refusal(&b.mir),
            Some(_) => emit::refusal(&b.mir),
        })
        .collect();
    // A body refused while lowering changes what its callers call, so
    // lower again until nothing more is refused.
    loop {
        let mut callees = callees.clone();
        // The first function appended is `fold_mul` ([`emit::fold_mul_body`]).
        let mut next = env.fold_mul + 1;
        for (c, why) in callees.iter_mut().zip(&refused) {
            if why.is_none() {
                c.func = Some(next);
                next += 2;
            }
        }
        let mirs: Vec<&compiler::native_mir::MirFunc> = bodies.iter().map(|b| &b.mir).collect();
        // On the runtime written in Coil a generator's body parks at its
        // yields; with tasks, or a `main` whose frames a page drives,
        // frames park where they may wait, as here.
        let waits = ["task_spawn", "task_next_frame"].map(|n| common::host_native_id(n).map(|id| id as u16));
        let tasks = env.coil_rt && mirs.iter().any(|f| f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, compiler::native_mir::MirInst::HostInvoke { native_id, .. } if waits.contains(&Some(*native_id)))));
        if !env.coil_rt || tasks {
            park::may_park(&mirs, &mut callees, &by_label);
        }
        let mut sites = Vec::new();
        let mut data = Vec::new();
        let mut funcs = Vec::new();
        let mut changed = false;
        for (i, b) in bodies.iter().enumerate() {
            if refused[i].is_some() {
                continue;
            }
            let site_pc = common::site_body_id(pcs, &b.name);
            let (mark, data_mark) = (sites.len(), data.len());
            // A body that may park starts a block at each op it may park at.
            let plan = if env.coil_rt && !tasks { park::plan_yields(&b.mir) } else { park::plan(&b.mir, &callees, &by_label) };
            let (f, park_sites) = match &plan {
                Some(p) => (&p.f, Some(&p.sites[..])),
                None => (&b.mir, None),
            };
            let lowered = emit::Lower::new(env, f, park_sites, &callees, &by_label, callees[i].pc, site_pc, &mut sites, &mut data).and_then(emit::Lower::lower);
            match lowered {
                Ok(code) => funcs.push((i, code)),
                Err(why) => {
                    sites.truncate(mark);
                    data.truncate(data_mark);
                    refused[i] = Some(why);
                    changed = true;
                }
            }
        }
        if !changed {
            return Lowered { callees, funcs, sites, data, refused };
        }
    }
}

/// Where a module's own functions and globals are.
struct Globals {
    custom_strategy: bool,
    fold_mul: u32,
    depth: u32,
    sp: u32,
    data_at: u32,
}

/// The emitter's view of a runtime whose `machine::native::WASM_ABI` is
/// `abi`.
fn env_from_abi(abi: &[u32], helpers: HashMap<&'static str, u32>, direct: HashMap<u16, u32>, g: Globals) -> Result<emit::Env, String> {
    let word = |i: usize| abi[i];
    if abi.len() != machine::native::WASM_ABI.len() || word(0) != machine::native::WASM_ABI_VERSION {
        return Err(format!("the runtime's compiled-code ABI is version {}, this coil's {}", word(0), machine::native::WASM_ABI_VERSION));
    }
    Ok(emit::Env {
        custom_strategy: g.custom_strategy,
        coil_rt: false,
        threads: false,
        capped: false,
        traces: false,
        used: Default::default(),
        hosts: Default::default(),
        externs: Default::default(),
        hash_seed: word(32),
        string: std::array::from_fn(|i| word(33 + i)),
        direct,
        fold_mul: g.fold_mul,
        helpers,
        ctx_bail: word(1),
        ctx_ret_hi: word(2),
        ctx_gc_due: word(3),
        ctx_statics: word(4),
        ctx_statics_len: word(5),
        ctx_heap: word(6),
        heap_lo: word(7),
        heap_hi: word(8),
        header_count: word(9),
        unit_enums: word(10),
        header_flags: word(11),
        alloc: std::array::from_fn(|i| word(12 + i)),
        park: std::array::from_fn(|i| word(24 + i)),
        ctx_calls: word(31),
        ctx_yield_more: word(38),
        layout: std::array::from_fn(|i| word(machine::native::WASM_ABI_HEAD + i)),
        depth: g.depth,
        data_at: g.data_at,
        sp: g.sp,
    })
}

/// Whether host native `id` may be called straight: a plain leaf of its
/// arguments whose result is a number (`hosts` is
/// `machine::native::direct_host_natives()`).
pub fn direct_ok(hosts: &[machine::native::DirectHost], id: usize) -> bool {
    let plain = hosts.get(id).is_some_and(|h| h.func.is_some() && !h.guarded && !h.collect && !h.on_machine);
    plain && common::host_native_is_direct(id) && common::host_returns_number(id as u64) && id != usize::from(common::MAP_PUT_ID)
}
