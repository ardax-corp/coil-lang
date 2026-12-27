//! Coil's MIR as WebAssembly, for `coil package --target wasm32-wasip1`
//! (`docs/internals/wasm.md`, "Compiled code").
//!
//! [`compile`] turns each body of a program's MIR section into a wasm
//! function and merges the functions into the runner, a `coil-embed` built
//! for `wasm32-wasip1`: no linker, no index of the runner moves. Compiled
//! code is one more backend of the native ABI: it calls the runtime's
//! `coil_native_*` helpers, which the runner exports, and stops through
//! `NativeCtx::bail` as native code does. A body the emitter refuses runs on
//! the MIR interpreter, which the runner still has; a call between the two
//! goes through the body's entry.

use std::collections::HashMap;

use compiler::native_mir::Label;
use machine::native::NativeSite;

mod ccall;
mod cfg;
#[cfg(not(target_family = "wasm"))]
pub mod coil_rt;
mod emit;
mod enc;
mod exports;
#[cfg(not(target_family = "wasm"))]
mod externs;
#[cfg(not(target_family = "wasm"))]
mod hooks;
#[cfg(target_family = "wasm")]
pub mod loader;
mod module;
mod park;
#[cfg(not(target_family = "wasm"))]
mod pow_data;
mod roots;
mod standalone;

pub use ccall::{CFunction, CStub, LINK_MAGIC, add_c_calls};
pub use exports::{WasmExport, add_exports};
pub use module::{FuncType, Runner};
pub use standalone::{Standalone, compile_standalone};

/// The engine stack compiled code may take, in bytes as each function's
/// frame is estimated: a call past it runs on the interpreter instead, whose
/// frames are on the heap, as an engine's stack overflow cannot be caught.
/// Below wasmtime's default 512 KiB and Node's about 1 MiB, with room for
/// the runtime's own frames.
pub const STACK_BUDGET: i32 = 256 * 1024;

/// What [`compile`] made.
pub struct Compiled {
    /// The runner with the compiled functions merged in.
    pub module: Vec<u8>,
    /// The table the runner reads at start (`coil-embed`'s code slot); empty
    /// when no body compiled.
    pub table: Vec<u8>,
    /// Bodies compiled.
    pub compiled: usize,
    /// Bodies left to the interpreter, with why.
    pub refused: Vec<(String, String)>,
}

/// The code table's magic and version.
const TABLE_MAGIC: &[u8; 4] = b"CWC1";
const TABLE_VERSION: u32 = 1;

/// Compile the bodies of MIR section `section` and merge them into
/// `runner`.
pub fn compile(runner: &[u8], section: &[u8], custom_strategy: bool) -> Result<Compiled, String> {
    compile_for_main(runner, section, custom_strategy, None)
}

/// A packaged MarkSweep program may name its standalone main for
/// root publication. Other callers have no such entry guarantee.
pub fn compile_for_main(runner: &[u8], section: &[u8], custom_strategy: bool, trace_main: Option<u32>) -> Result<Compiled, String> {
    let (mut bodies, pcs) = compiler::native_mir::archive::decode(section)?;
    // Native code's counting hooks (memory strategies, step 3), which no
    // body calls: wasm counts with its own inline code for now.
    bodies.retain(|b| !compiler::macros::is_memory_hook(&b.name));
    let r = Runner::parse(runner)?;
    let mut env = env_of(&r, custom_strategy)?;
    if !custom_strategy && let Some(pc) = trace_main && r.exports.contains_key(emit::COLLECT_MAIN) {
        let (idx, ty) = r.func(emit::COLLECT_MAIN)?;
        if ty.params != [enc::I32, enc::I64, enc::I64, enc::I32, enc::I32, enc::I32] || ty.results != [enc::I64] {
            return Err("the runner has a different compiled main root protocol".into());
        }
        env.collect_main = Some((pc, idx));
        if r.exports.contains_key(emit::OFFER_PARK) {
            let (offer, ty) = r.func(emit::OFFER_PARK)?;
            if ty.params != [enc::I32; 5] || !ty.results.is_empty() {
                return Err("the runner has a different compiled park protocol".into());
            }
            env.offer_park = Some(offer);
            if r.exports.contains_key(emit::OFFER_DELEGATE) {
                let (delegate, ty) = r.func(emit::OFFER_DELEGATE)?;
                if ty.params != [enc::I32; 5] || !ty.results.is_empty() {
                    return Err("the runner has a different delegated yield protocol".into());
                }
                env.offer_delegate = Some(delegate);
            }
        }
        if r.exports.contains_key(emit::POLL_MAIN) {
            let (poll, ty) = r.func(emit::POLL_MAIN)?;
            if ty.params != [enc::I32, enc::I64, enc::I32, enc::I32] || !ty.results.is_empty() {
                return Err("the runner has a different compiled pressure protocol".into());
            }
            env.poll_main = Some(poll);
        }
        if [emit::ROOTS_ENTER, emit::ROOTS_LEAVE, emit::COLLECT_CHAIN].iter().all(|name| r.exports.contains_key(*name))
            && env.data_at.checked_add(8 * 512).is_some()
            && (bodies.iter().any(|b| emit::explicit_collect(&b.mir))
                || (r.exports.contains_key(emit::POLL_CHAIN) && bodies.iter().any(|b| emit::has_loop(&b.mir))))
        {
            use enc::{I32 as P, I64 as W};
            let (enter, a) = r.func(emit::ROOTS_ENTER)?;
            let (leave, b) = r.func(emit::ROOTS_LEAVE)?;
            // A v2 runner also withdraws active-only snapshots before
            // cleanup when other bodies in this package require MIR.
            let active_chain = r.exports.contains_key(emit::ACTIVE_CHAIN);
            let (collect, c) = r.func(if active_chain { emit::ACTIVE_CHAIN } else { emit::COLLECT_CHAIN })?;
            if a.params != [P, P, P, P, P, P] || a.results != [W]
                || b.params != [P, W] || !b.results.is_empty()
                || c.params != [P, P, W, P, P, P] || c.results != [W]
            {
                return Err("the runner has a different compiled root chain protocol".into());
            }
            let poll = if r.exports.contains_key(emit::POLL_CHAIN) && env.data_at.checked_add(8 * 513).is_some() {
                let (poll, ty) = r.func(emit::POLL_CHAIN)?;
                if ty.params != [P, P, P, P, W] || !ty.results.is_empty() {
                    return Err("the runner has a different compiled chain pressure protocol".into());
                }
                Some(poll)
            } else {
                None
            };
            let mixed = if r.exports.contains_key(emit::CALL_MIR) {
                let (helper, ty) = r.func(emit::CALL_MIR)?;
                if ty.params != [P, W, P, W, W, P] || ty.results != [W] {
                    return Err("the runner has a different mixed call protocol".into());
                }
                Some(helper)
            } else {
                None
            };
            let empty = if r.exports.contains_key(emit::CALL_MIR_EMPTY) {
                let (helper, ty) = r.func(emit::CALL_MIR_EMPTY)?;
                if ty.params != [P, W, P, W, W] || ty.results != [W] {
                    return Err("the runner has a different zero-argument mixed call protocol".into());
                }
                Some(helper)
            } else {
                None
            };
            let reverse = if [emit::MIR_ENTER, emit::MIR_COLLECT, emit::MIR_CANCEL].iter().all(|name| r.exports.contains_key(*name)) {
                let (start, a) = r.func(emit::MIR_ENTER)?;
                let (finish, b) = r.func(emit::MIR_COLLECT)?;
                let (cancel, c) = r.func(emit::MIR_CANCEL)?;
                if a.params != [P, P, P, W] || a.results != [W]
                    || b.params != [P, P, W, P, P, P, W] || b.results != [W]
                    || c.params != [P, W] || !c.results.is_empty()
                {
                    return Err("the runner has a different MIR caller protocol".into());
                }
                Some((start, finish, cancel))
            } else {
                None
            };
            // v1 still covers singleton calls with an older runner.
            let arrays = if mixed.is_some() && reverse.is_some()
                && r.exports.contains_key(emit::CALL_MIR_ARGS) && r.exports.contains_key(emit::MIR_ENTER_ARGS)
            {
                let (call, a) = r.func(emit::CALL_MIR_ARGS)?;
                let (start, b) = r.func(emit::MIR_ENTER_ARGS)?;
                if a.params != [P, W, P, W, W, P, P] || a.results != [W]
                    || b.params != [P, P, P, P, P] || b.results != [W]
                {
                    return Err("the runner has a different mixed argument protocol".into());
                }
                Some((call, start))
            } else {
                None
            };
            let wide = if r.exports.contains_key(emit::WIDE_SPILL) {
                let (idx, ty) = r.func(emit::WIDE_SPILL)?;
                if ty.params != [P, P, P] || ty.results != [P] {
                    return Err("the runner has a different wide spill protocol".into());
                }
                Some(idx)
            } else {
                None
            };
            // A loop in an indirect target needs the same resolved link as
            // an explicit collection.
            let mixed_apply = bodies.iter().any(|b| emit::explicit_collect(&b.mir));
            let apply = if active_chain && r.exports.contains_key(emit::APPLY)
                && (mixed_apply || poll.is_some())
            {
                let (helper, ty) = r.func(emit::APPLY)?;
                if ty.params != [P, W, P, W, W, W] || ty.results != [W] {
                    return Err("the runner has a different apply protocol".into());
                }
                Some(helper)
            } else { None };
            env.chain = Some(emit::Chain { apply, mixed_apply, wide, enter, leave, collect, active_chain, poll, mixed, empty, reverse, arrays });
        } else if r.exports.contains_key(emit::COLLECT_PAIR)
            && bodies.iter().any(|b| b.mir.is_collect_leaf())
            && let Some(main) = bodies.iter().find(|b| pcs.get(&b.name) == Some(&pc))
            && main.mir.params.is_empty()
        {
            let (helper, ty) = r.func(emit::COLLECT_PAIR)?;
            if ty.params != [enc::I32, enc::I64, enc::I64, enc::I32, enc::I32, enc::I32, enc::I64] || ty.results != [enc::I64] {
                return Err("the runner has a different compiled caller root protocol".into());
            }
            let n = main.mir.types.len() + main.mir.homes.len() + 1;
            if n <= 512 && env.data_at.checked_add((n as u32 + 2) * 8).is_some() {
                env.collect_pair = Some((n, helper));
            }
        }
    }
    let l = lower_all(&mut env, &bodies, &pcs);
    Ok(finish(&r, &env, &bodies, &l.callees, l.funcs, l.sites, &l.data, l.refused))
}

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
            collect_leaf: b.mir.is_collect_leaf(),
            mixed_call: env.chain.is_some_and(|c| c.mixed.is_some()) && emit::explicit_collect(&b.mir),
            collects: false,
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
        // Spill only across direct edges that can reach a collection or loop.
        if let Some(chain) = env.chain.as_mut() {
            // A refused loop may be the resolved closure. Spill its
            // callers without enabling compiled pressure polls.
            chain.mixed_apply |= chain.poll.is_some() && bodies.iter().zip(&refused)
                .any(|(b, reason)| reason.is_some() && !b.mir.opaque_words && emit::has_loop(&b.mir));
        }
        if let Some(chain) = env.chain {
            // A lowering refusal can make this a mixed package. Pressure
            // polling still needs the package-wide proof, so do not open
            // generations for loop-only edges in that case.
            let compiled = refused.iter().all(Option::is_none);
            let poll = chain.poll.is_some() && compiled;
            for (c, b) in callees.iter_mut().zip(bodies) {
                // An indirect target can resolve to MIR. Spill the
                // direct prefix too, leaving validation to the resolver.
                let apply = chain.apply.is_some() && (compiled
                    || (chain.mixed_apply && chain.active_chain && !b.mir.opaque_words && b.mir.home_base.is_none()));
                c.collects = emit::explicit_collect(&b.mir) || (poll && emit::has_loop(&b.mir))
                    || (apply && b.mir.blocks.iter().flat_map(|b| &b.insts).any(|op|
                        matches!(op, compiler::native_mir::MirInst::CallIndirect { dicts: 0, pair: None, .. })));
            }
            loop {
                let mut changed = false;
                for (i, b) in bodies.iter().enumerate() {
                    if !callees[i].collects && b.mir.blocks.iter().flat_map(|b| &b.insts).any(|op| {
                        matches!(op, compiler::native_mir::MirInst::Call { target, .. }
                            if by_label.get(target).is_some_and(|&j| callees[j].collects))
                    }) {
                        callees[i].collects = true;
                        changed = true;
                    }
                }
                if !changed { break }
            }
        }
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
        // One dedicated [previous, site, main words..., leaf result]
        // record. It is visible only while linked into the active ctx.
        // The chain protocol instead shares a single synchronous spill
        // area. The runner copies it before entering any callee.
        let reserve = if let Some(chain) = env.chain {
            // The current generation sits outside the reusable spill.
            512 + usize::from(chain.poll.is_some())
        } else {
            env.collect_pair.map_or(0, |(n, _)| n + 2)
        };
        let mut data = vec![0; reserve];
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

#[allow(clippy::too_many_arguments)]
fn finish(r: &Runner, env: &emit::Env, bodies: &[compiler::native_mir::NativeBody], callees: &[emit::Callee], funcs: Vec<(usize, Vec<u8>)>, sites: Vec<NativeSite>, data: &[u64], refused: Vec<Option<String>>) -> Compiled {
    let mut types: Vec<FuncType> = Vec::new();
    let mut type_of = |t: FuncType| -> u32 {
        match types.iter().position(|x| *x == t) {
            Some(i) => i as u32,
            None => {
                types.push(t);
                (types.len() - 1) as u32
            }
        }
    };
    let entry_ty = type_of(FuncType { params: vec![enc::I32, enc::I32], results: vec![enc::I64] });
    let fold_ty = type_of(FuncType { params: vec![enc::I64, enc::I64], results: vec![enc::I64] });
    let mut out_funcs = vec![(fold_ty, emit::fold_mul_body())];
    let mut table_funcs = Vec::new();
    let mut entries = Vec::new();
    let table_base = r.table_base();
    for (i, code) in funcs {
        let b = &bodies[i];
        let c = &callees[i];
        let func = c.func.expect("a compiled body has a function");
        out_funcs.push((type_of(emit::body_type(c.params, c.words)), code));
        out_funcs.push((entry_ty, emit::entry_body(env, &b.mir, func)));
        entries.push((c.pc.expect("a compiled body has an entry id"), table_base + table_funcs.len() as u32));
        table_funcs.push(func + 1);
    }
    let compiled = entries.len();
    let module = r.merge(&types, &out_funcs, &table_funcs, &[STACK_BUDGET]).expect("the runner merges");
    let table = if compiled == 0 { Vec::new() } else { code_table(&entries, &sites, data) };
    let refused = bodies.iter().zip(refused).filter_map(|(b, why)| why.map(|w| (b.name.clone(), w))).collect();
    Compiled { module, table, compiled, refused }
}

/// Where in the code table its data starts: compiled code reads constant
/// data (a vector loop's program) at the table's address, the end of the
/// runner's initial memory, plus this and the data's offset.
pub const TABLE_DATA: u32 = 24;

/// The code table `coil-embed` reads: magic, version, entry, site and data
/// word counts, a zero, the data (`u64` words), each entry's `(entry id,
/// function table index)`, then each site's `(body id, file, start byte,
/// end byte, scope)`; `u32` LE but for the data.
pub fn code_table(entries: &[(u32, u32)], sites: &[NativeSite], data: &[u64]) -> Vec<u8> {
    let mut out = TABLE_MAGIC.to_vec();
    let mut w = |v: u32| out.extend_from_slice(&v.to_le_bytes());
    w(TABLE_VERSION);
    w(entries.len() as u32);
    w(sites.len() as u32);
    w(data.len() as u32);
    w(0);
    for d in data {
        out.extend_from_slice(&d.to_le_bytes());
    }
    let mut w = |v: u32| out.extend_from_slice(&v.to_le_bytes());
    for &(pc, index) in entries {
        w(pc);
        w(index);
    }
    for s in sites {
        for v in [s.body_id, s.loc.file, s.loc.start_byte, s.loc.end_byte, s.loc.scope] {
            w(v);
        }
    }
    out
}

/// The runner's helpers, globals and context layout.
fn env_of(r: &Runner, custom_strategy: bool) -> Result<emit::Env, String> {
    let mut helpers = HashMap::new();
    for &(name, params, results) in emit::HELPERS {
        let (idx, ty) = r.func(name)?;
        if ty.params != params || ty.results != results {
            return Err(format!("the runner's `{name}` has another type than this coil's (build the runner from the same sources)"));
        }
        helpers.insert(name, idx);
    }
    // Optional packaged-runner export. Keep the standalone helper import
    // list and runners without this operation usable as before.
    if r.exports.contains_key(emit::WIDE_PUSH) {
        let (idx, ty) = r.func(emit::WIDE_PUSH)?;
        if ty.params != [enc::I32, enc::I64, enc::I32, enc::I64] || ty.results != [enc::I64] {
            return Err(format!("the runner's `{}` has another type than this coil's (build the runner from the same sources)", emit::WIDE_PUSH));
        }
        helpers.insert(emit::WIDE_PUSH, idx);
    }
    if r.exports.contains_key(emit::WIDE_INDEX) {
        let (idx, ty) = r.func(emit::WIDE_INDEX)?;
        if ty.params != [enc::I32, enc::I64, enc::I64, enc::I64, enc::I32] || ty.results != [enc::I64] {
            return Err(format!("the runner's `{}` has another type than this coil's (build the runner from the same sources)", emit::WIDE_INDEX));
        }
        helpers.insert(emit::WIDE_INDEX, idx);
    }
    if r.exports.contains_key(emit::WIDE_STORE) {
        let (idx, ty) = r.func(emit::WIDE_STORE)?;
        if ty.params != [enc::I32, enc::I64, enc::I64, enc::I32, enc::I64] || ty.results != [enc::I64] {
            return Err(format!("the runner's `{}` has another type than this coil's (build the runner from the same sources)", emit::WIDE_STORE));
        }
        helpers.insert(emit::WIDE_STORE, idx);
    }
    let abi_at = data_address(r, "COIL_WASM_ABI", 0)?;
    let abi = r.memory_at(abi_at, 4 * machine::native::WASM_ABI.len())?;
    let abi: Vec<u32> = abi.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
    if abi[0] != machine::native::WASM_ABI_VERSION {
        return Err(format!("the runner's compiled-code ABI is version {}, this coil's {}", abi[0], machine::native::WASM_ABI_VERSION));
    }
    let direct = direct_natives(r, abi[37] as usize)?;
    let data_at = u32::try_from(r.memory_pages * 65536 + u64::from(TABLE_DATA)).map_err(|_| "the runner's memory is too large")?;
    env_from_abi(&abi, helpers, direct, Globals { custom_strategy, fold_mul: r.next_func(), depth: r.n_globals, sp: r.global("__stack_pointer")?, data_at })
}

/// The address of the runner's data `name`: its export, else the `k`th
/// address after `machine::native::WASM_MARKS_MAGIC` (a runner whose link
/// exports no data: Emscripten's).
fn data_address(r: &Runner, name: &str, k: u32) -> Result<u32, String> {
    if let Ok(g) = r.global(name) {
        return r.global_i32.get(g as usize).copied().flatten().map(|a| a as u32).ok_or_else(|| format!("the runner's `{name}` has no address"));
    }
    let magic = machine::native::WASM_MARKS_MAGIC;
    let marks = r.find_data(magic).ok_or_else(|| format!("the runner does not export `{name}` (build it again from this coil's sources)"))?;
    let at = r.memory_at(marks + magic.len() as u32 + 4 * k, 4)?;
    Ok(u32::from_le_bytes(at.try_into().expect("four bytes")))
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
        return Err(format!("the runner's compiled-code ABI is version {}, this coil's {}", word(0), machine::native::WASM_ABI_VERSION));
    }
    Ok(emit::Env {
        custom_strategy: g.custom_strategy,
        collect_main: None,
        poll_main: None,
        offer_park: None,
        offer_delegate: None,
        collect_pair: None,
        chain: None,
        coil_rt: false,
        threads: false,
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

/// The host natives compiled code calls straight, by id: the runner's
/// `COIL_WASM_DIRECT` (`machine::native::WasmDirect`, `n` entries of a
/// name's address and length and a function table index), each one the
/// shared tables say is a plain leaf of its arguments whose result is a
/// number, whose function has the type of a `HostValueFn` (`(heap,
/// words, count) -> word`).
fn direct_natives(r: &Runner, n: usize) -> Result<HashMap<u16, u32>, String> {
    let mut out = HashMap::new();
    let at = data_address(r, "COIL_WASM_DIRECT", 1)?;
    let table = r.memory_at(at, 12 * n)?;
    let word = |i: usize| u32::from_le_bytes(table[i * 4..i * 4 + 4].try_into().expect("four bytes"));
    let hosts = machine::native::direct_host_natives();
    let want = FuncType { params: vec![enc::I32, enc::I32, enc::I32], results: vec![enc::I64] };
    for e in 0..n {
        let (name_at, name_len, index) = (word(3 * e), word(3 * e + 1) as usize, word(3 * e + 2));
        let name = r.memory_at(name_at, name_len)?;
        let Some(id) = std::str::from_utf8(&name).ok().and_then(common::host_native_id) else { continue };
        if !direct_ok(hosts, id) {
            continue;
        }
        let Some(func) = r.table_func(index) else { continue };
        let ty = r.func_types.get(func as usize).and_then(|&t| r.types.get(t as usize));
        if ty == Some(&want) {
            out.insert(id as u16, func);
        }
    }
    Ok(out)
}
