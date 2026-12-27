//! Coil's MIR as WebAssembly (`docs/internals/wasm.md`).
//!
//! [`coil_rt`] makes a program's module (`coil package --target
//! wasm32-wasip1`, and what `coil` runs in its own engine): its bodies and
//! the runtime written in Coil, compiled. Its code is one more backend of
//! the native ABI: it calls the runtime's `coil_native_*` entries and stops
//! through `NativeCtx::bail` as native code does.

use std::collections::HashMap;

use compiler::native_mir::Label;
use common::rt_layout::NativeSite;

mod ccall;
mod cfg;
pub mod coil_rt;
mod emit;
mod enc;
mod exports;
mod externs;
mod hooks;
mod module;
mod park;
mod pow_data;
mod roots;

pub use enc::FuncType;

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
        // A generator's body parks at its yields; with tasks, or a `main`
        // whose frames a page drives, frames park where they may wait.
        let waits = ["task_spawn", "task_next_frame"].map(|n| common::host_native_id(n).map(|id| id as u16));
        let tasks = mirs.iter().any(|f| f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, compiler::native_mir::MirInst::HostInvoke { native_id, .. } if waits.contains(&Some(*native_id)))));
        if tasks {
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
            let plan = if !tasks { park::plan_yields(&b.mir) } else { park::plan(&b.mir, &callees, &by_label) };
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
