//! Native code for Coil: typed MIR to machine code with Cranelift.
//!
//! See `docs/internals/native.md`. A body compiles when every call it makes
//! goes to another body that compiles. A trap panics natively.
//!
//! [`jit_coil`] compiles a program and the runtime written in Coil in memory
//! (`coil FILE`), [`aot`] to an object (`coil package`).
//!
//! Empty on wasm: the playground compiles to wasm (`coil-wasm`).
#![cfg(not(target_family = "wasm"))]

mod dwarf;
mod func_cache;
mod gdb_jit;
mod image;
mod packed;
pub mod stops;
pub mod coil_jit;
pub mod runtime_surface;
pub mod section;
mod steps;

pub use coil_jit::{BindExtern, CoilImage, CoilJit, coil_image, exit_process, is_coil_image, jit_coil, load_coil, process_function};
pub use func_cache::FuncCache;
use func_cache::Kept;

use std::collections::HashMap as StdHashMap;

// Fixed-seed maps: whatever iterates one (block order, views, slots) emits
// the same code on every compile of the same program (#3189).
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::sync::Arc;

pub use common::TargetCpu;

use coil_runtime::layout::*;
use coil_runtime::{may_cycle, named_labels};
use compiler::native_mir::{
    AllocCall, BlockId, Label, MirAllocKind, alloc_call, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, MirUnaryOp,
    NativeBody, Terminator, ValueId, allocates, barrier_pairs, heap_word, is_generator, numeric, scalar,
    ty_of, root_handles, used_params, word_kind, in_range_steps,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::ir::{AbiParam, AtomicRmwOp, Block, FuncRef, InstBuilder, MemFlagsData, Signature, Type, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};

use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};
use common::rt_layout::*;

/// `NativeCtx::gc_epoch` before a call in which code may run
/// ([`Lower::epoch_mark`]).
struct Epoch(cranelift_codegen::ir::Value);

/// Each compiled function's spills and reloads in `bodies`' code on the
/// runtime written in Coil (`// @spills` test headers, `COIL_NATIVE_SPILLS`,
/// `coil dissect --spills`). The code is not run. Compiling takes longer:
/// Cranelift prints each function to find them. On a target
/// [`spills_counted`] rejects, nothing is counted.
pub fn spill_counts(bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>) -> Result<Vec<SpillCount>, String> {
    if !spills_counted() {
        return Ok(Vec::new());
    }
    let mut excluded = forced_refusals(bodies);
    loop {
        let mut plan = plan_without(bodies, &excluded, body_ids);
        plan.count_spills = true;
        let (mut module, _) = coil_jit::coil_module(jit_isa()?, jit_reserve(bodies, &plan))?;
        let done = define_all(&mut module, bodies, body_ids, &plan, &*jit_isa()?, &DebugLocals::default());
        // SAFETY: nothing ran the module's code, and it is not used again.
        unsafe { module.free_memory() };
        match done? {
            Ok((ids, ..)) => {
                let counts = ids.spills.take().into_iter();
                return Ok(counts.map(|(i, part, spills, reloads)| SpillCount { name: bodies[i].name.clone(), part, spills, reloads }).collect());
            }
            Err(failed) => excluded.extend(failed),
        }
    }
}

/// Whether [`spill_counts`] counts on this host: x86-64 with the
/// System V convention, whose register file and caller-saved set the
/// budgets in `// @spills` headers are written for (Windows saves other
/// registers across calls, so its counts differ).
pub fn spills_counted() -> bool {
    cfg!(all(target_arch = "x86_64", not(windows)))
}

/// The register allocator's spills (stores of a register to a spill slot)
/// and reloads (loads back) in one compiled function: values that did not
/// fit the registers where they were live. Counted statically, once per
/// instruction, not per execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpillCount {
    /// The body it is part of.
    pub name: String,
    /// Which part: `""` (the body), `" pad"` (its cleanup pad) or
    /// `" entry"` (its runtime entry).
    pub part: &'static str,
    pub spills: u32,
    pub reloads: u32,
}

impl SpillCount {
    /// Spills and reloads together, what a `// @spills` budget bounds.
    pub fn moves(&self) -> u32 {
        self.spills + self.reloads
    }
}

/// Count the spills and reloads in Cranelift's x86-64 disassembly of one
/// function (`Context::set_disasm`). Spill slots lie above the function's
/// own stack slots (`stackslots_size` bytes from the slot area's base), and
/// the disassembly prints both as `<offset:1>+N(%rsp)` (`N` from the area's
/// base: hex, decimal, or empty for 0): an access with `N` at or past
/// `stackslots_size` is the register allocator's. AT&T operand order puts
/// the destination last, so a slot after the last comma is a store (spill),
/// before it a load (reload). An address taken (`lea`) is neither.
fn count_spill_moves(disasm: &str, stackslots_size: u32) -> (u32, u32) {
    const SLOT: &str = "<offset:1>+";
    let (mut spills, mut reloads) = (0, 0);
    for line in disasm.lines() {
        let Some(at) = line.find(SLOT) else { continue };
        if line.trim_start().starts_with("lea") {
            continue;
        }
        let rest = &line[at + SLOT.len()..];
        let Some(end) = rest.find("(%rsp)") else { continue };
        let text = &rest[..end];
        let offset = match text.strip_prefix("0x") {
            _ if text.is_empty() => Ok(0),
            Some(hex) => u64::from_str_radix(hex, 16),
            None => text.parse::<u64>(),
        };
        let Ok(offset) = offset else { continue };
        if offset < u64::from(stackslots_size) {
            continue;
        }
        match line.rfind(',') {
            Some(comma) if comma < at => spills += 1,
            _ => reloads += 1,
        }
    }
    (spills, reloads)
}

/// The bytes Cranelift gives `func`'s own stack slots, below its spill
/// slots (`machinst::abi::FrameLayout::stackslots_size`): each slot aligned
/// to its own alignment and at least a word, the total rounded to a word.
fn stackslots_size(func: &cranelift_codegen::ir::Function) -> u32 {
    let mut end = 0u32;
    for (_, slot) in func.sized_stack_slots.iter() {
        let align = (1u32 << slot.align_shift).max(8);
        end = end.div_ceil(align) * align + slot.size;
    }
    end.div_ceil(8) * 8
}

/// Why a body that calls a refused one is refused: the callee's own reason
/// is the one to report.
const CALLS_REFUSED: &str = "calls a body native code cannot call";

/// Bodies `COIL_NATIVE_REFUSE` (comma-separated names) leaves out, so a
/// test can reach what a refusal does.
fn forced_refusals(bodies: &[NativeBody]) -> HashMap<usize, String> {
    let Some(names) = std::env::var_os("COIL_NATIVE_REFUSE") else {
        return HashMap::default();
    };
    let names = names.to_string_lossy().into_owned();
    let names: HashSet<&str> = names.split(',').map(str::trim).collect();
    bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| names.contains(b.name.as_str()))
        .map(|(i, _)| (i, "refused by COIL_NATIVE_REFUSE".to_string()))
        .collect()
}

/// The [`InlineShape`] of an `Alloc` of `kind` with `n`
/// words and the helper's `extra` word, when native code may allocate it
/// inline (`COIL_NATIVE_INLINE_ALLOC=0` turns that off, for A/B runs).
/// Where an inline allocation puts its object.
#[derive(Clone, Copy)]
enum Place {
    /// A fresh slot of the strategy's `alloc` hook.
    Heap,
    /// The open arena region's chunks ([`MirFunc::region_allocs`]).
    Region,
    /// A stack slot of the body ([`Plan::frame_allocs`]).
    Frame(cranelift_codegen::ir::StackSlot),
}

fn inline_shape(kind: MirAllocKind, n: usize, extra: u64) -> Option<InlineShape> {
    if std::env::var_os("COIL_NATIVE_INLINE_ALLOC").is_some_and(|v| v == "0") {
        return None;
    }
    let n = u8::try_from(n).ok()?;
    match kind {
        MirAllocKind::Enum { tag } => Some(InlineShape::Enum { tag, kinds: (extra >> 32) as u32, n }),
        MirAllocKind::Object { type_id, nfields } => {
            Some(InlineShape::Instance { type_id, kinds: (extra >> 32) as u32, n: u8::try_from(nfields).ok()? })
        }
        _ => None,
    }
}

/// What [`aot`] produced: a relocatable object that defines the compiled
/// bodies with the runtime's, the program's data and its C entry points. It
/// imports C functions alone.
pub struct AotObject {
    pub bytes: Vec<u8>,
    pub compiled: Vec<String>,
    pub refused: Vec<(String, String)>,
    /// Each host native the object calls through the runtime's dispatcher
    /// (`coil_native_host`), and a body that calls it.
    pub host_calls: Vec<(u16, String)>,
}

/// Compile every eligible body of `bodies` to an object file (`coil
/// package`): the same lowering as [`jit`], with the runtime written in Coil
/// among the bodies. `statics` are the `extern`
/// functions linked into the executable, as `(library stem, C symbol)`:
/// the object imports the ones it calls. `all_linked`:
/// they are every `extern` function the program declares. `package` is
/// the program's data (`common::linked_package`), as `coil_aot_package`.
pub fn aot(bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>, statics: &[(String, String)], all_linked: bool, package: &[u8], entry: &AotEntryPoints) -> Result<AotObject, String> {
    let mut excluded = HashMap::default();
    loop {
        let isa = aot_isa(&entry.target_cpu, entry.target.as_deref())?;
        let plan = linked_plan(bodies, &excluded, body_ids, entry, &isa.triple().to_string());
        let refused = plan.refused.clone();
        let compile_isa = isa.clone();
        let isa_is_coff = isa.triple().binary_format == target_lexicon::BinaryFormat::Coff;
        let mut builder = cranelift_object::ObjectBuilder::new(isa, "coil_aot", default_libcall_names()).map_err(|e| e.to_string())?;
        // The link keeps only what is reached.
        // COFF counts sections in 16 bits (the writer has no /bigobj form),
        // and a large program has more data objects than that: there the
        // data shares its sections and only functions get their own.
        builder.per_function_section(true).per_data_object_section(!isa_is_coff);
        let mut module = cranelift_object::ObjectModule::new(builder);
        let (ids, compiled) = match define_linked(&mut module, bodies, body_ids, statics, all_linked, package, entry, &plan, &*compile_isa)? {
            Ok(done) => done,
            Err(failed) => {
                excluded.extend(failed);
                continue;
            }
        };
        let cie = module.isa().create_systemv_cie();
        let mut product = module.finish();
        pad_text(&mut product.object);
        if let Some(debug) = &entry.debug {
            let mut funcs: Vec<_> = debug_funcs(bodies, &ids, debug).into_iter().map(|f| f.placed(|id| product.function_symbol(FuncId::from_u32(id)))).collect();
            funcs.sort_by(|a, b| a.name.cmp(&b.name));
            dwarf::write(&mut product.object, &funcs, debug, cie)?;
        }
        let bytes = product.emit().map_err(|e| e.to_string())?;
        let host_calls = plan.rt_host_calls.take().into_iter().collect();
        return Ok(AotObject { bytes, compiled, refused, host_calls });
    }
}

/// The plan of a program linked with its runtime tables and entry points
/// ([`aot`], [`coil_jit::jit_coil`]) for an ISA of `triple`, without the
/// bodies in `excluded`.
fn linked_plan(bodies: &[NativeBody], excluded: &HashMap<usize, String>, body_ids: &StdHashMap<String, u32>, entry: &AotEntryPoints, triple: &str) -> Plan {
    let mut plan = plan_without(bodies, excluded, body_ids);
    // The host may call an `extern fn` from inside any C call Coil
    // makes: every extern call is one a callback may come back through.
    plan.ffi_callbacks |= !entry.exports.is_empty();
    // The lifetime record extends a private linked call site only.
    // Archives and reusable images still carry no such certificate.
    plan.active_records = entry.main && entry.exports.is_empty() && common::supports_linked_lifetime(triple);
    plan.wait_records = plan.active_records;
    // A library: its host has the `main`.
    plan.embed = !entry.main;
    plan.byte_hooks = entry.byte_hooks;
    plan.rt_inline = entry.inline_runtime;
    plan.cow_sites = entry.cow_report.then(Default::default);
    if let Some(stops) = &entry.stops {
        let first: StdHashMap<&str, u32> = stops.entries.iter().map(|(name, op)| (name.as_str(), *op)).collect();
        plan.stops = Some(bodies.iter().enumerate().filter_map(|(i, b)| Some((i, *first.get(b.name.as_str())?))).collect());
        // Every call keeps its frame.
        plan.tail_sites.clear();
    }
    plan.probes = bodies.iter().flat_map(|b| &b.mir.blocks).flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::Probe { .. }));
    plan
}

/// Define in `module` what [`aot`] links: every body `plan` compiles, the
/// entry table, the program's data, the runtime's tables and `entry`'s
/// entry points. `Ok(Err(failed))`: these bodies do not lower ([`define_all`]).
/// Else the declared ids and the names of the bodies defined.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn define_linked<M: Module>(
    module: &mut M,
    bodies: &[NativeBody],
    body_ids: &StdHashMap<String, u32>,
    statics: &[(String, String)],
    all_linked: bool,
    package: &[u8],
    entry: &AotEntryPoints,
    plan: &Plan,
    compile_isa: &dyn cranelift_codegen::isa::TargetIsa,
) -> Result<Result<(Ids, Vec<String>), Vec<(usize, String)>>, String> {
    if !entry.exports.is_empty() {
        // The runtime defines it as a body ([`define_runtime`]).
        declare_export_call(module)?;
    }
    let (ids, defined, sites) = match define_all(module, bodies, body_ids, plan, compile_isa, &debug_locals(entry.debug.as_ref()))? {
        Ok(done) => done,
        Err(failed) => return Ok(Err(failed)),
    };
    let e = |e: cranelift_module::ModuleError| e.to_string();
    // The entry table: `AotEntry` records.
    const ENTRY_BYTES: usize = entry::BYTES;
    let mut table = cranelift_module::DataDescription::new();
    let mut bytes = Vec::new();
    let mut relocs = Vec::new();
    let mut compiled = Vec::new();
    for &i in &defined {
        let body = &bodies[i];
        compiled.push(body.name.clone());
        let Some(&pc) = body_ids.get(&body.name) else { continue };
        let at = bytes.len();
        bytes.resize(at + ENTRY_BYTES, 0);
        bytes[at..at + 4].copy_from_slice(&pc.to_le_bytes());
        bytes[at + 4..at + 6].copy_from_slice(&(body.mir.params.len() as u16).to_le_bytes());
        let reads = plan.used_params.get(&i).copied().unwrap_or(body.mir.params.len()) as u16;
        bytes[at + 6..at + 8].copy_from_slice(&reads.to_le_bytes());
        bytes[at + 8] = if body.mir.ret_hi_ty.is_some() { 2 } else { 1 };
        bytes[at + 9] = u8::from(plan.runtime_reach.contains(&i));
        bytes[at + entry::GENERATOR] = if is_generator(&body.mir) { steps::Frame::entry_byte(plan.steps.get(&i)) } else { 0 };
        bytes[at + entry::CLEANUP] = u8::from(body.mir.cleanup.is_some());
        let twin = twin_of(bodies, body_ids, plan, i);
        let off = entry::TWIN;
        bytes[at + off..at + off + 4].copy_from_slice(&twin.to_le_bytes());
        relocs.push((at + entry::CODE, ids.entry[&i]));
    }
    let count = bytes.len() / ENTRY_BYTES;
    if bytes.is_empty() {
        bytes.resize(ENTRY_BYTES, 0);
    }
    // Tools read the package in the executable (`coil natives dump`), the
    // runtime does not: this word past the entries, which
    // every program uses, keeps it where a linker drops unused sections.
    // An ELF flag would do for lld, but GNU ld drops it anyway.
    let keep = bytes.len();
    bytes.resize(keep + 8, 0);
    let package_id = module.declare_data("coil_aot_package", Linkage::Export, false, false).map_err(e)?;
    table.define(bytes.into_boxed_slice());
    table.set_align(8);
    for (off, id) in relocs {
        let f = module.declare_func_in_data(id, &mut table);
        table.write_function_addr(off as u32, f);
    }
    let package_ref = module.declare_data_in_data(package_id, &mut table);
    table.write_data_addr(keep as u32, package_ref, 0);
    let table_id = module.declare_data("coil_aot_entries", Linkage::Export, false, false).map_err(e)?;
    module.define_data(table_id, &table).map_err(e)?;
    let mut data = cranelift_module::DataDescription::new();
    data.define(package.to_vec().into_boxed_slice());
    // Its archive is read in place, which rkyv's alignment asks of it.
    data.set_align(16);
    module.define_data(package_id, &data).map_err(e)?;
    if !all_linked && uses_ffi(bodies) {
        let bound: HashSet<&str> = statics.iter().map(|(_, sym)| sym.as_str()).collect();
        let missing: std::collections::BTreeSet<&str> = extern_symbols(bodies, plan).into_iter().filter(|s| !bound.contains(s)).collect();
        return Err(format!(
            "the Coil runtime calls only C functions linked into the executable, and the program loads others when it starts ({}): link their library with `--ffi-native` or `--link-static`",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    // An executable has no code generator to make the runtime's call
    // stubs: every extern call must be one native code makes itself.
    if let Some(why) = runtime_extern_call(bodies, ids.runtime_ffi.get()) {
        return Err(format!("{why} goes through the runtime, which has no C call stubs in an AOT executable"));
    }
    let entry_of = |name: &str| bodies.iter().position(|b| b.name == name).and_then(|i| ids.entry.get(&i).copied());
    let start = entry_of(START_NAME);
    if let Some(counted) = &plan.cow_sites {
        counted.borrow_mut().clone_from(&sites);
    }
    // A test run's starts ([`coil_runtime::case_starts`]), by their case's number.
    let mut case_starts: Vec<Option<FuncId>> = Vec::new();
    for (i, b) in bodies.iter().enumerate() {
        let (Some(k), Some(&f)) = (coil_runtime::case_number(&b.name), ids.entry.get(&i)) else { continue };
        if case_starts.len() <= k {
            case_starts.resize(k + 1, None);
        }
        case_starts[k] = Some(f);
    }
    let report = ids.rt_ids.borrow().get(common::RUNTIME_BODIES[0]).copied();
    let init = ids.rt_ids.borrow().get(common::RUNTIME_BODIES[1]).copied();
    let finish = ids.rt_ids.borrow().get(common::RUNTIME_BODIES[2]).copied();
    let task_main = ids.rt_ids.borrow().get(common::RUNTIME_BODIES[3]).copied();
    let shutdown = ids.rt_ids.borrow().get(common::RUNTIME_BODIES[4]).copied();
    // Only a program with a type that can close a reference cycle
    // carries the cycle collector.
    let cyclic = may_cycle(bodies);
    let cycles = match plan.born_traced {
        true => ids.rt_ids.borrow().get(common::RUNTIME_BODIES[6]).copied(),
        false => ids.rt_ids.borrow().get(common::RUNTIME_BODIES[5]).copied().filter(|_| cyclic),
    };
    let born = if plan.born_traced { 2 } else { i64::from(plan.born_count != 0) };
    // Only a program that calls a thread native carries the threads.
    let threaded = plan.rt_host_calls.borrow().keys().any(|&id| {
        common::host_native_ids().any(|(name, n)| n == usize::from(id) && matches!(common::runtime_host_entry(name), Some(common::RUNTIME_THREAD_ENTRY | common::RUNTIME_SIGNAL_ENTRY)))
    });
    // C may run a callback on a thread of its own.
    let threaded = threaded || ids.cb.is_some() || plan.embed;
    let threads = common::RUNTIME_THREAD_BODIES.map(|body| ids.rt_ids.borrow().get(body).copied().filter(|_| threaded));
    let texts = match (&entry.report_debug, report) {
        (Some(debug), Some(_)) => Some(report_table(module, &sites, debug)?),
        _ => None,
    };
    let messages = Some(runtime_texts(module)?);
    let blocking = match plan.rt_host_calls.borrow().contains_key(&common::REALTIME_ENTER_ID) {
        true => Some(blocking_names(module)?),
        false => None,
    };
    let strings = Some((string_objects(module, &entry.strings)?, entry.strings.len()));
    // The constant pool, whose snapshots `startup_restore` rebuilds.
    let constants = match !entry.constants.is_empty() {
        true => {
            let mut d = cranelift_module::DataDescription::new();
            d.define(entry.constants.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>().into_boxed_slice());
            d.set_align(8);
            let id = module.declare_data("coil_rt_constants", Linkage::Local, false, false).map_err(|e| e.to_string())?;
            module.define_data(id, &d).map_err(|e| e.to_string())?;
            Some((id, entry.constants.len()))
        }
        false => None,
    };
    let ffi = coil_ffi_tables(module, entry, statics, bodies, plan, &ids)?;
    if plan.embed {
        define_api(module, &ids, common::RUNTIME_EMBED_ENTRIES.iter().chain(common::RUNTIME_LOADER_ENTRIES))?;
    }
    if plan.stops.is_some() {
        define_api(module, &ids, common::RUNTIME_DEBUG_ENTRIES.iter())?;
    }
    if start.is_none() && !plan.refused.is_empty() {
        // The start calls a body with no code, however far down.
        let reasons = plan.refused.iter().filter(|(_, why)| why != CALLS_REFUSED);
        return Err(reasons.map(|(name, why)| format!("`{name}` has no native code: {why}")).collect::<Vec<_>>().join("; "));
    }
    define_entry_points(module, entry, body_ids, start, CoilMain { classes: &entry.class_kinds, ffi, statics: static_slots(bodies), options: entry.memory_options, report: report.and(finish), embed: plan.embed.then(|| ids.rt_ids.borrow().get(common::RUNTIME_EMBED_NEW).copied()).flatten(), init, task_main, shutdown, cycles, born, threads, texts, messages, blocking, strings, constants, entries: (table_id, count), case_starts })?;
    if !plan.embed {
        define_no_runtime_new(module)?;
    }
    Ok(Ok((ids, compiled)))
}

/// The cache line: what functions start on, and what a program's code
/// section starts on and is rounded up to.
const TEXT_LINE: u64 = 64;

/// Start the program's code section on a cache line and round its size up
/// to one. What is linked after it then keeps its place in the cache
/// lines whatever size the program's code is: a program that grows by a
/// few functions does not move them across a line (#3182).
fn pad_text(object: &mut cranelift_object::object::write::Object<'_>) {
    let text = object.section_id(cranelift_object::object::write::StandardSection::Text);
    object.append_section_data(text, &[], TEXT_LINE);
}

/// What a debugger is told of each compiled function of `bodies`, by the
/// number of its id.
fn debug_funcs(bodies: &[NativeBody], ids: &Ids, debug: &common::ProgramDebug) -> Vec<dwarf::DebugFunc<u32>> {
    let names = debug_names(bodies, ids);
    let funcs = ids.lines.take().into_iter();
    funcs
        .filter_map(|f| Some(dwarf::DebugFunc { at: f.id.as_u32(), name: names.get(&f.id)?.clone(), len: f.len, lines: f.lines, frame: f.frame, locals: debug_func_locals(bodies, ids, f.id, f.labels, debug) }))
        .collect()
}

/// The named locals of function `id` (a body's own code; none for its pad
/// or entry), each with where its labelled values are.
fn debug_func_locals(bodies: &[NativeBody], ids: &Ids, id: FuncId, labels: dwarf::LabelRanges, debug: &common::ProgramDebug) -> Vec<(common::DebugLocal, dwarf::VarRanges)> {
    if labels.is_empty() {
        return Vec::new();
    }
    let Some((&i, _)) = ids.imp.iter().find(|(_, f)| **f == id) else { return Vec::new() };
    let Some(locals) = debug.fn_locals.iter().find(|f| f.function == bodies[i].name) else { return Vec::new() };
    labels.into_iter().filter_map(|(k, rs)| Some((locals.locals.get(k as usize)?.clone(), rs))).collect()
}

/// The name a debugger shows for each compiled function of `bodies`: a
/// body's own, and its `defer` cleanup pad's.
fn debug_names(bodies: &[NativeBody], ids: &Ids) -> HashMap<FuncId, String> {
    let mut names = HashMap::default();
    for (&i, &id) in &ids.imp {
        names.insert(id, bodies[i].name.clone());
    }
    for (&i, &id) in &ids.pad {
        names.insert(id, format!("{} (defer)", bodies[i].name));
    }
    for (&i, &id) in &ids.entry {
        names.insert(id, format!("{} (entry)", bodies[i].name));
    }
    names
}

/// The C symbols an AOT object defines for whoever links it
/// (docs/internals/embedding.md).
#[derive(Clone, Debug, Default)]
pub struct AotEntryPoints {
    /// Define `main`, which sets up the context and calls the program's
    /// start: the program has a `main`. A library for a host application has none.
    pub main: bool,
    /// The program's `extern fn`s: each a C function of its name that
    /// calls the runtime's `coil_native_export` on its body.
    pub exports: Vec<common::ExportedFn>,
    /// The program's debug info: write DWARF for the code (function names,
    /// source lines) into the object. `None`: none.
    pub debug: Option<common::ProgramDebug>,
    /// The CPUs the code runs on (`--target-cpu`).
    pub target_cpu: TargetCpu,
    /// The target triple the object is for (`--target`), such as
    /// `aarch64-apple-darwin`; `None`: the host's.
    pub target: Option<String>,
    /// The strategy has byte hooks of its own: they give the runtime
    /// written in Coil its blocks.
    pub byte_hooks: bool,
    /// The strategy's settings, which the runtime written in Coil keeps in
    /// its state.
    pub memory_options: common::MemoryOptions,
    /// The program's debug tables, which the runtime written in Coil reads
    /// its panic report from (rendered when the object is written).
    pub report_debug: Option<common::ProgramDebug>,
    /// The program's string table, which an executable on the runtime
    /// written in Coil carries as objects.
    pub strings: Vec<String>,
    /// The program's constant pool (the snapshots its startup restores),
    /// which an executable on the runtime written in Coil carries as data.
    pub constants: Vec<u64>,
    /// The program's `extern struct`s, by id, which an executable on the
    /// runtime written in Coil carries as data.
    pub structs: Vec<common::CStructLayout>,
    /// The word kinds of its classes' fields, which an executable on the
    /// runtime written in Coil carries as the tables the release hooks read
    /// ([`class_tables`]).
    pub class_kinds: Vec<common::ClassWordKinds>,
    /// On the runtime written in Coil, a call of program code to one of
    /// the runtime's small bodies takes the body in place
    /// ([`inline_runtime_calls`]): the program is optimized.
    pub inline_runtime: bool,
    /// Count the copies and shares of copy-on-write by the site that made
    /// them (`--cow-report`), in the table [`COW_COUNTS`] points at.
    pub cow_report: bool,
    /// The program's ops, for a debugger that stops at them ([`stops`]).
    pub stops: Option<stops::Stops>,
}

/// The alignment of the blocks the runtime writes all the time and of those
/// every thread reads. Without it the free gate at the heap's end was on the
/// cache line of the main thread's allocation counters, and every thread
/// waited for that line at each release. 128: a processor fetches lines in
/// pairs, and Apple's are that long.
const OWN_LINE: u64 = 128;

/// The heap the strategy hooks read, for the runtime written in Coil: zero
/// but for its tables of plain and wide classes (`HEAP_CLASS_PLAIN`,
/// `HEAP_CLASS_WIDE`), by which a release frees an instance in place. The
/// runtime clears a class's entries when the program registers its `drop`.
fn coil_heap<M: Module>(module: &mut M, classes: &[common::ClassWordKinds]) -> Result<cranelift_module::DataId, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut heap = cranelift_module::DataDescription::new();
    let mut bytes = vec![0; HEAP_BYTES];
    let (plain, wide) = class_plans(classes);
    if !plain.is_empty() {
        let [at, wide_at, len] = HEAP_CLASS_TABLES.map(|o| o as usize);
        bytes[len..][..8].copy_from_slice(&(plain.len() as u64).to_le_bytes());
        let mut table = cranelift_module::DataDescription::new();
        table.define(plain.iter().chain(&wide).flat_map(|w| w.to_le_bytes()).collect());
        table.set_align(8);
        let id = module.declare_data("coil_rt_classes", Linkage::Local, true, false).map_err(e)?;
        module.define_data(id, &table).map_err(e)?;
        let gv = module.declare_data_in_data(id, &mut heap);
        heap.write_data_addr(at as u32, gv, 0);
        heap.write_data_addr(wide_at as u32, gv, 4 * plain.len() as i64);
    }
    heap.define(bytes.into_boxed_slice());
    heap.set_align(OWN_LINE);
    let id = module.declare_data("coil_rt_heap", Linkage::Local, true, false).map_err(e)?;
    module.define_data(id, &heap).map_err(e)?;
    Ok(id)
}

/// Define `entry`'s `main` and exports in `module`.
/// `start` is the entry of the program's native start ([`coil_runtime::start_body`]).
fn define_entry_points<M: Module>(module: &mut M, entry: &AotEntryPoints, body_ids: &StdHashMap<String, u32>, start: Option<FuncId>, coil: CoilMain) -> Result<(), String> {
    if entry.main || coil.embed.is_some() {
        define_coil_main(module, start.ok_or("the program has no native start")?, coil)?;
    }
    let mut defined = Vec::new();
    if !entry.exports.is_empty() {
        define_exports(module, entry, body_ids, &mut defined)?;
    }
    export_name_table(module, &defined)
}

/// Byte offset in the state of the runtime written in Coil of its table of
/// shared unit variants, and the table's length (`RT_UNITS` and
/// `unit_enum` in `compiler/src/prelude/rt.coil`).
const COIL_RT_UNITS: i32 = 256;
const COIL_RT_UNITS_LEN: usize = 256;

/// Stack the runtime written in Coil leaves native code below `main`'s
/// frame before it traps, when it could reserve no deep stack (a main
/// thread's stack is 8 MiB on Linux and macOS).
const COIL_RT_STACK: i64 = 7 << 20;

/// What `main` on the runtime written in Coil needs besides the start.
struct CoilMain<'a> {
    /// [`AotEntryPoints::class_kinds`].
    classes: &'a [common::ClassWordKinds],
    /// The program's count of static slots.
    statics: usize,
    /// The strategy's settings.
    options: common::MemoryOptions,
    /// `coil_rt::finish`, the panic report and the cleanup pads.
    report: Option<FuncId>,
    /// In a library for a host: `coil_rt::em_new`, which
    /// `coil_runtime_new` calls in place of the start.
    embed: Option<FuncId>,
    /// `coil_rt::init`, the heap's setup.
    init: Option<FuncId>,
    /// `coil_rt::task_main`, where a task's stack starts: its address goes
    /// to the runtime's state (`RT_TASK_MAIN`).
    task_main: Option<FuncId>,
    /// In a program with a `#[realtime]` function: the host natives one
    /// should not call ([`blocking_names`]).
    blocking: Option<cranelift_module::DataId>,
    /// `coil_rt::shutdown`, the `drop`s owed at the program's end.
    shutdown: Option<FuncId>,
    /// `coil_rt::cycles`, in a program whose types can close a cycle, or
    /// `coil_rt::trace` in one that traces.
    cycles: Option<FuncId>,
    /// How the objects native code makes are born (`RT_BORN`): 0 counted, 1
    /// immortal ([`Plan::born_count`]), 2 also traced ([`Plan::born_traced`]).
    born: i64,
    /// `coil_rt::thread_main`, `thread_free` and `thread_exit`, in a
    /// program that calls a thread native: the state keeps the first two
    /// (`RT_THREAD_MAIN`, `RT_THREAD_FREE`), and `main` ends with the last.
    threads: [Option<FuncId>; 3],
    /// The program's table of entries (`coil_aot_entries`) and its length.
    entries: (cranelift_module::DataId, usize),
    /// Its table of texts (`coil_rt::report`'s doc).
    texts: Option<cranelift_module::DataId>,
    /// The table of the runtime's own texts ([`runtime_texts`]).
    messages: Option<cranelift_module::DataId>,
    /// The table of the program's string objects ([`string_objects`]) and
    /// its length.
    strings: Option<(cranelift_module::DataId, usize)>,
    /// The program's constant pool and its length in words
    /// (`RT_CONSTANTS` in `compiler/src/prelude/rt.coil`).
    constants: Option<(cranelift_module::DataId, usize)>,
    /// What its calls of C functions read.
    ffi: CoilFfi,
    /// In a test run, each case's start ([`coil_runtime::case_starts`]), by its number
    /// (`None`: a case the compile dropped): `main` then
    /// calls the start the word `coil_test_start` holds, which a run sets to
    /// one of `coil_test_starts` (`main`'s own start until then).
    case_starts: Vec<Option<FuncId>>,
}

/// The tables the runtime written in Coil's calls of C functions read, each
/// only in a program that needs it.
#[derive(Default)]
struct CoilFfi {
    /// The addresses of the C struct layouts, by id (`RT_STRUCTS` in
    /// `compiler/src/prelude/rt.coil`).
    structs: Option<cranelift_module::DataId>,
    /// The linked functions and their count (`RT_LINKED`).
    linked: Option<(cranelift_module::DataId, usize)>,
    /// The C function pointers of functions passed as values, and their
    /// count (`RT_THUNKS`).
    thunks: Option<(cranelift_module::DataId, usize)>,
}

/// The C functions `bodies` call.
fn extern_symbols<'b>(bodies: &'b [NativeBody], plan: &Plan) -> HashSet<&'b str> {
    plan.compile
        .iter()
        .flat_map(|&i| bodies[i].mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| match i {
            MirInst::ExternCall { sig, .. } => Some(sig.symbol.as_str()),
            _ => None,
        })
        .collect()
}

/// The program's [`CoilFfi`].
fn coil_ffi_tables<M: Module>(module: &mut M, entry: &AotEntryPoints, statics: &[(String, String)], bodies: &[NativeBody], plan: &Plan, ids: &Ids) -> Result<CoilFfi, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    // An `extern fn` may take or return a C struct.
    if entry.exports.is_empty() && !uses_ffi(bodies) && !plan.compile.iter().any(|&i| bodies[i].mir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::ExternCall { .. }))) {
        return Ok(CoilFfi::default());
    }
    let words = |module: &mut M, words: &[u64]| -> Result<cranelift_module::DataId, String> {
        let mut d = cranelift_module::DataDescription::new();
        d.define(words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>().into_boxed_slice());
        d.set_align(8);
        let id = module.declare_anonymous_data(false, false).map_err(e)?;
        module.define_data(id, &d).map_err(e)?;
        Ok(id)
    };
    let mut out = CoilFfi::default();
    if !entry.structs.is_empty() {
        let mut table = cranelift_module::DataDescription::new();
        table.define(vec![0u8; 8 * entry.structs.len()].into_boxed_slice());
        table.set_align(8);
        for (i, s) in entry.structs.iter().enumerate() {
            let id = words(module, &s.runtime_row())?;
            let gv = module.declare_data_in_data(id, &mut table);
            table.write_data_addr((8 * i) as u32, gv, 0);
        }
        let id = module.declare_data("coil_rt_structs", Linkage::Local, false, false).map_err(e)?;
        module.define_data(id, &table).map_err(e)?;
        out.structs = Some(id);
    }
    // The functions the program's startup looks up, not the runtime's own.
    let named: HashSet<&str> = entry.strings.iter().map(String::as_str).collect();
    let linked: Vec<&(String, String)> = statics.iter().filter(|(_, sym)| named.contains(sym.as_str()) && !rt_builtin(sym)).collect();
    if uses_ffi(bodies) && !linked.is_empty() {
        let mut table = cranelift_module::DataDescription::new();
        table.define(vec![0u8; 24 * linked.len()].into_boxed_slice());
        table.set_align(8);
        for (i, (lib, sym)) in linked.iter().enumerate() {
            for (k, text) in [lib, sym].into_iter().enumerate() {
                let mut d = cranelift_module::DataDescription::new();
                d.define(text.bytes().chain([0]).collect::<Vec<u8>>().into_boxed_slice());
                let id = module.declare_anonymous_data(false, false).map_err(e)?;
                module.define_data(id, &d).map_err(e)?;
                let gv = module.declare_data_in_data(id, &mut table);
                table.write_data_addr((24 * i + 8 * k) as u32, gv, 0);
            }
            let id = match module.get_name(sym) {
                Some(cranelift_module::FuncOrDataId::Func(id)) => id,
                _ => {
                    let sig = module.make_signature();
                    module.declare_function(sym, Linkage::Import, &sig).map_err(e)?
                }
            };
            let f = module.declare_func_in_data(id, &mut table);
            table.write_function_addr((24 * i + 16) as u32, f);
        }
        let id = module.declare_data("coil_rt_linked", Linkage::Local, false, false).map_err(e)?;
        module.define_data(id, &table).map_err(e)?;
        out.linked = Some((id, linked.len()));
    }
    if let Some(cb) = &ids.cb
        && !cb.values.is_empty()
    {
        let mut table = cranelift_module::DataDescription::new();
        table.define(cb.values.iter().flat_map(|&(pc, aux)| [u64::from(pc), u64::from(aux), 0]).flat_map(u64::to_le_bytes).collect::<Vec<u8>>().into_boxed_slice());
        table.set_align(8);
        for (i, key) in cb.values.iter().enumerate() {
            let f = module.declare_func_in_data(cb.thunks[key], &mut table);
            table.write_function_addr((24 * i + 16) as u32, f);
        }
        let id = module.declare_data("coil_rt_thunks", Linkage::Local, false, false).map_err(e)?;
        module.define_data(id, &table).map_err(e)?;
        out.thunks = Some((id, cb.values.len()));
    }
    Ok(out)
}

/// The program's `strings` as objects in the object's data
/// ([`static_string_image`]), and the table of their addresses,
/// which the context names as its string cache.
fn string_objects<M: Module>(module: &mut M, strings: &[String]) -> Result<cranelift_module::DataId, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut table = cranelift_module::DataDescription::new();
    table.define(vec![0u8; 8 * strings.len().max(1)].into_boxed_slice());
    table.set_align(8);
    for (i, text) in strings.iter().enumerate() {
        let (image, at) = static_string_image(text);
        let mut d = cranelift_module::DataDescription::new();
        d.define(image.into_boxed_slice());
        d.set_align(16);
        if let Some(at) = at {
            let mut t = cranelift_module::DataDescription::new();
            t.define(text.as_bytes().to_vec().into_boxed_slice());
            let tid = module.declare_anonymous_data(false, false).map_err(e)?;
            module.define_data(tid, &t).map_err(e)?;
            let gv = module.declare_data_in_data(tid, &mut d);
            d.write_data_addr(at as u32, gv, 0);
        }
        // Writable: the object's hash is computed in place.
        let id = module.declare_anonymous_data(true, false).map_err(e)?;
        module.define_data(id, &d).map_err(e)?;
        let gv = module.declare_data_in_data(id, &mut table);
        table.write_data_addr((8 * i) as u32, gv, 0);
    }
    let id = module.declare_data("coil_rt_strings", Linkage::Local, false, false).map_err(e)?;
    module.define_data(id, &table).map_err(e)?;
    Ok(id)
}

/// The table of [`common::RUNTIME_TEXTS`] as C strings (`RT_TEXTS` in
/// `compiler/src/prelude/rt.coil`).
fn runtime_texts<M: Module>(module: &mut M) -> Result<cranelift_module::DataId, String> {
    text_table(module, "coil_rt_texts", common::RUNTIME_TEXTS.iter().map(|(_, text)| Some(*text)))
}

/// The host natives a `#[realtime]` call should not make, by id: each one's
/// name, or no text (`RT_BLOCKING` in `compiler/src/prelude/rt.coil`).
fn blocking_names<M: Module>(module: &mut M) -> Result<cranelift_module::DataId, String> {
    text_table(module, "coil_rt_blocking", (0..common::HOST_NATIVES.len()).map(common::host_may_block))
}

/// The table `name` of the addresses of `texts` as C strings (0: none).
fn text_table<'t, M: Module>(module: &mut M, name: &str, texts: impl Iterator<Item = Option<&'t str>>) -> Result<cranelift_module::DataId, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let texts: Vec<Option<&str>> = texts.collect();
    let mut table = cranelift_module::DataDescription::new();
    table.define(vec![0u8; 8 * texts.len()].into_boxed_slice());
    table.set_align(8);
    for (i, text) in texts.into_iter().enumerate() {
        let Some(text) = text else { continue };
        let mut d = cranelift_module::DataDescription::new();
        d.define(text.bytes().chain([0]).collect::<Vec<u8>>().into_boxed_slice());
        let id = module.declare_anonymous_data(false, false).map_err(e)?;
        module.define_data(id, &d).map_err(e)?;
        let gv = module.declare_data_in_data(id, &mut table);
        table.write_data_addr((8 * i) as u32, gv, 0);
    }
    let id = module.declare_data(name, Linkage::Local, false, false).map_err(e)?;
    module.define_data(id, &table).map_err(e)?;
    Ok(id)
}

/// The panic report's table of texts (`coil_rt::report`'s doc): the fixed
/// pieces, the trap messages, and each of `sites`' location, frame
/// lines and kind ([`common::SiteReport`]) as `debug` renders them.
fn report_table<M: Module>(module: &mut M, sites: &[NativeSite], debug: &common::ProgramDebug) -> Result<cranelift_module::DataId, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut texts: HashMap<Vec<u8>, cranelift_module::DataId> = HashMap::default();
    let mut text = |module: &mut M, bytes: Vec<u8>| -> Result<cranelift_module::DataId, String> {
        if let Some(&id) = texts.get(&bytes) {
            return Ok(id);
        }
        let mut d = cranelift_module::DataDescription::new();
        let mut z = bytes.clone();
        z.push(0);
        d.define(z.into_boxed_slice());
        let id = module.declare_anonymous_data(false, false).map_err(e)?;
        module.define_data(id, &d).map_err(e)?;
        texts.insert(bytes, id);
        Ok(id)
    };
    // `None`: a zero word.
    let mut words: Vec<Result<u64, cranelift_module::DataId>> = Vec::new();
    for piece in ["panic: ", " at ", "\n", "  ... repeated ", " more times", "COIL_BACKTRACE"] {
        words.push(Err(text(module, piece.as_bytes().to_vec())?));
    }
    let digits: Vec<u8> = (b'0'..=b'9').flat_map(|d| [d, 0]).collect();
    // Each digit is NUL-terminated already; the table's own NUL ends the last.
    words.push(Err(text(module, digits[..19].to_vec())?));
    words.push(Ok(TRAP_EXPLICIT));
    let traps = TRAP_BUDGET + 1;
    words.push(Ok(traps));
    for code in 0..traps {
        words.push(match trap_message(code) {
            Some(m) => Err(text(module, m.as_bytes().to_vec())?),
            None => Ok(0),
        });
    }
    words.push(Ok(sites.len() as u64));
    let rendered: Vec<_> = sites.iter().map(|&s| common::native_site_report(debug, s)).collect();
    for r in &rendered {
        words.push(match &r.loc {
            Some(l) => Err(text(module, l.as_bytes().to_vec())?),
            None => Ok(0),
        });
    }
    for r in &rendered {
        words.push(match r.lines.is_empty() {
            true => Ok(0),
            false => Err(text(module, r.lines.iter().flat_map(|l| l.bytes().chain(*b"\n")).collect())?),
        });
    }
    // `SITE_COLD`, `SITE_WORKER`, `SITE_FORK`.
    for r in &rendered {
        words.push(Ok(u64::from(r.cold) | u64::from(r.worker) << 1 | u64::from(r.fork) << 2));
    }
    let mut table = cranelift_module::DataDescription::new();
    let mut bytes = vec![0u8; 8 * words.len()];
    for (i, w) in words.iter().enumerate() {
        if let Ok(v) = w {
            bytes[8 * i..8 * i + 8].copy_from_slice(&v.to_le_bytes());
        }
    }
    table.define(bytes.into_boxed_slice());
    table.set_align(8);
    for (i, w) in words.iter().enumerate() {
        if let Err(id) = w {
            let gv = module.declare_data_in_data(*id, &mut table);
            table.write_data_addr((8 * i) as u32, gv, 0);
        }
    }
    let id = module.declare_data("coil_rt_report_texts", Linkage::Local, false, false).map_err(e)?;
    module.define_data(id, &table).map_err(e)?;
    Ok(id)
}

/// `main` of an executable on the runtime written in Coil: its context,
/// trace buffer and statics are zeroed data of the object; it fills the
/// context and calls the program's start (`start`, an entry). When a panic
/// unwound out of it, it clears the bail, calls the panic report and
/// returns `1`; else `0`.
///
/// A library for a host ([`CoilMain::embed`]) has `coil_runtime_new`
/// instead: that context is what each runtime's own is copied from, so it
/// fills it, the same every time, and passes it to `coil_rt::em_new` with
/// the start and the size of the block the strategy hooks read.
fn define_coil_main<M: Module>(module: &mut M, start: FuncId, coil: CoilMain) -> Result<(), String> {
    let statics = coil.statics;
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let zeroed = |module: &mut M, name: &str, bytes: Vec<u8>| -> Result<cranelift_module::DataId, String> {
        let mut d = cranelift_module::DataDescription::new();
        d.define(bytes.into_boxed_slice());
        d.set_align(OWN_LINE);
        let id = module.declare_data(name, Linkage::Local, true, false).map_err(e)?;
        module.define_data(id, &d).map_err(e)?;
        Ok(id)
    };
    let ctx_data = zeroed(module, "coil_rt_ctx", vec![0; NATIVE_CTX_BYTES])?;
    // The trace: its count of sites, its capacity, then the sites.
    let mut trace = vec![0u8; 8 + 4 * COIL_RT_TRACE_SITES as usize];
    trace[4..8].copy_from_slice(&COIL_RT_TRACE_SITES.to_le_bytes());
    let trace_data = zeroed(module, "coil_rt_trace", trace)?;
    let statics_data = zeroed(module, "coil_rt_statics", vec![0; 8 * statics.max(1)])?;
    // The runtime's state (`compiler/src/prelude/rt.coil`, `RT_*`) with
    // the slot size of each size class, the heap the strategy hooks read,
    // its count block and the nursery cursors.
    let mut rt = vec![0u8; COIL_RT_CLASSES + 4 * COIL_RT_MAX_CLASSES + COIL_RT_TAIL];
    for (i, size) in coil_runtime::layout::class_slots().into_iter().enumerate() {
        rt[COIL_RT_CLASSES + 4 * i..][..4].copy_from_slice(&size.to_le_bytes());
    }
    let o = coil.options;
    for (i, v) in [o.capacity, o.gc_threshold, o.growth_factor, o.max_depth].into_iter().enumerate() {
        // Past what an address space holds, it is no limit.
        rt[COIL_RT_OPTIONS + 8 * i..][..8].copy_from_slice(&v.min(1 << 62).to_le_bytes());
    }
    rt[COIL_RT_BORN..][..8].copy_from_slice(&coil.born.to_le_bytes());
    let rt_data = zeroed(module, "coil_rt_state", rt)?;
    let heap_data = coil_heap(module, coil.classes)?;
    let counts_data = zeroed(module, "coil_rt_counts", vec![0; COUNTS_BYTES])?;
    let bumps_data = zeroed(module, "coil_rt_bumps", vec![0; COIL_RT_MAX_CLASSES * BUMP_BYTES as usize])?;
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    let mut sig = module.make_signature();
    let name = match coil.embed {
        Some(_) => {
            sig.returns.push(AbiParam::new(types::I64));
            "coil_runtime_new"
        }
        None => {
            sig.params.extend([AbiParam::new(types::I32), AbiParam::new(types::I64)]);
            sig.returns.push(AbiParam::new(types::I32));
            "main"
        }
    };
    let main = module.declare_function(name, Linkage::Export, &sig).map_err(e)?;
    ctx.func.signature = sig;
    let callee = module.declare_func_in_func(start, &mut ctx.func);
    let embed = coil.embed.map(|f| module.declare_func_in_func(f, &mut ctx.func));
    let report = coil.report.map(|r| module.declare_func_in_func(r, &mut ctx.func));
    let strings = coil.strings.map(|(d, n)| (module.declare_data_in_func(d, &mut ctx.func), n));
    let texts = coil.texts.map(|d| module.declare_data_in_func(d, &mut ctx.func));
    let messages = coil.messages.map(|d| module.declare_data_in_func(d, &mut ctx.func));
    let blocking = coil.blocking.map(|d| module.declare_data_in_func(d, &mut ctx.func));
    let cg = module.declare_data_in_func(ctx_data, &mut ctx.func);
    let tg = module.declare_data_in_func(trace_data, &mut ctx.func);
    let sg = module.declare_data_in_func(statics_data, &mut ctx.func);
    // Defined with the runtime's bodies (`define_fibers`).
    let fibers = matches!(module.isa().triple().architecture, target_lexicon::Architecture::X86_64 | target_lexicon::Architecture::Aarch64(_));
    let fiber_start = match coil.init.filter(|_| fibers) {
        Some(_) => {
            let mut sig = module.make_signature();
            sig.params.extend((0..5).map(|_| AbiParam::new(types::I64)));
            let id = module.declare_function("coil_rt_fiber_start", Linkage::Local, &sig).map_err(e)?;
            Some(module.declare_func_in_func(id, &mut ctx.func))
        }
        None => None,
    };
    let init = coil.init.map(|f| module.declare_func_in_func(f, &mut ctx.func));
    let task_main = coil.task_main.map(|f| module.declare_func_in_func(f, &mut ctx.func));
    let shutdown = coil.shutdown.map(|f| module.declare_func_in_func(f, &mut ctx.func));
    let cycles = coil.cycles.map(|f| module.declare_func_in_func(f, &mut ctx.func));
    let [thread_main, thread_free, thread_exit] = coil.threads.map(|f| f.map(|f| module.declare_func_in_func(f, &mut ctx.func)));
    let constants = coil.constants.map(|(d, n)| (module.declare_data_in_func(d, &mut ctx.func), n));
    let structs = coil.ffi.structs.map(|d| module.declare_data_in_func(d, &mut ctx.func));
    let [linked, thunks] = [coil.ffi.linked, coil.ffi.thunks].map(|t| t.map(|(d, n)| (module.declare_data_in_func(d, &mut ctx.func), n)));
    let entries = (module.declare_data_in_func(coil.entries.0, &mut ctx.func), coil.entries.1);
    let chosen = match coil.case_starts.is_empty() || coil.embed.is_some() {
        true => None,
        false => {
            let mut table = cranelift_module::DataDescription::new();
            table.define_zeroinit(8 * coil.case_starts.len());
            table.set_align(8);
            for (k, f) in coil.case_starts.iter().enumerate() {
                let Some(f) = *f else { continue };
                let f = module.declare_func_in_data(f, &mut table);
                table.write_function_addr(8 * k as u32, f);
            }
            let id = module.declare_data(CASE_STARTS, Linkage::Export, false, false).map_err(e)?;
            module.define_data(id, &table).map_err(e)?;
            let mut word = cranelift_module::DataDescription::new();
            word.define_zeroinit(8);
            word.set_align(8);
            let f = module.declare_func_in_data(start, &mut word);
            word.write_function_addr(0, f);
            let id = module.declare_data(CASE_START, Linkage::Export, true, false).map_err(e)?;
            module.define_data(id, &word).map_err(e)?;
            let sig = ctx.func.import_signature(module.declarations().get_function_decl(start).signature.clone());
            Some((module.declare_data_in_func(id, &mut ctx.func), sig))
        }
    };
    let blocks = [(rt_data, NATIVE_CTX_RT), (heap_data, NATIVE_CTX_HEAP), (counts_data, NATIVE_CTX_ALLOC_COUNTS), (bumps_data, NATIVE_CTX_ALLOC_BUMPS)]
        .map(|(d, at)| (module.declare_data_in_func(d, &mut ctx.func), at));
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let t = MemFlagsData::trusted();
    let cx = b.ins().symbol_value(types::I64, cg);
    let tr = b.ins().symbol_value(types::I64, tg);
    b.ins().store(t, tr, cx, NATIVE_CTX_TRACE);
    let st = b.ins().symbol_value(types::I64, sg);
    b.ins().store(t, st, cx, NATIVE_CTX_STATICS);
    let n = b.ins().iconst(types::I64, statics as i64);
    b.ins().store(t, n, cx, NATIVE_CTX_STATICS_LEN);
    if let Some((table, len)) = strings {
        let at = b.ins().symbol_value(types::I64, table);
        b.ins().store(t, at, cx, NATIVE_CTX_STRING_CACHE);
        let n = b.ins().iconst(types::I64, len as i64);
        b.ins().store(t, n, cx, NATIVE_CTX_STRINGS_LEN);
    }
    for (gv, at) in blocks {
        let addr = b.ins().symbol_value(types::I64, gv);
        b.ins().store(t, addr, cx, at);
    }
    {
        // The entries, for calls of function values (`RT_ENTRIES`,
        // `RT_NENTRIES` in `compiler/src/prelude/rt.coil`).
        let rt = b.ins().load(types::I64, t, cx, NATIVE_CTX_RT);
        let table = b.ins().symbol_value(types::I64, entries.0);
        b.ins().store(t, table, rt, 88);
        let n = b.ins().iconst(types::I64, entries.1 as i64);
        b.ins().store(t, n, rt, 96);
        // The report's texts (`RT_REPORT`), which name a task's panic, and
        // where a task's stack starts (`RT_TASK_MAIN`).
        if let Some(texts) = texts {
            let tx = b.ins().symbol_value(types::I64, texts);
            b.ins().store(t, tx, rt, 152);
        }
        if let Some(messages) = messages {
            let at = b.ins().symbol_value(types::I64, messages);
            b.ins().store(t, at, rt, COIL_RT_TASK_MAIN + 48);
        }
        if let Some(names) = blocking {
            let at = b.ins().symbol_value(types::I64, names);
            b.ins().store(t, at, rt, COIL_RT_BLOCKING);
        }
        if let Some(f) = task_main {
            let at = b.ins().func_addr(types::I64, f);
            b.ins().store(t, at, rt, COIL_RT_TASK_MAIN);
        }
        for (f, at) in [(thread_free, COIL_RT_THREADS), (thread_main, COIL_RT_THREADS + 8), (cycles, COIL_RT_CYCLES)] {
            if let Some(f) = f {
                let code = b.ins().func_addr(types::I64, f);
                b.ins().store(t, code, rt, at);
            }
        }
        if let Some(structs) = structs {
            let at = b.ins().symbol_value(types::I64, structs);
            b.ins().store(t, at, rt, COIL_RT_STRUCTS);
        }
        for (table, off) in [(constants, COIL_RT_TASK_MAIN + 32), (linked, COIL_RT_LINKED), (thunks, COIL_RT_THUNKS)] {
            let Some((table, len)) = table else { continue };
            let at = b.ins().symbol_value(types::I64, table);
            b.ins().store(t, at, rt, off);
            let n = b.ins().iconst(types::I64, len as i64);
            b.ins().store(t, n, rt, off + 8);
        }
    }
    if let Some(new) = embed {
        let code = b.ins().func_addr(types::I64, callee);
        let heap = b.ins().iconst(types::I64, HEAP_BYTES as i64);
        let call = b.ins().call(new, &[cx, code, heap]);
        let r = b.inst_results(call)[0];
        b.ins().return_(&[r]);
        b.seal_all_blocks();
        b.finalize(fcfg);
        return module.define_function(main, &mut ctx).map_err(|e| format!("cranelift coil_runtime_new: {e:?}"));
    }
    if let Some(init) = init {
        let params = b.block_params(blk).to_vec();
        let argc = b.ins().sextend(types::I64, params[0]);
        let call = b.ins().call(init, &[cx, argc, params[1]]);
        let ok = b.inst_results(call)[0];
        let (go, fail) = (b.create_block(), b.create_block());
        b.ins().brif(ok, go, &[], fail, &[]);
        b.switch_to_block(fail);
        let one = b.ins().iconst(types::I32, 1);
        b.ins().return_(&[one]);
        b.switch_to_block(go);
    }
    let sp = b.ins().get_stack_pointer(types::I64);
    let limit = b.ins().iadd_imm_s(sp, -COIL_RT_STACK);
    b.ins().store(t, limit, cx, NATIVE_CTX_STACK_LIMIT);
    let none = b.ins().iconst(types::I64, 0);
    // On the deep stack `init` reserved, so recursion goes as deep as on
    // the ordinary runtime; else on this one.
    let (own, deep, ran) = (b.create_block(), b.create_block(), b.create_block());
    let rt = b.ins().load(types::I64, t, cx, NATIVE_CTX_RT);
    let base = b.ins().load(types::I64, t, rt, COIL_RT_MAIN_STACK);
    // The start this run calls: a test run's case, or the program's own.
    let chosen = chosen.map(|(word, sig)| {
        let at = b.ins().symbol_value(types::I64, word);
        (b.ins().load(types::I64, t, at, 0), sig)
    });
    match fiber_start {
        Some(_) => b.ins().brif(base, deep, &[], own, &[]),
        None => b.ins().jump(own, &[]),
    };
    b.switch_to_block(own);
    match chosen {
        Some((code, sig)) => b.ins().call_indirect(sig, code, &[cx, none]),
        None => b.ins().call(callee, &[cx, none]),
    };
    b.ins().jump(ran, &[]);
    b.switch_to_block(deep);
    if let Some(start) = fiber_start {
        let limit = b.ins().iadd_imm_s(base, COIL_RT_STACK_ROOM);
        b.ins().store(t, limit, cx, NATIVE_CTX_STACK_LIMIT);
        let record = b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, 32, 4));
        let record = b.ins().stack_addr(types::I64, record, 0);
        let top = b.ins().iadd_imm_s(base, COIL_RT_DEEP_STACK);
        let code = match chosen {
            Some((code, _)) => code,
            None => b.ins().func_addr(types::I64, callee),
        };
        b.ins().call(start, &[record, top, code, cx, none]);
    }
    b.ins().jump(ran, &[]);
    b.switch_to_block(ran);
    // Cleanup runs on this stack, which may lie below the program's own.
    b.ins().store(t, limit, cx, NATIVE_CTX_STACK_LIMIT);
    b.ins().store(t, limit, rt, COIL_RT_REAL);
    let bail = b.ins().load(types::I64, t, cx, NATIVE_CTX_BAIL);
    let panicked = b.ins().icmp_imm_u(IntCC::NotEqual, bail, 0);
    let code = b.ins().uextend(types::I32, panicked);
    if let (Some(report), Some(texts)) = (report, texts) {
        let (done, show) = (b.create_block(), b.create_block());
        b.ins().brif(panicked, show, &[], done, &[]);
        b.switch_to_block(show);
        // The trap code and the trace stay in the context for it to read.
        let tx = b.ins().symbol_value(types::I64, texts);
        b.ins().call(report, &[cx, tx]);
        b.ins().jump(done, &[]);
        b.switch_to_block(done);
    }
    // What is still live is cleaned up.
    if let Some(f) = shutdown {
        b.ins().call(f, &[cx]);
    }
    // The threads the program neither joined nor detached run to their end.
    if let Some(exit) = thread_exit {
        b.ins().call(exit, &[cx]);
    }
    b.ins().return_(&[code]);
    b.seal_all_blocks();
    b.finalize(fcfg);
    module.define_function(main, &mut ctx).map_err(|e| format!("cranelift main: {e:?}"))?;
    Ok(())
}

/// The prefix of the C functions the runtime written in Coil declares to
/// call a native function through a pointer: `coil_rt_call2(f, a, b)` is
/// `f(a, b)`. No such symbol is linked.
const RT_INDIRECT: &str = "coil_rt_call";

/// The prefix of the C functions the runtime written in Coil declares for
/// the address of one of its own: `coil_rt_code_f()` is where
/// `coil_rt::f` starts, for a signal handler or a thread.
const RT_CODE: &str = "coil_rt_code_";

/// The C function it declares for the address of its one global, a zeroed
/// block of [`RT_GLOBAL_BYTES`]: all a signal handler can reach.
const RT_GLOBAL: &str = "coil_rt_global";

/// Where in it is how many collectors wait for other threads (`G_STILL`).
const RT_GLOBAL_STILL: i32 = 976;

/// The other data whose address it asks for by a C function's name: the C
/// variable `environ`, the program's exports ([`export_name_table`]) and
/// its own texts ([`runtime_texts`]).
const RT_DATA: [(&str, &str, Linkage, bool); 3] = [
    ("coil_rt_environ", "environ", Linkage::Import, true),
    ("coil_rt_exports", "coil_aot_exports", Linkage::Import, false),
    ("coil_rt_messages", "coil_rt_texts", Linkage::Local, false),
];

/// The C functions the runtime written in Coil declares for float math on
/// words (`coil_rt_fadd(a, b)` is the bits of `f64(a) + f64(b)`) and the
/// integer operations its bodies may not spell, which could trap: each
/// compiles to its instructions in place ([`Lower::rt_op`]). No such
/// symbol is linked.
const RT_OPS: [(&str, usize); 19] = [
    // Integer division and the high word of a product, which the caller
    // keeps from trapping (a divisor that is not 0, no `MIN / -1`).
    ("coil_rt_sdiv", 2),
    ("coil_rt_srem", 2),
    ("coil_rt_udiv", 2),
    ("coil_rt_urem", 2),
    ("coil_rt_umulh", 2),
    ("coil_rt_fadd", 2),
    ("coil_rt_fsub", 2),
    ("coil_rt_fmul", 2),
    ("coil_rt_fdiv", 2),
    ("coil_rt_fneg", 1),
    // -1, 0 or 1 by IEEE order; 2 when either is a NaN.
    ("coil_rt_fcmp", 2),
    ("coil_rt_i2f", 1),
    // Truncating as `as int` does: NaN is 0, out of range saturates.
    ("coil_rt_f2i", 1),
    // Rounded to the nearest single and widened back.
    ("coil_rt_round32", 1),
    // The double of a single's 32 bits, and a double's nearest single's.
    ("coil_rt_widen32", 1),
    ("coil_rt_narrow32", 1),
    // The C library's `fmod` and `pow` of two doubles' bits, as Rust's
    // `%` and `powf` are.
    ("coil_rt_fmod", 2),
    ("coil_rt_pow", 2),
    // A string's hash of `(bytes, length, seed)`, as native code's inline
    // `hash_string` computes it.
    ("coil_rt_hash_bytes", 3),
];

/// The C library function an [`RT_OPS`] entry calls on doubles, if any.
fn rt_libm(symbol: &str) -> Option<&'static str> {
    match symbol {
        "coil_rt_fmod" => Some("fmod"),
        "coil_rt_pow" => Some("pow"),
        _ => None,
    }
}

/// Whether `symbol` is one the runtime written in Coil declares for the
/// backend to compile in place ([`RT_INDIRECT`], [`RT_CODE`],
/// [`RT_GLOBAL`], [`RT_DATA`], [`RT_OPS`]).
fn rt_builtin(symbol: &str) -> bool {
    symbol.starts_with(RT_INDIRECT) || symbol.starts_with(RT_CODE) || symbol == RT_GLOBAL || RT_DATA.iter().any(|(s, ..)| *s == symbol) || RT_OPS.iter().any(|(s, _)| *s == symbol)
}

/// The static slots `bodies` read or write: one past the last.
fn static_slots(bodies: &[NativeBody]) -> usize {
    bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| match *i {
            MirInst::LoadStatic { slot, .. } | MirInst::StoreStatic { slot, .. } => Some(slot as usize + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// `coil_aot_exports`, which `coil_export_lookup` reads: the count, then
/// each export's NUL-terminated name and C entry, a pair of addresses.
fn export_name_table<M: Module>(module: &mut M, defined: &[(String, cranelift_module::FuncId)]) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut table = cranelift_module::DataDescription::new();
    let mut bytes = vec![0u8; 8 + 16 * defined.len()];
    bytes[..8].copy_from_slice(&(defined.len() as u64).to_le_bytes());
    table.define(bytes.into_boxed_slice());
    table.set_align(8);
    for (i, (name, f)) in defined.iter().enumerate() {
        let mut d = cranelift_module::DataDescription::new();
        let mut z = name.clone().into_bytes();
        z.push(0);
        d.define(z.into_boxed_slice());
        let nid = module.declare_data(&format!("coil_aot_export_name_{i}"), Linkage::Local, false, false).map_err(e)?;
        module.define_data(nid, &d).map_err(e)?;
        let gv = module.declare_data_in_data(nid, &mut table);
        table.write_data_addr((8 + 16 * i) as u32, gv, 0);
        let fr = module.declare_func_in_data(*f, &mut table);
        table.write_function_addr((16 + 16 * i) as u32, fr);
    }
    let id = module.declare_data("coil_aot_exports", Linkage::Export, false, false).map_err(e)?;
    module.define_data(id, &table).map_err(e)
}

/// Declare `coil_native_export(pc, signature, words, n)`, which every
/// `extern fn`'s C entry calls.
fn declare_export_call<M: Module>(module: &mut M) -> Result<FuncId, String> {
    let mut words = module.make_signature();
    words.params.extend((0..4).map(|_| AbiParam::new(types::I64)));
    words.returns.push(AbiParam::new(types::I64));
    module.declare_function("coil_native_export", Linkage::Import, &words).map_err(|e| e.to_string())
}

/// The C functions a host calls on the runtime written in Coil
/// ([`common::RUNTIME_EMBED_ENTRIES`]), those of the loader of programs and a
/// debugger's: each calls its body on its words.
fn define_api<M: Module>(module: &mut M, ids: &Ids, entries: impl Iterator<Item = &'static (&'static str, &'static str, usize)>) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    for &(symbol, body, n) in entries {
        let id = ids.rt_ids.borrow().get(body).copied().ok_or_else(|| format!("the runtime written in Coil has no `{body}`"))?;
        let mut sig = module.make_signature();
        sig.params.extend((0..n).map(|_| AbiParam::new(types::I64)));
        sig.returns.push(AbiParam::new(types::I64));
        let f = module.declare_function(symbol, Linkage::Export, &sig).map_err(e)?;
        ctx.func.signature = sig;
        let callee = module.declare_func_in_func(id, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let blk = b.create_block();
        b.append_block_params_for_function_params(blk);
        b.switch_to_block(blk);
        let params = b.block_params(blk).to_vec();
        let call = b.ins().call(callee, &params);
        let r = b.inst_results(call)[0];
        b.ins().return_(&[r]);
        b.seal_all_blocks();
        b.finalize(fcfg);
        module.define_function(f, &mut ctx).map_err(|err| format!("cranelift `{symbol}`: {err:?}"))?;
        module.clear_context(&mut ctx);
    }
    Ok(())
}

/// In a library with a `main`, which starts the runtime itself: the
/// runtime's first-call start (`export` in `rt.coil`) names
/// `coil_runtime_new`, which only a library without one defines. Here it
/// is a local function that starts nothing (0), so the library links.
fn define_no_runtime_new<M: Module>(module: &mut M) -> Result<(), String> {
    const NAME: &str = "coil_runtime_new";
    if module.get_name(NAME).is_none() {
        return Ok(());
    }
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut sig = module.make_signature();
    sig.returns.push(AbiParam::new(types::I64));
    let f = module.declare_function(NAME, Linkage::Local, &sig).map_err(e)?;
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let blk = b.create_block();
    b.switch_to_block(blk);
    let zero = b.ins().iconst(types::I64, 0);
    b.ins().return_(&[zero]);
    b.seal_all_blocks();
    b.finalize(module.isa().frontend_config());
    module.define_function(f, &mut ctx).map_err(|err| format!("cranelift `{NAME}`: {err:?}"))
}

/// Define each of `entry`'s exports, adding its name and id to `defined`.
fn define_exports<M: Module>(module: &mut M, entry: &AotEntryPoints, body_ids: &StdHashMap<String, u32>, defined: &mut Vec<(String, cranelift_module::FuncId)>) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    let export_call = declare_export_call(module)?;
    for x in &entry.exports {
        let pc = *body_ids.get(&x.function).ok_or_else(|| format!("`extern fn {}` has no body", x.symbol))?;
        let word = x.sig.encode().ok_or_else(|| format!("`extern fn {}` has no C signature", x.symbol))?;
        let sig = export_signature(module, &x.sig);
        // Defined here, it would take the calls meant for the other one.
        if module.get_name(&x.symbol).is_some() {
            return Err(format!("`extern fn {0}` has the name of a C function the program or its runtime calls: rename it", x.symbol));
        }
        let id = module.declare_function(&x.symbol, Linkage::Export, &sig).map_err(e)?;
        ctx.func.signature = sig;
        let callee = module.declare_func_in_func(export_call, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let ids: Vec<u64> = x.sig.struct_ids().into_iter().map(u64::from).collect();
        thunk_body(&mut b, callee, u64::from(pc), word, &ids);
        b.finalize(fcfg);
        module.define_function(id, &mut ctx).map_err(|err| format!("cranelift export `{}`: {err:?}", x.symbol))?;
        module.clear_context(&mut ctx);
        defined.push((x.symbol.clone(), id));
    }
    Ok(())
}

/// The record of a body with stops, whose first op is `first`.
fn stops_frame<M: Module>(module: &mut M, func: &mut cranelift_codegen::ir::Function, f: &MirFunc, first: u32) -> stops::Frame {
    let word = module.declare_data(stops::DEBUG_HOOK, Linkage::Export, true, false).expect("declared the same each time");
    let hook = module.declare_data_in_func(word, func);
    let mut sig = module.make_signature();
    sig.params.extend([AbiParam::new(types::I64); 3]);
    let sig = func.import_signature(sig);
    let (blocks, binds, words) = stops::layout(f, first);
    let slot = func.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, (words as u32 + 1) * 8, 3));
    stops::Frame { hook, sig, slot, words, blocks, binds }
}

/// The name of an AOT executable's native start ([`coil_runtime::start_body`]).
pub const START_NAME: &str = common::NATIVE_START_NAME;

/// The exported table of a test run's starts, one word per case.
pub const CASE_STARTS: &str = "coil_test_starts";
/// The exported word with the start `main` calls in a test run.
pub const CASE_START: &str = "coil_test_start";
/// The exported word with the table of coverage counts, in a program with
/// probes (`compiler::native_mir::coverage`).
pub const PROBES: &str = "coil_test_probes";
/// The word that points at the counts of a program compiled with
/// [`AotEntryPoints::cow_report`]: its shares, then the copies of each site.
pub const COW_COUNTS: &str = "coil_cow_counts";

/// What extern call of `bodies` the runtime would make (`runtime`: a
/// compiled body calls through [`Lower::runtime_extern_call`]): a call on
/// an argument tuple (`MirFfiOp::Invoke`), or one native code does not
/// place itself. `None` when native code makes every one.
fn runtime_extern_call(bodies: &[NativeBody], runtime: bool) -> Option<&'static str> {
    let invokes = bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts))
        .any(|i| matches!(i, MirInst::Ffi { op: compiler::native_mir::MirFfiOp::Invoke, .. }));
    if invokes {
        Some("an extern call of more than 512 words, or of an arity the compiler cannot check,")
    } else if runtime {
        Some("an extern call of a signature native code cannot place")
    } else {
        None
    }
}

/// Whether `bodies` make an FFI call.
pub fn uses_ffi(bodies: &[NativeBody]) -> bool {
    bodies.iter().flat_map(|b| b.mir.blocks.iter().flat_map(|b| &b.insts)).any(|i| matches!(i, MirInst::Ffi { .. }))
}

/// The ISA of an AOT object (`coil package`): `target`'s (a triple; `None`:
/// the host's), for the CPUs `cpu` names.
fn aot_isa(cpu: &TargetCpu, target: Option<&str>) -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").map_err(|e| e.to_string())?;
    flags.set("enable_verifier", VERIFY_CLIF).map_err(|e| e.to_string())?;
    // Executables are position independent on most hosts.
    flags.set("is_pic", "true").map_err(|e| e.to_string())?;
    flags.set("preserve_frame_pointers", "true").map_err(|e| e.to_string())?;
    flags.set("enable_pinned_reg", "true").map_err(|e| e.to_string())?;
    stack_probes(&mut flags)?;
    wide_returns(&mut flags)?;
    aligned_isa(&aot_isa_builder(cpu, target)?, flags)
}

/// `Err` when `cpu` names no CPU or feature level of `target` (a triple;
/// `None`: the host's), or `target` is not one Cranelift builds for here:
/// what `--target-cpu` and `--target` are checked with before the program
/// compiles.
pub fn check_target_cpu(cpu: &TargetCpu, target: Option<&str>) -> Result<(), String> {
    aot_isa_builder(cpu, target).map(drop)
}

/// The ISA builder for `target` (a triple; `None`: the host's) with the
/// CPU features `cpu` names: the packaging machine's for
/// [`TargetCpu::Native`] (only for the host), else only those every CPU
/// [`TargetCpu`] covers has.
fn aot_isa_builder(cpu: &TargetCpu, target: Option<&str>) -> Result<cranelift_codegen::isa::Builder, String> {
    let host = target.is_none_or(|t| t.parse::<target_lexicon::Triple>().is_ok_and(|t| t == target_lexicon::Triple::host()));
    if *cpu == TargetCpu::Native {
        if !host {
            return Err("`--target-cpu native` is this machine's CPU; with `--target` for another target, name a CPU or feature level (or leave the default baseline)".to_string());
        }
        return cranelift_native::builder().map_err(|e| e.to_string());
    }
    let mut builder = match target {
        Some(triple) if !host => cranelift_codegen::isa::lookup_by_name(&versioned_triple(triple)).map_err(|e| format!("target `{triple}`: {e}"))?,
        _ => cranelift_native::builder_with_options(false).map_err(|e| e.to_string())?,
    };
    // A list of names (`has_lse,has_fp16`, from a target file's `cpu`)
    // enables each.
    let names: Vec<&str> = match cpu {
        TargetCpu::Named(name) => name.split(',').map(str::trim).collect(),
        _ => baseline_cpu(builder.triple()).to_vec(),
    };
    for name in names {
        let arch = builder.triple().architecture;
        builder.enable(name).map_err(|_| format!("`--target-cpu {name}`: not a CPU or feature level for {arch}"))?;
    }
    implied_features(&mut builder)?;
    Ok(builder)
}

/// The oldest iOS a library built for it runs on.
pub const IOS_MIN: &str = "14.0";

/// `triple` with the oldest OS version its objects are for, where the
/// object records one (Mach-O's build version): `aarch64-apple-ios` is
/// `aarch64-apple-ios14.0`, which Xcode's linker checks against the app's.
fn versioned_triple(triple: &str) -> std::borrow::Cow<'_, str> {
    match triple.split_once("-apple-ios") {
        Some((arch, rest)) if !rest.starts_with(|c: char| c.is_ascii_digit()) => format!("{arch}-apple-ios{IOS_MIN}{rest}").into(),
        _ => triple.into(),
    }
}

/// Turn on the x86 features those on imply, which some of Cranelift's
/// presets leave out: `x86-64-v3` has AVX2 and FMA but not AVX, and
/// Cranelift's x64 backend takes `has_avx` for VEX encodings and FMA, so
/// without it the code is the same as for `x86-64-v2`. AVX-512 subsets
/// imply AVX-512F.
fn implied_features(builder: &mut cranelift_codegen::isa::Builder) -> Result<(), String> {
    if builder.triple().architecture != target_lexicon::Architecture::X86_64 {
        return Ok(());
    }
    let probe = builder.finish(settings::Flags::new(settings::builder())).map_err(|e| e.to_string())?;
    let on = |name: &str| probe.isa_flags().iter().any(|f| f.name == name && f.as_bool() == Some(true));
    let avx512 = ["has_avx512bitalg", "has_avx512dq", "has_avx512vl", "has_avx512vbmi", "has_avx512vnni"].into_iter().any(on);
    if avx512 && !on("has_avx512f") {
        builder.enable("has_avx512f").map_err(|e| e.to_string())?;
    }
    if (avx512 || on("has_avx512f") || on("has_avx2") || on("has_fma")) && !on("has_avx") {
        builder.enable("has_avx").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The presets and features of [`TargetCpu::Baseline`] for `triple`:
/// x86-64-v3 (AVX2, FMA, BMI1/2, LZCNT: Intel Haswell and AMD Excavator
/// on, not the Atom-class Celerons and Pentiums before 2021;
/// `--target-cpu x86-64-v2` or `x86-64` reaches those) on x86-64;
/// Armv8.0 on aarch64, plus on macOS what every Apple silicon CPU has
/// (LSE atomics, FP16, dot product). Android's x86-64 ABI is x86-64-v2
/// (SSE4.2, POPCNT): no AVX.
fn baseline_cpu(triple: &target_lexicon::Triple) -> &'static [&'static str] {
    use target_lexicon::{Architecture, Environment, OperatingSystem};
    match (triple.architecture, triple.operating_system) {
        (Architecture::X86_64, OperatingSystem::Linux) if triple.environment == Environment::Android => &["x86-64-v2"],
        (Architecture::X86_64, _) => &["x86-64-v3"],
        (Architecture::Aarch64(_), OperatingSystem::Darwin(_) | OperatingSystem::MacOSX(_)) => &["has_lse", "has_fp16", "has_dotprod"],
        _ => &[],
    }
}

/// The ISA native code is compiled for here: what a code image is only good
/// for, along with the build that made it.
fn jit_isa() -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    mapped_isa(&cranelift_native::builder().map_err(|e| e.to_string())?)
}

/// The ISA of a program another process maps ([`coil_image`]): what
/// [`aot_isa`] compiles for, as code the JIT's loader places.
fn image_isa(cpu: &TargetCpu, target: Option<&str>) -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    mapped_isa(&aot_isa_builder(cpu, target)?)
}

/// `builder`'s ISA for code a [`JITModule`] places in memory.
fn mapped_isa(builder: &cranelift_codegen::isa::Builder) -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").map_err(|e| e.to_string())?;
    flags.set("enable_verifier", VERIFY_CLIF).map_err(|e| e.to_string())?;
    // Profilers and debuggers walk native frames by their frame pointers.
    flags.set("preserve_frame_pointers", "true").map_err(|e| e.to_string())?;
    flags.set("enable_pinned_reg", "true").map_err(|e| e.to_string())?;
    stack_probes(&mut flags)?;
    wide_returns(&mut flags)?;
    aligned_isa(builder, flags)
}

/// The ISA `builder` makes with `flags`, which starts every function on a
/// cache line ([`TEXT_LINE`], or the ISA's preferred function alignment if
/// that is larger) rather than at the least its code needs (1 byte on x64;
/// more only with constants in it). Then a function's loops keep their
/// place in the cache lines and fetch blocks whatever comes before it, so a
/// change that resizes another function does not move a hot loop across a
/// line and swing a benchmark's time with the same instructions (#3182).
/// Cranelift's preferred 32 bytes is not enough: on x86 a hot loop's time
/// still changes with its function's place modulo 64.
fn aligned_isa(builder: &cranelift_codegen::isa::Builder, mut flags: settings::Builder) -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    let probe = builder.finish(settings::Flags::new(flags.clone())).map_err(|e| e.to_string())?;
    let align = u64::from(probe.function_alignment().preferred).max(TEXT_LINE);
    flags.set("log2_min_function_alignment", &align.trailing_zeros().to_string()).map_err(|e| e.to_string())?;
    builder.finish(settings::Flags::new(flags)).map_err(|e| e.to_string())
}

/// Probe each page of a frame larger than one: Windows commits a thread's
/// stack a guard page at a time, so a frame that steps past the guard page
/// faults instead of growing the stack.
fn stack_probes(flags: &mut settings::Builder) -> Result<(), String> {
    flags.set("enable_probestack", "true").map_err(|e| e.to_string())?;
    flags.set("probestack_strategy", "inline").map_err(|e| e.to_string())
}

/// Return the words of a wide direct call past the return registers in a
/// return area the caller gives (`wide_past_registers.coil`). On aarch64
/// such signatures run out of return registers, and Cranelift refuses them
/// without this.
fn wide_returns(flags: &mut settings::Builder) -> Result<(), String> {
    flags.set("enable_multi_ret_implicit_sret", "true").map_err(|e| e.to_string())
}

/// Cranelift's verifier: debug builds, which CI runs over every corpus. It
/// costs a release build a tenth of its compile.
const VERIFY_CLIF: &str = if cfg!(debug_assertions) { "true" } else { "false" };

/// What a code image depends on besides the program and the build: this
/// host's target and CPU features.
pub fn image_fingerprint() -> Result<String, String> {
    let isa = jit_isa()?;
    let flags: Vec<String> = isa.isa_flags().iter().map(ToString::to_string).collect();
    Ok(format!("{} {}", isa.triple(), flags.join(" ")))
}

/// [`NativeEntry::twin`] of body `i`: one past its two-word twin's entry
/// id when the twin compiled and returns two words, else `0`.
fn twin_of(bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>, plan: &Plan, i: usize) -> u32 {
    twin_index(bodies, plan, i).and_then(|t| body_ids.get(&bodies[t].name)).map_or(0, |&pc| pc + 1)
}

/// The two-word twin of body `i`, when it compiled and returns two words.
fn twin_index(bodies: &[NativeBody], plan: &Plan, i: usize) -> Option<usize> {
    let t = bodies[i].mir.pair_twin.and_then(|l| plan.by_label.get(&l).copied())?;
    let twin = &bodies[t];
    (plan.compile.contains(&t) && twin.mir.ret_hi_ty.is_some() && twin.mir.ret_more_tys.is_empty() && twin.mir.params.len() == bodies[i].mir.params.len()).then_some(t)
}

/// Address space to reserve for the code and data of `plan`'s bodies: far
/// more than they take (it is committed as used), within a 32-bit offset.
fn jit_reserve(bodies: &[NativeBody], plan: &Plan) -> usize {
    const BYTES_PER_OP: usize = 4096;
    let ops: usize = plan.compile.iter().map(|&i| bodies[i].mir.blocks.iter().map(|b| b.insts.len() + 1).sum::<usize>()).sum();
    (ops.saturating_mul(BYTES_PER_OP)).clamp(64 << 20, 1 << 30)
}

// ---------------------------------------------------------------------------
// Which bodies compile

struct Plan {
    /// A library on the runtime written in Coil: its host calls the
    /// embedding API ([`common::RUNTIME_EMBED_ENTRIES`]).
    embed: bool,
    /// The runtime written in Coil takes its blocks from the strategy's byte
    /// hooks ([`AotEntryPoints::byte_hooks`]).
    byte_hooks: bool,
    /// Program code takes the runtime's small bodies in place
    /// ([`AotEntryPoints::inline_runtime`]).
    rt_inline: bool,
    wait_records: bool,
    /// Count each function's spills and reloads ([`spill_counts`]).
    count_spills: bool,
    /// Copies and shares are counted ([`COW_COUNTS`]): the sites they are
    /// counted by.
    cow_sites: Option<std::cell::RefCell<Vec<NativeSite>>>,
    /// With stops for a debugger ([`stops`]): the bodies that stop, and each
    /// one's first op.
    stops: Option<HashMap<usize, u32>>,
    active_records: bool,
    /// Indices into `bodies` that compile.
    compile: Vec<usize>,
    by_label: HashMap<Label, usize>,
    refused: Vec<(String, String)>,
    /// Compiled bodies that may move an array's storage (a push, a host
    /// call, or a call to such a body): their callers re-read
    /// the arrays they view after the call.
    moves: HashSet<usize>,
    /// Compiled bodies in which a collection may run (they allocate,
    /// or call such a body): they have safepoints, and
    /// their callers root the heap words they hold across the call.
    may_gc: HashSet<usize>,
    /// Bodies a speculative auto-par job may run ([`speculative_reach`]),
    /// every body when the program handles signals ([`handles_signals`]):
    /// their loops that may run forever with no call poll the stack limit.
    speculative: HashSet<usize>,
    /// Entry PCs of the bodies by label, for function values.
    pcs: HashMap<Label, u32>,
    /// Bodies that may reach the runtime ([`reaches_runtime`], or a call of
    /// such a body): calls of them link a `NativeCtx::calls` record.
    runtime_reach: HashSet<usize>,
    /// How many leading parameters each compiled body reads
    /// ([`used_params`]): a call may pass fewer words, as a call's
    /// arity may differ from the body's MIR parameters.
    used_params: HashMap<usize, usize>,
    /// Pure two-lane arithmetic bodies, also lowered at their direct calls.
    pair_ops: HashMap<usize, PairOp>,
    pair_access: HashMap<Label, packed::Access>,
    /// Bodies that may be a type's `drop` (a call claims its finalizer).
    drops: HashSet<usize>,
    /// The blocks of each body that end in a tail call ([`tail_sites`]).
    tail_sites: HashMap<usize, HashSet<BlockId>>,
    /// Bodies on the `tail` calling convention: the ones with tail sites
    /// and what they call there. It saves no registers across a call, so
    /// other bodies stay on the platform's.
    tail_conv: HashSet<usize>,
    /// The bodies that may run while an object is pinned (`CowPin`,
    /// archive 8.2, [`pin_reach`]). The inline share of any other body leaves
    /// out its pinned path and the copy helper call that path makes.
    pins: HashSet<usize>,
    /// Bodies that run the due `drop`s before they return
    /// ([`drop_polls`]): a frame's last owner of a `drop` object runs it at
    /// the end of its scope, not at whatever safepoint comes next (#3209).
    drop_polls: HashSet<usize>,
    /// The program may make a C callback into coil ([`may_call_back`]):
    /// every extern call goes through the runtime, which roots the caller's
    /// words and reports a panic in the callback.
    ffi_callbacks: bool,
    /// The program may start a thread of its own (`thread_spawn`,
    /// [`may_share`]): objects may then be named from more than one
    /// thread's heap ([`FLAG_XHEAP`]), so inline count ops send
    /// those to the runtime's atomic ones, and the object test takes words
    /// in the published heaps' span too. Without one neither test is made.
    shares: bool,
    /// The program has a type that can close a reference cycle and counts
    /// its objects ([`may_cycle`]): one that loses an owner and lives, and
    /// one a frame's owner is stored in, is marked ([`GEN_MARKED`]), and a
    /// collection starts from the marked ones.
    cycles: bool,
    /// The classes that close no cycle but hold one that can or can
    /// themselves ([`cyclic_types`]); `None` when the program does not say.
    cyclic_types: Option<HashSet<u32>>,
    /// The counting hooks written in Coil (`mem_rc::retain`, `release`,
    /// `alloc`; memory strategies step 3): each count change of a word
    /// that is an object or null, and each young object native code makes,
    /// is their body emitted in place ([`Lower::emit_hook`]); `last`, a
    /// last owner's release, is compiled once as `coil_rc_last`
    /// ([`define_rc_last`]).
    /// The program carries them; bodies that carry none (a hand-built
    /// test's) take [`embedded_hooks`].
    hooks: [MirFunc; 5],
    stack_hooks: [Option<MirFunc>; 2],
    slab_hooks: [Option<MirFunc>; compiler::macros::SLAB_HOOKS.len()],
    /// The runtime written in Coil: the bodies of the
    /// `coil_rt` module the program carries ([`define_runtime`]). Empty when only spills
    /// are counted ([`spill_counts`]).
    rt_funcs: Vec<RtFunc>,
    /// On the runtime written in Coil: each host native the program calls
    /// through the runtime's dispatcher, and a body that calls it.
    rt_host_calls: std::cell::RefCell<std::collections::BTreeMap<u16, String>>,
    /// The count of an object native code makes in place, before a frame
    /// counts it: zero, or the immortal count under a strategy that counts
    /// only resource objects (the arena), which native code never makes in
    /// place.
    born_count: u32,
    /// Whether an object native code makes in place is the tracing
    /// collector's (memory strategies step 5a): born with the traced mark
    /// of its header as well as the immortal count.
    born_traced: bool,
    /// Whether long loops poll for a collector on another thread
    /// ([`Lower::still_poll`]): in a program on the runtime written in Coil,
    /// whose threads share one heap, that spawns threads and has a collector.
    stills: bool,
    /// In such a program, the types with a `drop`: a new object of one names
    /// the thread that made it, which runs its `drop` when a collection
    /// finds it garbage ([`COIL_HEADER_OWNER`]).
    owned_types: HashSet<u32>,
    /// An arena region's `alloc` hook (`mem_region::alloc`, memory
    /// strategies step 4c), for the allocations a region of a counting
    /// program makes ([`MirFunc::region_allocs`]): bumped into the region's
    /// chunks, born immortal. `None` in a program with no region, or under
    /// the arena.
    region_alloc: Option<MirFunc>,
    /// Lower the runtime written in Coil's functions without compiling them
    /// ([`Ids::rt_pending`]): a module in memory compiles only what it
    /// reaches, where a link would drop the rest.
    defer_rt: bool,
    /// The bodies have coverage probes to count ([`define_probe`]).
    probes: bool,
    /// Compiled functions of earlier programs to take, and to add to.
    func_cache: Option<Arc<FuncCache>>,
    /// The allocations each body makes in its own frame (escape plan step
    /// 6, [`frame_allocs_of`]): born immortal in a stack slot of the body,
    /// never the heap's. None under the arena or the tracing collector.
    frame_allocs: HashMap<usize, HashSet<ValueId>>,
    /// The generators compiled as state machines ([`steps`]).
    steps: HashMap<usize, steps::Frame>,
}

/// [`Plan::frame_allocs`]: the allocations of each body in `compile` that
/// may go in its frame ([`compiler::native_mir::frame_slots`]).
/// `COIL_FRAME_SLOTS=0` turns them off; `COIL_FRAME_SLOTS=report` names
/// each body's count on stderr.
fn frame_allocs_of(
    bodies: &[NativeBody],
    compile: &[usize],
    by_label: &HashMap<Label, usize>,
    tail_sites: &HashMap<usize, HashSet<BlockId>>,
) -> HashMap<usize, HashSet<ValueId>> {
    use compiler::native_mir::frame_slots;
    if std::env::var_os("COIL_FRAME_SLOTS").is_some_and(|v| v == "0") {
        return HashMap::default();
    }
    let compiled: HashSet<usize> = compile.iter().copied().collect();
    let funcs: Vec<Option<&MirFunc>> = bodies.iter().enumerate().map(|(i, b)| compiled.contains(&i).then_some(&b.mir)).collect();
    let masks = frame_slots::borrowed_params(&funcs, &|t| by_label.get(&t).copied());
    let borrowed = |t: Label, i: usize| i < 64 && by_label.get(&t).is_some_and(|&c| masks[c] & (1 << i) != 0);
    let report = std::env::var_os("COIL_FRAME_SLOTS").is_some_and(|v| v == "report");
    // A type with a `drop` stays in the heap, whose release runs it: none
    // of an instance when a registration's type is not a constant.
    let drops = registered_drops(bodies);
    let plain = |f: &MirFunc, v: ValueId| {
        let kind = f.blocks.iter().flat_map(|b| &b.insts).find_map(|inst| match inst {
            MirInst::Alloc { dest, kind, .. } if *dest == v => Some(*kind),
            _ => None,
        });
        match kind {
            Some(MirAllocKind::Object { type_id, .. }) => drops.as_ref().is_some_and(|d| !d.contains(&type_id)),
            _ => true,
        }
    };
    compile
        .iter()
        .filter_map(|&i| {
            let tail = |b: BlockId| tail_sites.get(&i).is_some_and(|s| s.contains(&b));
            let f = &bodies[i].mir;
            let set: HashSet<ValueId> = frame_slots::frame_allocs(f, &borrowed, &tail).into_iter().filter(|&v| plain(f, v)).collect();
            if report && !set.is_empty() {
                eprintln!("frame slots: {} in {}", set.len(), bodies[i].name);
            }
            (!set.is_empty()).then_some((i, set))
        })
        .collect()
}

/// [`Plan::steps`]. `COIL_GEN_STEPS=0` leaves every generator on a stack of
/// its own.
fn steps_of(bodies: &[NativeBody], compile: &[usize]) -> HashMap<usize, steps::Frame> {
    if std::env::var_os("COIL_GEN_STEPS").is_some_and(|v| v == "0") {
        return HashMap::default();
    }
    compile.iter().filter(|&&i| is_generator(&bodies[i].mir)).filter_map(|&i| Some((i, steps::Frame::of(&bodies[i].mir)?))).collect()
}

/// What [`define_all`] made: the declared ids, the bodies defined, the
/// and the panic sites their code names.
type Defined = (Ids, Vec<usize>, Vec<NativeSite>);

/// Declare and define every body `plan` compiles (its implementation,
/// cleanup pad and driver entry) in `module`. `Ok(Err(failed))` names the
/// bodies that do not lower, each with why: the caller tries again without
/// them. After the first failure the rest are only lowered, not compiled,
/// to find the others in the same attempt.
#[allow(clippy::type_complexity)]
fn define_all<M: Module>(
    module: &mut M,
    bodies: &[NativeBody],
    body_ids: &StdHashMap<String, u32>,
    plan: &Plan,
    isa: &dyn cranelift_codegen::isa::TargetIsa,
    locals: &DebugLocals,
) -> Result<Result<Defined, Vec<(usize, String)>>, String> {
    let ids = declare(module, bodies, plan)?;
    if let Some(cb) = &ids.cb {
        define_callbacks(module, cb)?;
    }
    define_strategy_entries(module, &ids, plan)?;
    define_runtime(module, &ids, plan, isa)?;
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    let mut defined = Vec::new();
    let mut sites = Vec::new();
    let mut failed: Vec<(usize, String)> = Vec::new();
    // Lowering declares what it calls in the module, so it runs in order;
    // each function compiles on its own as soon as it is lowered.
    let ((), done) = compile_while(isa, compile_threads(plan.compile.len() * 2), plan.func_cache.as_deref().map(|cache| Kept { cache, named: None }), |submit| {
        let count_spills = plan.count_spills;
        let submit = &mut |mut job: Job| {
            job.count_spills = count_spills;
            submit(job);
        };
        for &i in &plan.compile {
            let body = &bodies[i];
            ctx.func.signature = impl_signature(&*module, &body.mir, plan.tail_conv.contains(&i), plan.steps.contains_key(&i));
            let labels = value_labels(&body.mir, locals.get(body.name.as_str()).copied().unwrap_or_default());
            let has_labels = !labels.is_empty();
            if has_labels {
                ctx.func.collect_debug_info();
            }
            let lowered = {
                // Only this body's own pad: every body declaring every pad is
                // quadratic in the program (#3572).
                let pad = ids.pad.get(&i).map(|&id| module.declare_func_in_func(id, &mut ctx.func));
                let first = plan.stops.as_ref().and_then(|s| s.get(&i));
                let stops = first.map(|&first| stops_frame(module, &mut ctx.func, &body.mir, first));
                let mut lower = Lower::new(module, &mut ctx.func, &mut fbc, &ids, plan, &mut sites, &body.mir);
                lower.pad_ref = pad;
                lower.labels = labels;
                lower.body_id = common::site_body_id(body_ids, &body.name);
                lower.body_index = Some(i);
                lower.pins = plan.pins.contains(&i);
                lower.stops = stops;
                lower.steps = plan.steps.get(&i).map(|frame| Steps { frame, words: None, resumed: Vec::new() });
                let r = lower.body(&body.mir);
                if r.is_ok() {
                    lower.b.finalize(fcfg);
                }
                ids.runtime_ffi.set(ids.runtime_ffi.get() | lower.runtime_ffi);
                r.map(|()| std::mem::take(&mut lower.src_locs))
            };
            let lowered = lowered.and_then(|locs| quiet_cold_calls(module, &mut ctx.func, &ids).map(|()| locs));
            let lowered = lowered.and_then(|locs| match plan.rt_inline {
                true => inline_runtime_calls(isa, &mut ctx, &ids, None, RT_INLINE_GROWTH).map(|()| locs),
                false => Ok(locs),
            });
            let locs = match lowered {
                Ok(locs) if failed.is_empty() => locs,
                Ok(_) => {
                    module.clear_context(&mut ctx);
                    continue;
                }
                Err(why) => {
                    failed.push((i, why));
                    // A body left half built leaves the builder's state behind.
                    module.clear_context(&mut ctx);
                    fbc = FunctionBuilderContext::new();
                    continue;
                }
            };
            let mut job = Job::take(ids.imp[&i], i, "", &mut ctx).with_locs(locs);
            job.labels = has_labels;
            submit(job);
            module.clear_context(&mut ctx);

            if let (Some(pad), Some(&pad_id)) = (body.mir.cleanup.as_deref(), ids.pad.get(&i)) {
                ctx.func.signature = entry_signature(&*module);
                let lowered = {
                    // Its sites are its body's: a panic in a `defer` names it.
                    let mut lower = Lower::new(module, &mut ctx.func, &mut fbc, &ids, plan, &mut sites, pad);
                    lower.is_pad = true;
                    lower.body_id = common::site_body_id(body_ids, &body.name);
                    lower.pins = plan.pins.contains(&i);
                    let r = lower.body(pad);
                    if r.is_ok() {
                        lower.b.finalize(fcfg);
                    }
                    ids.runtime_ffi.set(ids.runtime_ffi.get() | lower.runtime_ffi);
                    r.map(|()| std::mem::take(&mut lower.src_locs))
                };
                let locs = match lowered {
                    Ok(locs) => locs,
                    Err(why) => {
                        failed.push((i, format!("cleanup pad: {why}")));
                        module.clear_context(&mut ctx);
                        fbc = FunctionBuilderContext::new();
                        continue;
                    }
                };
                submit(Job::take(pad_id, i, " pad", &mut ctx).with_locs(locs));
                module.clear_context(&mut ctx);
            }

            if !plan.steps.contains_key(&i) {
                ctx.func.signature = entry_signature(&*module);
                build_entry(module, &mut ctx.func, &mut fbc, &ids, ids.imp[&i], &body.mir);
                submit(Job::take(ids.entry[&i], i, " entry", &mut ctx));
                module.clear_context(&mut ctx);
            }
            defined.push(i);
        }
        // The code of the function values those bodies make, once each.
        for (value, id) in &ids.values.borrow().made {
            ctx.func.signature = value.signature(&*module);
            build_value_code(module, &mut ctx.func, &mut fbc, &ids, value, &bodies[value.body].mir);
            submit(Job::take(*id, value.body, " value", &mut ctx));
            module.clear_context(&mut ctx);
        }
    });
    if !failed.is_empty() {
        return Ok(Err(failed));
    }
    let mut funcs = Vec::with_capacity(done.len());
    for done in done {
        match done {
            Ok(func) => funcs.push(func),
            Err(why) => failed.push(why),
        }
    }
    if !failed.is_empty() {
        return Ok(Err(failed));
    }
    let calls = |id: FuncId| {
        funcs.iter().any(|f| f.relocs.iter().any(|r| matches!(r.name, cranelift_module::ModuleRelocTarget::User { namespace: 0, index } if index == id.as_u32())))
    };
    // Each generated helper is defined only when some body calls it, so a
    // program needs from the runtime only what it uses.
    let rc_last = calls(ids.rc_last) || calls(ids.rc_tree);
    let quiet = calls(ids.quiet_index) || calls(ids.quiet_store_index);
    let slow_calls = [ids.value_call, ids.value_call_pair].map(calls);
    for mut func in funcs {
        if let Some(count) = func.spills.take() {
            ids.spills.borrow_mut().push(count);
        }
        if !func.lines.is_empty() || func.frame.is_some() {
            let id = func.id;
            let len = func.bytes.len() as u32;
            ids.lines.borrow_mut().push(FuncDebug { id, len, lines: std::mem::take(&mut func.lines), frame: func.frame.take(), labels: std::mem::take(&mut func.labels) });
        }
        module.define_function_bytes(func.id, func.align, &func.bytes, &func.relocs).map_err(|e| format!("cranelift: {e:?}"))?;
    }
    if rc_last {
        define_rc_last(module, &ids, plan)?;
    } else {
        define_unreached(module, &[ids.rc_last, ids.rc_tree])?;
    }
    for (called, (id, pair)) in slow_calls.into_iter().zip([(ids.value_call, false), (ids.value_call_pair, true)]) {
        if called {
            define_value_call(module, &ids, id, pair)?;
        } else {
            define_unreached(module, &[id])?;
        }
    }
    // Last, so the program's functions keep the addresses (and alignment)
    // they have without the wrappers.
    if quiet {
        define_quiet_helpers(module, &ids)?;
    } else {
        define_unreached(module, &[ids.quiet_index, ids.quiet_store_index])?;
    }
    define_quiet_wrappers(module, &ids)?;
    Ok(Ok((ids, defined, sites)))
}

/// Define each of `funcs`, declared but called by no body, as a trap: it
/// then names nothing it would call.
fn define_unreached<M: Module>(module: &mut M, funcs: &[FuncId]) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    for &id in funcs {
        let mut ctx = module.make_context();
        ctx.func.signature = module.declarations().get_function_decl(id).signature.clone();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let blk = b.create_block();
        b.append_block_params_for_function_params(blk);
        b.switch_to_block(blk);
        b.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        b.seal_all_blocks();
        b.finalize(fcfg);
        module.define_function(id, &mut ctx).map_err(|e| format!("cranelift: {e:?}"))?;
    }
    Ok(())
}

/// The edges `src` -> `header` that close a loop, as `(header, src)`: the
/// edges back in block order (MIR block ids are their positions in the
/// body), but for one out of a cold block. Layout puts those last, so their
/// way back to where they join is an edge back too, one that closes nothing.
/// Its target does not dominate it; it still counts where a cycle has no
/// other back edge, so that every cycle has one.
fn back_edges(f: &MirFunc, preds: &[Vec<BlockId>]) -> Vec<(BlockId, BlockId)> {
    let backward = preds.iter().enumerate().flat_map(|(i, sources)| {
        let header = BlockId(i as u32);
        sources.iter().copied().filter(move |&src| src >= header).map(move |src| (header, src))
    });
    // The entry reaches `src` around a `header` that does not dominate it.
    let (loops, joins): (Vec<_>, Vec<_>) =
        backward.partition(|&(header, src)| header == f.entry || !loop_body(preds, header, src).contains(&f.entry));
    if joins.is_empty() {
        return loops;
    }
    let closing: HashSet<(BlockId, BlockId)> = loops.iter().copied().collect();
    // Whether `header` reaches `src` along edges that close no loop.
    let cycles = |&(header, src): &(BlockId, BlockId)| {
        let mut seen: HashSet<BlockId> = HashSet::from_iter([src]);
        let mut work = vec![src];
        while let Some(b) = work.pop() {
            if b == header {
                return true;
            }
            work.extend(preds[b.index()].iter().copied().filter(|&p| !closing.contains(&(b, p)) && seen.insert(p)));
        }
        false
    };
    let mut out = loops;
    out.extend(joins.into_iter().filter(cycles));
    out.sort_unstable();
    out
}

/// Walk each back edge once for view placement, GC polls and loop membership.
/// A header with several latches needs the union for entry refills, but an
/// array can be invariant on just one latch's path (#3115).
#[derive(Default)]
struct LoopFacts {
    blocks: HashSet<BlockId>,
    gc_headers: HashSet<BlockId>,
    indexed: HashSet<ValueId>,
    refills: LoopRefills,
}

fn loop_facts(f: &MirFunc, preds: &[Vec<BlockId>], gc: bool, views: bool) -> LoopFacts {
    let mut facts = LoopFacts::default();
    for (header, src) in back_edges(f, preds) {
        let body = loop_body(preds, header, src);
        facts.blocks.extend(body.iter().copied());
        if gc && loop_allocates(f, &body) {
            facts.gc_headers.insert(header);
        }
        if views {
            facts.indexed.extend(external_arrays(f, &body));
            facts.refills.entry(header).or_default().0.extend(body);
        }
    }
    facts
}

/// Arrays made outside `body` that it reads, writes or measures.
fn external_arrays<'a>(f: &'a MirFunc, body: &'a HashSet<BlockId>) -> impl Iterator<Item = ValueId> + 'a {
    let insts = move || body.iter().flat_map(move |&id| &f.block(id).insts);
    let made: HashSet<ValueId> = insts().map(MirInst::dest).collect();
    insts().filter_map(move |inst| match inst {
        MirInst::Index { array, .. } | MirInst::ArrayLen { array, .. } | MirInst::CowIndex { array, .. } | MirInst::StoreIndex { array, .. } => {
            Some(*array).filter(|a| !made.contains(a))
        }
        _ => None,
    })
}

/// The natural loop of the back edge `src` -> `header`: the blocks that
/// reach `src` without passing `header`, and `header`.
fn loop_body(preds: &[Vec<BlockId>], header: BlockId, src: BlockId) -> HashSet<BlockId> {
    let mut body: HashSet<BlockId> = HashSet::from_iter([header]);
    let mut work = vec![src];
    while let Some(b) = work.pop() {
        if body.insert(b) {
            work.extend(preds[b.index()].iter().copied());
        }
    }
    body
}

/// Only an allocation sets `gc_due`. A loop without one can wait for
/// the next safepoint past it.
fn loop_allocates(f: &MirFunc, body: &HashSet<BlockId>) -> bool {
    body.iter().flat_map(|&id| &f.block(id).insts).any(|inst| match inst {
        // A byte read in place.
        MirInst::HostInvoke { native_id, .. } if *native_id == common::STRING_BYTE_AT_ID => false,
        // An `Atomic` or `SharedBuffer` op on the lock object's cells, in
        // place (`Lower::lower_cells_op`): numbers only, no helper.
        MirInst::HostInvoke { native_id, args, .. } if cells_op(f, *native_id, args).is_some() => false,
        MirInst::Call { .. } | MirInst::Cow { .. } | MirInst::VecLoop { .. } => true,
        _ => {
            let p = inst.props();
            p.allocates || p.gc_edge
        }
    })
}

/// A function lowered to Cranelift IR, waiting to compile.
struct Job {
    id: FuncId,
    func: cranelift_codegen::ir::Function,
    /// The body it belongs to.
    owner: usize,
    /// What it is of that body, for an error.
    part: &'static str,
    /// What its instructions' `SourceLoc`s index ([`Lower::at`]).
    locs: Vec<common::DebugLoc>,
    /// Its values carry debug labels ([`value_labels`]).
    labels: bool,
    /// Count its spills and reloads ([`Plan::count_spills`]).
    count_spills: bool,
    /// Compiled as lowered, without the passes over a body's lowering
    /// ([`compile_job`]): a function of the runtime written in Coil.
    plain: bool,
    /// The runtime's small bodies to take in place first, and how much it
    /// may grow ([`inline_bodies`]), on the thread that compiles it.
    inline: Option<(Arc<RtBodies>, usize)>,
}

impl Job {
    /// The function `ctx` holds, leaving it empty.
    fn take(id: FuncId, owner: usize, part: &'static str, ctx: &mut cranelift_codegen::Context) -> Self {
        let func = std::mem::replace(&mut ctx.func, cranelift_codegen::ir::Function::new());
        Self { id, func, owner, part, locs: Vec::new(), labels: false, count_spills: false, plain: false, inline: None }
    }

    fn with_locs(mut self, locs: Vec<common::DebugLoc>) -> Self {
        self.locs = locs;
        self
    }
}

/// Turn each `brif` on a constant into a `jump` to the edge it takes.
/// Lowering emits such branches where it knows the answer (an access a
/// loop guard covered, [`Lower::view_has`]): folded before Cranelift's
/// pipeline, their other edge is unreachable code it removes, and the
/// variables only that edge defined again stop being φs
/// (`remove_constant_phis` runs before the egraph, which would fold the
/// branch only after it).
fn fold_constant_branches(func: &mut cranelift_codegen::ir::Function) {
    use cranelift_codegen::ir::{InstructionData, Opcode};
    let blocks: Vec<_> = func.layout.blocks().collect();
    for block in blocks {
        let Some(inst) = func.layout.last_inst(block) else { continue };
        let InstructionData::Brif { arg, blocks: [then, other], .. } = func.dfg.insts[inst] else { continue };
        let arg = func.dfg.resolve_aliases(arg);
        let Some(def) = func.dfg.value_def(arg).inst() else { continue };
        let InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } = func.dfg.insts[def] else { continue };
        let destination = if imm.bits() != 0 { then } else { other };
        func.dfg.insts[inst] = InstructionData::Jump { opcode: Opcode::Jump, destination };
    }
}

/// Per-worker scratch for the two parameter cleanup passes. CLIF block
/// numbers are local to a function, so reset every active slot on reuse.
#[derive(Default)]
struct ParamScratch {
    incoming: Vec<Incoming>,
    work: Vec<Block>,
    regalloc: regalloc2::Ctx,
}

#[derive(Default)]
struct Incoming {
    seen: bool,
    fixed: bool,
    edges: Vec<(cranelift_codegen::ir::Inst, usize)>,
}

/// Remove each block parameter that every reachable edge into its block
/// passes the same value (or the parameter itself), naming that value
/// instead; to a fixed point. Lowering's variables (a view's pointer and
/// length, a float32 value) leave such parameters at loop headers when
/// a path that defined them again turned out dead: a loop then carries an
/// invariant around as a φ, and the register allocator spills and stores
/// it every trip. Cranelift's `remove_constant_phis` keeps a parameter whose
/// one value is itself a parameter (a view taken on two paths in front of
/// the loop).
fn remove_trivial_params(func: &mut cranelift_codegen::ir::Function, scratch: &mut ParamScratch) {
    use cranelift_codegen::ir::{BlockArg, InstructionData, Value};
    let Some(entry) = func.layout.entry_block() else { return };
    // Reachable blocks, and the edges into each block: (branch, which
    // destination). A block any other kind of branch reaches keeps its
    // parameters.
    let ParamScratch { incoming, work, .. } = scratch;
    let n = func.dfg.num_blocks();
    if incoming.len() < n {
        incoming.resize_with(n, Incoming::default);
    }
    let incoming = &mut incoming[..n];
    for slot in incoming.iter_mut() {
        slot.seen = false;
        slot.fixed = false;
        slot.edges.clear();
    }
    let start = &mut incoming[entry.as_u32() as usize];
    start.fixed = true;
    start.seen = true;
    work.clear();
    work.push(entry);
    while let Some(b) = work.pop() {
        let Some(inst) = func.layout.last_inst(b) else { continue };
        let simple = matches!(func.dfg.insts[inst], InstructionData::Jump { .. } | InstructionData::Brif { .. });
        for (ix, dest) in func.dfg.insts[inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables).iter().enumerate() {
            let to = dest.block(&func.dfg.value_lists);
            let slot = &mut incoming[to.as_u32() as usize];
            if !simple {
                slot.fixed = true;
            } else if func.dfg.num_block_params(to) != 0 {
                slot.edges.push((inst, ix));
            }
            if !slot.seen {
                slot.seen = true;
                work.push(to);
            }
        }
    }
    // Unreachable blocks go first: their branches would keep the
    // arguments of a removed parameter.
    work.extend(func.layout.blocks().filter(|b| !incoming[b.as_u32() as usize].seen));
    for b in work.drain(..) {
        while let Some(inst) = func.layout.first_inst(b) {
            func.layout.remove_inst(inst);
        }
        func.layout.remove_block(b);
    }
    for (i, slot) in incoming.iter().enumerate() {
        if !slot.fixed && !slot.edges.is_empty() {
            work.push(Block::from_u32(i as u32));
        }
    }
    loop {
        let mut changed = false;
        for &b in work.iter() {
            let edges = &incoming[b.as_u32() as usize].edges;
            let mut num = 0;
            while num < func.dfg.num_block_params(b) {
                let param = func.dfg.block_params(b)[num];
                let mut one: Option<Value> = None;
                let mut trivial = true;
                for &(inst, ix) in edges {
                    let dest = func.dfg.insts[inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ix];
                    match dest.args(&func.dfg.value_lists).nth(num) {
                        Some(BlockArg::Value(v)) => {
                            let v = func.dfg.resolve_aliases(v);
                            if v == param || one == Some(v) {
                                continue;
                            }
                            if one.is_some() {
                                trivial = false;
                            }
                            one = Some(v);
                        }
                        _ => trivial = false,
                    }
                    if !trivial {
                        break;
                    }
                }
                let Some(value) = one.filter(|_| trivial) else {
                    num += 1;
                    continue;
                };
                for &(inst, ix) in edges {
                    remove_edge_arg(func, inst, ix, num);
                }
                func.dfg.remove_block_param(param);
                func.dfg.change_to_alias(param, value);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Remove each block parameter nothing reads but the parameters it is
/// passed on to, with the ops that only compute one from another: lowering
/// carries an array's view kind around every loop for a slow path that may
/// change it, and where no later op asks for the kind the loop would keep
/// it in a register, or spill and reload it every trip (#3688). It also
/// kept a nested loop from rotating ([`rotate_loops`]): its exit read the
/// header's parameter.
///
/// `scratch` holds the edges [`remove_trivial_params`] just found.
fn remove_dead_params(func: &mut cranelift_codegen::ir::Function, scratch: &ParamScratch) {
    use cranelift_codegen::ir::{BlockArg, InstructionData, Value, ValueDef};
    let incoming = &scratch.incoming[..func.dfg.num_blocks()];
    let removable = |b: Block| !incoming[b.as_u32() as usize].fixed;
    if !func.layout.blocks().any(|b| removable(b) && func.dfg.num_block_params(b) != 0) {
        return;
    }
    func.dfg.resolve_all_aliases();
    let mut live = vec![false; func.dfg.num_values()];
    let mut work: Vec<Value> = Vec::new();
    fn mark(v: Value, live: &mut [bool], work: &mut Vec<Value>) {
        if !std::mem::replace(&mut live[v.as_u32() as usize], true) {
            work.push(v);
        }
    }
    let pure = |func: &cranelift_codegen::ir::Function, i: cranelift_codegen::ir::Inst| {
        let op = func.dfg.insts[i].opcode();
        !(op.is_branch() || op.is_terminator() || op.is_call() || op.can_trap() || op.can_load() || op.can_store() || op.other_side_effects())
    };
    // What an op with an effect reads. A branch reads its condition; what
    // it passes counts once the parameter does.
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match &func.dfg.insts[i] {
                InstructionData::Jump { .. } => {}
                InstructionData::Brif { arg, .. } => mark(*arg, &mut live, &mut work),
                _ if pure(func, i) => {}
                _ => func.dfg.inst_values(i).for_each(|v| mark(v, &mut live, &mut work)),
            }
        }
        if !removable(b) {
            for &p in func.dfg.block_params(b) {
                mark(p, &mut live, &mut work);
            }
        }
    }
    while let Some(v) = work.pop() {
        match func.dfg.value_def(v) {
            ValueDef::Result(i, _) if pure(func, i) => func.dfg.inst_values(i).for_each(|v| mark(v, &mut live, &mut work)),
            ValueDef::Param(b, num) => {
                for &(inst, ix) in &incoming[b.as_u32() as usize].edges {
                    let dest = func.dfg.insts[inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ix];
                    if let Some(BlockArg::Value(a)) = dest.args(&func.dfg.value_lists).nth(num) {
                        mark(a, &mut live, &mut work);
                    }
                }
            }
            _ => {}
        }
    }
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut any = false;
    for &b in blocks.iter().filter(|b| removable(**b)) {
        for num in (0..func.dfg.num_block_params(b)).rev() {
            let param = func.dfg.block_params(b)[num];
            if live[param.as_u32() as usize] {
                continue;
            }
            for &(inst, ix) in &incoming[b.as_u32() as usize].edges {
                remove_edge_arg(func, inst, ix, num);
            }
            func.dfg.remove_block_param(param);
            any = true;
        }
    }
    if !any {
        return;
    }
    // The ops that read a parameter that went: nothing reads them.
    for b in blocks {
        let dead: Vec<_> = func.layout.block_insts(b).filter(|&i| pure(func, i) && func.dfg.inst_results(i).iter().all(|r| !live[r.as_u32() as usize])).collect();
        for i in dead {
            func.layout.remove_inst(i);
        }
    }
}

/// Give each block its own copy of the small integer constants it reads.
/// The optimizer means to ([its rematerialization rule]), but a constant it
/// has placed once and needs again somewhere the first does not reach is a
/// copy that rule no longer knows: it stays in a register around the whole
/// loop it was placed before, or on the stack, for a panic's exit alone
/// (#3688).
///
/// [its rematerialization rule]: https://github.com/bytecodealliance/wasmtime/blob/main/cranelift/codegen/src/opts/remat.isle
fn rematerialize_constants(func: &mut cranelift_codegen::ir::Function) {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::{InstructionData, Opcode, Value};
    let mut args: Vec<Value> = Vec::new();
    // Copies in the block at hand.
    let mut copies: Vec<(Value, Value)> = Vec::new();
    let mut pos = FuncCursor::new(func);
    while let Some(block) = pos.next_block() {
        copies.clear();
        while let Some(inst) = pos.next_inst() {
            args.clear();
            args.extend(pos.func.dfg.inst_values(inst));
            let mut changed = false;
            for arg in &mut args {
                let Some(def) = pos.func.dfg.value_def(*arg).inst() else { continue };
                let small = matches!(pos.func.dfg.insts[def], InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } if i32::try_from(imm.bits()).is_ok());
                if !small || pos.func.layout.inst_block(def) == Some(block) {
                    continue;
                }
                *arg = match copies.iter().find(|(of, _)| of == arg) {
                    Some(&(_, copy)) => copy,
                    None => {
                        let new = pos.func.dfg.clone_inst(def);
                        pos.func.layout.insert_inst(new, inst);
                        let copy = pos.func.dfg.first_result(new);
                        copies.push((*arg, copy));
                        copy
                    }
                };
                changed = true;
            }
            if changed {
                pos.func.dfg.overwrite_inst_values(inst, args.drain(..));
            }
        }
    }
}

/// Take argument `num` off destination `ix` of the `jump` or `brif` `inst`.
fn remove_edge_arg(func: &mut cranelift_codegen::ir::Function, inst: cranelift_codegen::ir::Inst, ix: usize, num: usize) {
    use cranelift_codegen::ir::InstructionData;
    let mut call = match &func.dfg.insts[inst] {
        InstructionData::Jump { destination, .. } => *destination,
        InstructionData::Brif { blocks, .. } => blocks[ix],
        _ => unreachable!(),
    };
    call.remove(num, &mut func.dfg.value_lists);
    match &mut func.dfg.insts[inst] {
        InstructionData::Jump { destination, .. } => *destination = call,
        InstructionData::Brif { blocks, .. } => blocks[ix] = call,
        _ => unreachable!(),
    }
}

/// Rotate loops whose header only tests: the back edge runs a copy of the
/// header's test and branches to the body (or out) itself, so the hot
/// loop is its blocks with one branch at the bottom. A loop that enters
/// a separate test block every trip is where the register allocator
/// splits the live ranges of values the loop carries unchanged: it keeps
/// them in a stack slot in the header and in registers in the body, and
/// stores each one back on every trip.
///
/// A header qualifies when it ends in `brif`, has one back edge (a `jump`
/// from a block it dominates), holds only ops that neither trap, load,
/// store nor call (at most a few), and its target in the loop has it as
/// its only predecessor. A value the header defines or takes becomes a
/// parameter of the target whose code reads it; past the exit, only a
/// parameter of the header of an outermost loop. Code that a `break`
/// reaches too reads none of them. Whether any loop rotated.
fn rotate_loops(func: &mut cranelift_codegen::ir::Function) -> bool {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::ir::{Block, InstructionData, Value, ValueDef};
    const MAX_HEADER: usize = 12;
    let mut any = false;
    let mut tried: HashSet<Block> = HashSet::default();
    // Every operand names its value itself, not an alias of it.
    func.dfg.resolve_all_aliases();
    'again: loop {
        let cfg = ControlFlowGraph::with_function(func);
        let dom = DominatorTree::with_function(func, &cfg);
        let mut loops = cranelift_codegen::loop_analysis::LoopAnalysis::new();
        loops.compute(func, &cfg, &dom);
        let entry = func.layout.entry_block();
        let blocks: Vec<Block> = func.layout.blocks().collect();
        for &h in &blocks {
            if Some(h) == entry || tried.contains(&h) || !dom.is_reachable(h) {
                continue;
            }
            let Some(term) = func.layout.last_inst(h) else { continue };
            let InstructionData::Brif { blocks: [t0, t1], .. } = func.dfg.insts[term] else { continue };
            let (t0, t1) = (t0.block(&func.dfg.value_lists), t1.block(&func.dfg.value_lists));
            if t0 == t1 || t0 == h || t1 == h {
                continue;
            }
            let back: Vec<_> = cfg.pred_iter(h).filter(|p| dom.dominates(h, p.block, &func.layout)).collect();
            let [latch] = back.as_slice() else { continue };
            let (l, jump) = (latch.block, latch.inst);
            if !matches!(func.dfg.insts[jump], InstructionData::Jump { .. }) || cfg.pred_iter(h).count() < 2 {
                continue;
            }
            let body: Vec<_> = func.layout.block_insts(h).filter(|i| *i != term).collect();
            let pure = body.len() <= MAX_HEADER
                && body.iter().all(|&i| {
                    let op = func.dfg.insts[i].opcode();
                    !(op.can_trap() || op.can_load() || op.can_store() || op.is_call() || op.other_side_effects() || op.is_branch())
                });
            if !pure {
                tried.insert(h);
                continue;
            }
            // The header's values that code past it reads, and which
            // target dominates each such use.
            let defined_here = |func: &cranelift_codegen::ir::Function, v: Value| match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
                ValueDef::Param(b, _) => b == h,
                ValueDef::Result(i, _) => func.layout.inst_block(i) == Some(h),
                _ => false,
            };
            // The target that stays in the loop, and the exit.
            let (inside, outside) = if dom.dominates(t0, l, &func.layout) {
                (t0, t1)
            } else if dom.dominates(t1, l, &func.layout) {
                (t1, t0)
            } else {
                tried.insert(h);
                continue;
            };
            // Each target takes the header's values its code reads as
            // parameters, so the header is the loop target's only way in.
            // The exit may have others (a back edge `thread_loop_exits`
            // sent there) when it reads none: the copied test becomes one
            // more.
            if cfg.pred_iter(inside).count() != 1 {
                tried.insert(h);
                continue;
            }
            // Code past the exit may read the header's parameters (a loop
            // variable's final value) when the loop is not in a nest: in
            // one, the register allocator shuffles the values the inner loop
            // carries on every trip to meet the exit's moves. It reads no
            // value the header computes, which the exit edge would carry.
            let nested = loops
                .innermost_loop(h)
                .is_some_and(|lp| loops.loop_parent(lp).is_some() || loops.loops().any(|inner| loops.loop_parent(inner) == Some(lp)));
            let mut used: [Vec<Value>; 2] = [Vec::new(), Vec::new()];
            let mut ok = true;
            for &b in &blocks {
                if b == h || !dom.is_reachable(b) {
                    continue;
                }
                let side = if dom.dominates(inside, b, &func.layout) {
                    Some(0)
                } else if dom.dominates(outside, b, &func.layout) {
                    Some(1)
                } else {
                    None
                };
                for i in func.layout.block_insts(b) {
                    for v in func.dfg.inst_values(i) {
                        if defined_here(func, v) {
                            let v = func.dfg.resolve_aliases(v);
                            let param = matches!(func.dfg.value_def(v), ValueDef::Param(..));
                            match side {
                                Some(1) if nested || !param => ok = false,
                                Some(k) if !used[k].contains(&v) => used[k].push(v),
                                Some(_) => {}
                                None => ok = false,
                            }
                        }
                    }
                }
            }
            if !ok || (!used[1].is_empty() && cfg.pred_iter(outside).count() != 1) {
                tried.insert(h);
                continue;
            }
            // Each used value becomes a parameter of its target, which the
            // header passes and code under that target reads.
            for (target, used) in [(inside, &used[0]), (outside, &used[1])] {
                if used.is_empty() {
                    continue;
                }
                let mut renamed: HashMap<Value, Value> = HashMap::default();
                for &u in used {
                    let ty = func.dfg.value_type(u);
                    let p = func.dfg.append_block_param(target, ty);
                    renamed.insert(u, p);
                }
                let InstructionData::Brif { blocks: [a, b], .. } = func.dfg.insts[term] else { unreachable!() };
                let mut call = if target == t0 { a } else { b };
                for &u in used {
                    call.append_argument(u, &mut func.dfg.value_lists);
                }
                if let InstructionData::Brif { blocks: [a, b], .. } = &mut func.dfg.insts[term] {
                    if target == t0 {
                        *a = call;
                    } else {
                        *b = call;
                    }
                }
                for &b in &blocks {
                    if b == h || !dom.is_reachable(b) || !dom.dominates(target, b, &func.layout) {
                        continue;
                    }
                    let insts: Vec<_> = func.layout.block_insts(b).collect();
                    for i in insts {
                        func.dfg.map_inst_values(i, |v| renamed.get(&v).copied().unwrap_or(v));
                    }
                }
            }
            // The back edge runs the header's test itself.
            let InstructionData::Jump { destination, .. } = func.dfg.insts[jump] else { unreachable!() };
            let mut copy: HashMap<Value, Value> = func.dfg.block_params(h).iter().copied().zip(destination.args(&func.dfg.value_lists).map(|a| a.as_value().expect("a value argument"))).collect();
            func.layout.remove_inst(jump);
            for i in body.iter().copied().chain(std::iter::once(term)) {
                let new = func.dfg.clone_inst(i);
                func.dfg.map_inst_values(new, |v| copy.get(&v).copied().unwrap_or(v));
                let olds: Vec<_> = func.dfg.inst_results(i).to_vec();
                let news: Vec<_> = func.dfg.inst_results(new).to_vec();
                copy.extend(olds.into_iter().zip(news));
                func.layout.append_inst(new, l);
            }
            tried.insert(h);
            any = true;
            continue 'again;
        }
        break;
    }
    any
}

/// What an op is to a guard ([`guard_loops`], [`rmw_segments`]).
enum GuardStep {
    /// An element access a guard can check: array, index and view kind.
    Access(ValueId, ValueId, GuardView),
    /// An op that leaves every array where it is.
    Plain,
    /// Anything else: it may move or resize an array.
    Other,
}

fn guard_step(f: &MirFunc, singles: &SingleValues, inst: &MirInst) -> GuardStep {
    match inst {
        MirInst::Index { dest, array, index, .. } => {
            if f.byte_loads.contains(dest) {
                GuardStep::Access(*array, *index, GuardView::Bytes)
            } else if singles.loads.contains_key(dest) && ty_of(f, *dest) == MirTy::F64 {
                GuardStep::Access(*array, *index, GuardView::Singles)
            } else {
                GuardStep::Access(*array, *index, GuardView::Words { store: false })
            }
        }
        MirInst::StoreIndex { array, index, value, scalar, .. } => {
            let vt = ty_of(f, *value);
            if (singles.vars.contains(value) || singles.consts.contains_key(value)) && vt == MirTy::F64 {
                GuardStep::Access(*array, *index, GuardView::Singles)
            } else if !counted_inline(vt) && (*scalar || matches!(vt, MirTy::F64 | MirTy::Bool)) {
                GuardStep::Access(*array, *index, GuardView::Words { store: true })
            } else {
                GuardStep::Other
            }
        }
        MirInst::Const { .. }
        | MirInst::Bin { .. }
        | MirInst::Cmp { .. }
        | MirInst::Select { .. }
        | MirInst::Unary { .. }
        | MirInst::Cast { .. }
        | MirInst::Phi { .. }
        | MirInst::ArrayLen { .. }
        | MirInst::ProductLoad { .. }
        | MirInst::HomeLoad { .. }
        | MirInst::HomeStore { .. }
        | MirInst::KeepAlive { .. }
        | MirInst::RcInc { .. } => GuardStep::Plain,
        MirInst::HeapFieldStore { scalar: true, .. } => GuardStep::Plain,
        MirInst::HostInvoke { native_id, args, .. } if *native_id == common::STRING_BYTE_AT_ID || cells_op(f, *native_id, args).is_some() => GuardStep::Plain,
        _ => GuardStep::Other,
    }
}

/// The math (a `Bin`, `Cmp`, `Unary` or `Cast` result) element update
/// `ii..=jj` of `blk` reads from outside it that something outside it also
/// reads, its own index aside: the test reads that one in front of the
/// copies anyway. Cranelift places pure values where they are used, so
/// with a copy of the segment per outcome it would compute these in the
/// copy that ran and again after the copies join.
fn segment_shared_math(f: &MirFunc, blk: &compiler::native_mir::MirBlock, ii: usize, jj: usize, index: ValueId) -> Vec<ValueId> {
    let seg = &blk.insts[ii..=jj];
    let inside: HashSet<ValueId> = seg.iter().flat_map(|i| i.dests()).collect();
    let mut read: Vec<ValueId> = seg.iter().flat_map(|i| i.operands()).filter(|v| !inside.contains(v) && *v != index).collect();
    read.sort_by_key(|v| v.index());
    read.dedup();
    if read.is_empty() {
        return read;
    }
    let defs: HashMap<ValueId, &MirInst> = f.blocks.iter().flat_map(|b| &b.insts).flat_map(|i| i.dests().map(move |d| (d, i))).collect();
    // A float32 rounding of a value that is not math is that value: a single
    // that is already one costs nothing again.
    fn is_math(defs: &HashMap<ValueId, &MirInst>, v: ValueId, depth: u32) -> bool {
        match defs.get(&v) {
            Some(MirInst::Bin { .. } | MirInst::Cmp { .. } | MirInst::Unary { .. }) => true,
            Some(MirInst::Cast { kind: MirCastKind::RoundF32, src, .. }) => depth < 8 && is_math(defs, *src, depth + 1),
            Some(MirInst::Cast { .. }) => true,
            _ => false,
        }
    }
    read.retain(|&v| is_math(&defs, v, 0));
    let seg_range = seg.as_ptr_range();
    read.retain(|v| {
        f.blocks.iter().any(|b| {
            b.insts.iter().any(|i| !seg_range.contains(&(i as *const _)) && i.operands().contains(v))
                || b.term.as_ref().is_some_and(|t| t.uses().any(|u| u == *v))
        })
    });
    read
}

/// The element updates of block `blk` that native code checks once
/// (#3222): an `Index` of a viewed array and, later in the block, a
/// `StoreIndex` of the same array and index of the same view kind, with
/// only ops between that move no array and touch no other element of it.
/// Keyed by the read's position: the store's position and the array.
fn rmw_segments(f: &MirFunc, blk: &compiler::native_mir::MirBlock, singles: &SingleValues, viewed: &HashSet<ValueId>) -> HashMap<usize, (usize, ValueId, GuardView)> {
    let mut out = HashMap::default();
    let mut ii = 0;
    while ii < blk.insts.len() {
        let GuardStep::Access(array, index, view @ (GuardView::Words { store: false } | GuardView::Singles)) = guard_step(f, singles, &blk.insts[ii]) else {
            ii += 1;
            continue;
        };
        if !viewed.contains(&array) || !matches!(blk.insts[ii], MirInst::Index { .. }) {
            ii += 1;
            continue;
        }
        let mut found = None;
        for (jj, inst) in blk.insts.iter().enumerate().skip(ii + 1) {
            match guard_step(f, singles, inst) {
                GuardStep::Access(a, i, v) if a == array => {
                    let same = matches!((view, v), (GuardView::Singles, GuardView::Singles) | (GuardView::Words { .. }, GuardView::Words { store: true }));
                    if same && i == index && matches!(inst, MirInst::StoreIndex { .. }) {
                        found = Some(jj);
                    }
                    break;
                }
                GuardStep::Access(..) | GuardStep::Plain => {}
                _ => break,
            }
        }
        match found {
            Some(jj) => {
                out.insert(ii, (jj, array, view));
                ii = jj + 1;
            }
            None => ii += 1,
        }
    }
    out
}

/// A compiled function; or the body that did not compile.
type Done = Result<image::Func, (usize, String)>;

fn compile_job(isa: &dyn cranelift_codegen::isa::TargetIsa, ctx: &mut cranelift_codegen::Context, scratch: &mut ParamScratch, cache: Option<Kept<'_>>, job: Job) -> Done {
    ctx.clear();
    ctx.func = job.func;
    // Its key covers what it takes in place, which a hit need not.
    let named = match (cache, &job.inline) {
        (Some(Kept { cache, named: Some((decls, target)) }), Some((bodies, budget))) if job.plain && !job.count_spills => {
            func_cache::runtime_key(&ctx.func, bodies, *budget, target, decls).map(|key| (cache, decls, key))
        }
        _ => None,
    };
    if let Some((cache, decls, key)) = &named
        && let Some(func) = cache.get_named(key, job.id, decls)
    {
        return Ok(func);
    }
    if let Some((bodies, budget)) = &job.inline {
        if let Err(why) = inline_bodies(isa, ctx, bodies, Some(job.id), *budget) {
            return Err((job.owner, why));
        }
        drop_unused_slots(&mut ctx.func);
    }
    ctx.set_disasm(job.count_spills);
    let mut plane = cranelift_codegen::control::ControlPlane::default();
    if !job.plain {
        fold_constant_branches(&mut ctx.func);
        remove_trivial_params(&mut ctx.func, scratch);
        if !job.labels {
            remove_dead_params(&mut ctx.func, scratch);
        }
        if rotate_loops(&mut ctx.func) {
            remove_trivial_params(&mut ctx.func, scratch);
        }
    }
    // What is kept has no listing to count spills in.
    let kept = cache.map(|c| c.cache).filter(|_| named.is_none() && !job.count_spills).map(|c| (c, func_cache::key(isa, &ctx.func, job.plain)));
    let code = match kept.as_ref().and_then(|(cache, key)| cache.get_code(key, &ctx.func)) {
        Some(code) => code,
        None => {
            // `Context::compile`, with a pass between the optimizer and the backend.
            let compiled = ctx.verify_if(isa).and_then(|()| ctx.optimize(isa, &mut plane)).and_then(|()| {
                if !job.plain {
                    rematerialize_constants(&mut ctx.func);
                }
                isa.compile_function(&ctx.func, &ctx.domtree, &mut scratch.regalloc, ctx.want_disasm, &mut plane)
            });
            let code = match compiled {
                Ok(code) => code,
                Err(e) => return Err((job.owner, format!("cranelift{}: {e:?}", job.part))),
            };
            match &kept {
                Some((cache, key)) => cache.insert_code(key, code),
                None => code,
            }
            .apply_params(&ctx.func.params)
        }
    };
    let mut func = image::Func::compiled(job.id, &ctx.func, &code);
    if let Some((cache, decls, key)) = &named {
        cache.insert_named(key, &func, decls);
    }
    if job.count_spills
        && let Some(disasm) = code.vcode.as_deref()
    {
        let (spills, reloads) = count_spill_moves(disasm, stackslots_size(&ctx.func));
        func.spills = Some((job.owner, job.part, spills, reloads));
    }
    if !job.locs.is_empty() {
        let base = ctx.func.params.base_srcloc();
        func.lines = code
            .buffer
            .get_srclocs_sorted()
            .iter()
            .filter_map(|m| {
                let loc = if m.loc.is_rel() { m.loc.as_rel().expand(base) } else { m.loc.as_abs() };
                if loc.is_default() {
                    return None;
                }
                job.locs.get(loc.bits() as usize).map(|&l| (m.start, m.end, l))
            })
            .collect();
    }
    if let Ok(Some(cranelift_codegen::isa::unwind::UnwindInfo::SystemV(frame))) = code.create_unwind_info(isa) {
        func.frame = Some(frame);
    }
    if job.labels {
        func.labels = label_ranges(isa, &code.value_labels_ranges);
    }
    Ok(func)
}

/// Functions a thread should have to itself before another is worth starting.
const JOBS_PER_THREAD: usize = 16;

/// A word view's state after an op that may have moved its array's storage:
/// not `0` (no view: not a word array) or [`VIEW_PLAIN`]. The
/// next element access takes the view again.
const VIEW_UNKNOWN: i64 = -1;

/// Past this, lowering is what compiling waits for: more threads only contend.
const MAX_COMPILE_THREADS: usize = 8;

/// Threads to compile `jobs` functions with. `COIL_NATIVE_THREADS` sets the
/// most it may use; the output does not depend on it.
fn compile_threads(jobs: usize) -> usize {
    let most = std::env::var("COIL_NATIVE_THREADS").ok().and_then(|v| v.parse().ok());
    let most = most.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from).min(MAX_COMPILE_THREADS));
    (jobs / JOBS_PER_THREAD).clamp(1, most.max(1))
}

/// Run `produce`, compiling each job it submits: each is independent of the
/// rest, so `threads` work beside it. The results are in submission order, so
/// the code is the same on one thread or many.
fn compile_while<R>(isa: &dyn cranelift_codegen::isa::TargetIsa, threads: usize, cache: Option<Kept<'_>>, produce: impl FnOnce(&mut dyn FnMut(Job)) -> R) -> (R, Vec<Done>) {
    use std::sync::{Mutex, PoisonError, mpsc};
    if threads == 1 {
        let mut ctx = cranelift_codegen::Context::new();
        let mut scratch = ParamScratch::default();
        let mut done = Vec::new();
        let out = produce(&mut |job| done.push(compile_job(isa, &mut ctx, &mut scratch, cache, job)));
        return (out, done);
    }
    let (tx, rx) = mpsc::channel::<(usize, Job)>();
    let rx = Mutex::new(rx);
    let finished: Mutex<Vec<(usize, Done)>> = Mutex::new(Vec::new());
    let work = || {
        let mut ctx = cranelift_codegen::Context::new();
        let mut scratch = ParamScratch::default();
        loop {
            // The lock is released before the job runs.
            let next = rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok((at, job)) = next else { return };
            let out = compile_job(isa, &mut ctx, &mut scratch, cache, job);
            finished.lock().unwrap_or_else(PoisonError::into_inner).push((at, out));
        }
    };
    let out = std::thread::scope(|scope| {
        let mut started = 0;
        for _ in 0..threads {
            // Deep bodies recurse in the compiler; match the main thread.
            if std::thread::Builder::new().name("coil-compile".into()).stack_size(8 << 20).spawn_scoped(scope, work).is_ok() {
                started += 1;
            }
        }
        let mut count = 0;
        let out = produce(&mut |job| {
            let _ = tx.send((count, job));
            count += 1;
        });
        drop(tx);
        // With no thread started, this one does the work.
        if started == 0 {
            work();
        }
        out
    });
    let mut done = finished.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_unstable_by_key(|(at, _)| *at);
    (out, done.into_iter().map(|(_, d)| d).collect())
}

/// [`plan`] with `excluded` bodies refused for the given reason.
fn plan_without(bodies: &[NativeBody], excluded: &HashMap<usize, String>, body_ids: &StdHashMap<String, u32>) -> Plan {
    let by_label: HashMap<Label, usize> = bodies
        .iter()
        .enumerate()
        .filter_map(|(i, b)| Some((b.entry?, i)))
        .collect();
    let mut refused = Vec::new();
    let mut ok: HashMap<usize, Vec<usize>> = HashMap::default();
    for (i, b) in bodies.iter().enumerate() {
        if let Some(why) = excluded.get(&i) {
            refused.push((b.name.clone(), why.clone()));
            continue;
        }
        match eligible(&b.mir, &by_label) {
            Ok(callees) => {
                ok.insert(i, callees);
            }
            Err(why) => refused.push((b.name.clone(), why)),
        }
    }
    // A body that calls one that does not compile does not compile either.
    loop {
        let bad: Vec<usize> =
            ok.iter().filter(|(_, callees)| callees.iter().any(|c| !ok.contains_key(c))).map(|(&i, _)| i).collect();
        if bad.is_empty() {
            break;
        }
        for i in bad {
            ok.remove(&i);
            refused.push((bodies[i].name.clone(), CALLS_REFUSED.to_string()));
        }
    }
    let drop_polls = drop_polls(bodies, &ok);
    let mut moves: HashSet<usize> = ok
        .iter()
        .filter(|(i, _)| drop_polls.contains(i) || {
                bodies[**i].mir.blocks.iter().flat_map(|b| &b.insts).any(|inst| {
                    matches!(
                        inst,
                        MirInst::ArrayPush { .. } | MirInst::LanePush { .. } | MirInst::LanesToWords { .. } | MirInst::HostInvoke { .. } | MirInst::CallIndirect { .. } | MirInst::ResumeCoro { .. } | MirInst::FreeEarly { .. } | MirInst::Yield { .. } | MirInst::Ffi { .. } | MirInst::ExternCall { .. } | MirInst::VecLoop { .. }
                    )
                })
        })
        .map(|(&i, _)| i)
        .collect();
    loop {
        let more: Vec<usize> = ok
            .iter()
            .filter(|(i, callees)| !moves.contains(i) && callees.iter().any(|c| moves.contains(c)))
            .map(|(&i, _)| i)
            .collect();
        if more.is_empty() {
            break;
        }
        moves.extend(more);
    }
    let mut may_gc: HashSet<usize> = ok
        .iter()
        .filter(|(i, _)| drop_polls.contains(i) || bodies[**i].mir.blocks.iter().flat_map(|b| &b.insts).any(allocates))
        .map(|(&i, _)| i)
        .collect();
    loop {
        let more: Vec<usize> = ok
            .iter()
            .filter(|(i, callees)| !may_gc.contains(i) && callees.iter().any(|c| may_gc.contains(c)))
            .map(|(&i, _)| i)
            .collect();
        if more.is_empty() {
            break;
        }
        may_gc.extend(more);
    }
    let pcs = by_label
        .iter()
        .filter_map(|(&l, &i)| Some((l, *body_ids.get(&bodies[i].name)?)))
        .collect();
    let drops = bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| b.name.ends_with("::drop") && b.mir.params.len() == 1)
        .map(|(i, _)| i)
        .collect();
    // Bodies that may run interpreted code (which may panic and print a
    // backtrace): their calls name themselves in `NativeCtx::calls`.
    let has_drops = bodies.iter().any(|b| b.name.ends_with("::drop") && b.mir.params.len() == 1);
    let mut runtime_reach: HashSet<usize> = ok
        .iter()
        .filter(|(i, _)| drop_polls.contains(i) || bodies[**i].mir.blocks.iter().flat_map(|b| &b.insts).any(|inst| reaches_runtime(inst, has_drops)))
        .map(|(&i, _)| i)
        .collect();
    loop {
        let more: Vec<usize> = ok
            .iter()
            .filter(|(i, callees)| !runtime_reach.contains(i) && callees.iter().any(|c| runtime_reach.contains(c)))
            .map(|(&i, _)| i)
            .collect();
        if more.is_empty() {
            break;
        }
        runtime_reach.extend(more);
    }
    let used_params = compile_used_params(bodies, ok.keys());
    let pair_ops = ok.keys().filter_map(|&i| pair_op(&bodies[i].mir).map(|op| (i, op))).collect();
    let mut pair_access = HashMap::default();
    for (&label, &i) in &by_label {
        if ok.contains_key(&i) && let Some(op) = packed::Access::recognize(&bodies[i].mir) {
            pair_access.insert(label, op);
        }
    }
    let stores: Vec<_> = by_label.iter().filter_map(|(&label, &i)| {
        if !ok.contains_key(&i) { return None; }
        packed::Access::checked_store(&bodies[i].mir, &pair_access).map(|op| (label, op))
    }).collect();
    pair_access.extend(stores);
    let tail_sites = tail_sites(bodies, &ok, &by_label, &drops);
    let mut tail_conv: HashSet<usize> = tail_sites.keys().copied().collect();
    // A body that returns more than two words: the platform's convention
    // returns two in registers, the `tail` one up to eight.
    tail_conv.extend(ok.keys().copied().filter(|&i| !bodies[i].mir.ret_more_tys.is_empty()));
    for (i, blocks) in &tail_sites {
        let f = &bodies[*i].mir;
        tail_conv.extend(f.blocks.iter().filter(|b| blocks.contains(&b.id)).filter_map(|b| match b.insts.last() {
            Some(MirInst::Call { target, .. }) => by_label.get(target).copied(),
            _ => None,
        }));
    }
    let speculative = if handles_signals(bodies) { (0..bodies.len()).collect() } else { speculative_reach(bodies, &by_label) };
    // The counting hooks ([`Plan::hooks`]) are emitted at each count
    // change, never called.
    let mut compile: Vec<usize> = ok.into_keys().filter(|&i| !compiler::macros::is_memory_hook(&bodies[i].name)).collect();
    compile.sort_unstable();
    let pins = pin_reach(bodies, &by_label);
    let ffi_callbacks = may_call_back(bodies);
    let shares = may_share(bodies);
    let hook = |name: &str| bodies.iter().find(|b| b.name == name).map(|b| b.mir.clone());
    // The program's strategy's hooks: the tracing collector's or the
    // arena's when it carries them (both count only resource objects).
    let (hooks, arena, born_traced) = match (
        compiler::macros::MEM_GC_HOOKS.map(hook),
        compiler::macros::MEM_ARENA_HOOKS.map(hook),
        compiler::macros::MEM_RC_HOOKS.map(hook),
    ) {
        ([Some(retain), Some(release), Some(alloc), Some(last), Some(tree)], ..) => ([retain, release, alloc, last, tree], true, true),
        (_, [Some(retain), Some(release), Some(alloc), Some(last), Some(tree)], _) => ([retain, release, alloc, last, tree], true, false),
        (.., [Some(retain), Some(release), Some(alloc), Some(last), Some(tree)]) => ([retain, release, alloc, last, tree], false, false),
        _ => (embedded_hooks().clone(), false, false),
    };
    // Under the arena the objects native code makes are born immortal: no
    // count change touches them (memory strategies step 4a).
    // Under the tracing collector they are also its own to free (step 5a).
    let born_count = if arena { COUNT_IMMORTAL } else { 0 };
    // An arena region's `alloc` hook, for the allocations its code makes
    // in it (step 4c): none under the arena, where every object is born
    // immortal already.
    let region_alloc = if arena { None } else { hook(compiler::macros::MEM_REGION_ALLOC) };
    // A frame object is born with the immortal count, and only a counting
    // program's objects are born without it.
    let steps = steps_of(bodies, &compile);
    let frame_allocs = if arena { HashMap::default() } else { frame_allocs_of(bodies, &compile, &by_label, &tail_sites) };
    let calls = |name: &str| {
        let id = common::host_native_id(name).map(|id| id as u16);
        bodies.iter().any(|b| b.mir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::HostInvoke { native_id, .. } if Some(*native_id) == id)))
    };
    let stills = bodies.iter().any(|b| common::is_runtime_body(&b.name)) && (born_traced || may_cycle(bodies)) && calls("thread_spawn");
    let owned_types = if stills && !born_traced { types_with_drop(bodies) } else { HashSet::default() };
    let rt_funcs = bodies
        .iter()
        .filter(|b| common::is_runtime_body(&b.name))
        .map(|b| RtFunc {
            name: b.name.clone(),
            label: b.entry,
            symbol: common::runtime_entries().find(|(_, body)| *body == b.name).map(|(symbol, _)| symbol),
            mir: b.mir.clone(),
        })
        .collect();
    Plan { embed: false, byte_hooks: false, rt_inline: false, wait_records: false, count_spills: false, cow_sites: None, stops: None, active_records: false, compile, by_label, refused, moves, may_gc, speculative, pcs, drops, runtime_reach, used_params, pair_ops, pair_access, tail_sites, tail_conv, pins, drop_polls, ffi_callbacks, shares, cycles: !arena && may_cycle(bodies), cyclic_types: cyclic_types(bodies), hooks, stack_hooks: compiler::macros::STACK_HOOKS.map(hook), slab_hooks: compiler::macros::SLAB_HOOKS.map(hook), rt_funcs, rt_host_calls: Default::default(), born_count, born_traced, stills, owned_types, region_alloc, defer_rt: false, probes: false, func_cache: None, frame_allocs, steps }
}

/// [`Plan::hooks`]' increment hook, for [`Lower::emit_hook`].
const RETAIN: usize = 0;
/// [`Plan::hooks`]' decrement hook.
const RELEASE: usize = 1;
/// [`Plan::hooks`]' young allocation hook.
const ALLOC: usize = 2;
/// [`Plan::hooks`]' last owner's release, compiled out of line
/// ([`define_rc_last`]).
const LAST: usize = 3;
/// [`Plan::hooks`]' young enum tree release, compiled out of line too.
const TREE: usize = 4;

/// The embedded counting hooks (`mem_rc`), compiled once, for bodies that
/// carry none: a program's compile keeps them (memory strategies, step 3),
/// a hand-built body has none.
fn embedded_hooks() -> &'static [MirFunc; 5] {
    static HOOKS: std::sync::OnceLock<[MirFunc; 5]> = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| {
        let bodies = compiler::native_mir::without_native_capture(|| {
            compiler::native_mir::start_native_capture();
            let compiled = compiler::Pipeline::new().compile_src("fn main() {}");
            let bodies = compiler::native_mir::take_native_capture();
            compiled.map(|_| bodies)
        })
        .unwrap_or_else(|e| panic!("internal error: the embedded counting hooks do not compile: {e:?}"));
        compiler::macros::MEM_RC_HOOKS.map(|name| {
            bodies.iter().find(|b| b.name == name).unwrap_or_else(|| panic!("internal error: no `{name}` in the embedded hooks")).mir.clone()
        })
    })
}

/// With a `drop` in the program, the bodies that may let go of an
/// object's last owner (`MirInst::may_release`: a decrement, a store over
/// a reference, a host native such as `vec_clear`): a last owner there puts
/// a `drop` object on the heap's due list, and the body runs it right
/// after that op ([`Lower::release_poll`], #3524, #3536) and before it
/// returns (#3209). They may run code, so they count as moving arrays and
/// collecting. A strategy's hooks, which native code emits in place, never
/// poll. A program without a `drop` polls nowhere.
fn drop_polls(bodies: &[NativeBody], ok: &HashMap<usize, Vec<usize>>) -> HashSet<usize> {
    if !bodies.iter().any(|b| b.name.ends_with("::drop") && b.mir.params.len() == 1) {
        return HashSet::default();
    }
    ok.keys()
        .copied()
        .filter(|&i| !compiler::macros::is_memory_hook(&bodies[i].name))
        .filter(|&i| bodies[i].mir.blocks.iter().flat_map(|b| &b.insts).any(MirInst::may_release))
        .collect()
}

/// Whether the program registers a `signal` handler: then a handler's stop
/// request must reach every loop, as a cancel reaches a speculative job's,
/// so every body polls at the headers of loops with no call in them
/// (docs/internals/signals.md). A program that registers none pays nothing.
fn handles_signals(bodies: &[NativeBody]) -> bool {
    bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|bb| &bb.insts))
        .any(|x| matches!(x, MirInst::HostInvoke { native_id, .. } if *native_id == common::SIGNAL_ON_ID))
}

/// Whether any body of the program, compiled or left to the runtime, starts
/// a thread of its own: `thread_spawn`, or `thread_spawn_shared` (an
/// auto-par fork, whose jobs run on heaps of their own since B2.4). Only
/// then may an object be named from another thread's heap
/// ([`Plan::shares`]).
fn may_share(bodies: &[NativeBody]) -> bool {
    bodies
        .iter()
        .flat_map(|b| b.mir.blocks.iter().flat_map(|bb| &bb.insts))
        .any(|x| matches!(x, MirInst::HostInvoke { native_id, .. } if *native_id == common::THREAD_SPAWN_ID || *native_id == common::THREAD_SPAWN_SHARED_ID))
}

/// The bodies a speculative auto-par job may run (#2442): only those need
/// a poll in a loop that may run forever, since a cancel reaches a job
/// nowhere else. A job runs a function value a fork-join makes (the
/// bodies that call `thread_spawn_shared`, all compiler-made), and from
/// there whatever a body it runs names: its calls, the function values
/// and code pointers it makes. A body that calls a value or the host
/// (which may call one back) may reach any body whose code is taken
/// anywhere, and an allocation may run a type's `drop`.
fn speculative_reach(bodies: &[NativeBody], by_label: &HashMap<Label, usize>) -> HashSet<usize> {
    let insts = |i: usize| bodies[i].mir.blocks.iter().flat_map(|b| &b.insts);
    let mut work: Vec<usize> = Vec::new();
    for (i, _) in bodies.iter().enumerate() {
        if insts(i).any(|x| matches!(x, MirInst::HostInvoke { native_id, .. } if *native_id == common::THREAD_SPAWN_SHARED_ID)) {
            work.extend(insts(i).filter(|x| matches!(x, MirInst::Alloc { .. })).flat_map(named_labels).filter_map(|l| by_label.get(&l).copied()));
        }
    }
    let mut reach: HashSet<usize> = HashSet::default();
    let (mut values, mut drops) = (false, false);
    while let Some(i) = work.pop() {
        if !reach.insert(i) {
            continue;
        }
        work.extend(insts(i).flat_map(named_labels).filter_map(|l| by_label.get(&l).copied()));
        if !values && insts(i).any(|x| matches!(x, MirInst::CallIndirect { .. } | MirInst::HostInvoke { .. })) {
            values = true;
            for b in bodies {
                let taken = b.mir.blocks.iter().flat_map(|bb| &bb.insts).filter(|x| !matches!(x, MirInst::Call { .. }));
                work.extend(taken.flat_map(named_labels).filter_map(|l| by_label.get(&l).copied()));
            }
        }
        if !drops && insts(i).any(allocates) {
            drops = true;
            work.extend(bodies.iter().enumerate().filter(|(_, b)| b.name.ends_with("::drop")).map(|(j, _)| j));
        }
    }
    reach
}

/// The bodies that may run while some object is pinned: a share elsewhere
/// cannot meet a pinned object, so it needs no pin test (#2842). A pin is
/// set and cleared by one body (a `CowPin` and its `CowUnpin`), and the
/// object it pins is the one that body writes in place, made unique by the
/// caller, so while it is set only that body and what it runs can name the
/// object: its calls, the function values and code pointers it makes, any
/// body whose code is taken anywhere once it calls a value, the host, a
/// generator or foreign code (which may call one back), and the `drop`s an
/// allocation or a free may run. A pin a body leaves set at its exit is
/// never wrong to ignore: no in-place writer of it is live any more.
///
/// Every body, when what runs during a pin is not known from here: a body
/// in the reach that yields (its resumer runs with the pin set) or calls a
/// native that needs the runtime (which may park the task, so any task may
/// run), and any program that starts a thread (one may run any body at the
/// same time).
fn pin_reach(bodies: &[NativeBody], by_label: &HashMap<Label, usize>) -> HashSet<usize> {
    let insts = |i: usize| {
        let f = &bodies[i].mir;
        std::iter::once(f).chain(f.cleanup.as_deref()).flat_map(|f| f.blocks.iter().flat_map(|b| &b.insts))
    };
    let mut work: Vec<usize> = (0..bodies.len()).filter(|&i| insts(i).any(|x| matches!(x, MirInst::CowPin { .. }))).collect();
    if work.is_empty() {
        return HashSet::default();
    }
    let everything = || (0..bodies.len()).collect::<HashSet<usize>>();
    let threads = (0..bodies.len()).any(|i| {
        insts(i).any(|x| matches!(x, MirInst::HostInvoke { native_id, .. } if common::HOST_NATIVES.get(usize::from(*native_id)).is_some_and(|h| h.name.starts_with("thread_spawn"))))
    });
    if threads {
        return everything();
    }
    let mut reach: HashSet<usize> = HashSet::default();
    let (mut values, mut drops) = (false, false);
    while let Some(i) = work.pop() {
        if !reach.insert(i) {
            continue;
        }
        let unknown = insts(i).any(|x| match x {
            MirInst::Yield { .. } => true,
            MirInst::HostInvoke { native_id, .. } => common::host_enters_runtime(u64::from(*native_id)),
            _ => false,
        });
        if unknown {
            return everything();
        }
        work.extend(insts(i).flat_map(named_labels).filter_map(|l| by_label.get(&l).copied()));
        if !values && insts(i).any(|x| matches!(x, MirInst::CallIndirect { .. } | MirInst::HostInvoke { .. } | MirInst::ResumeCoro { .. } | MirInst::Ffi { .. } | MirInst::ExternCall { .. })) {
            values = true;
            for b in bodies {
                let f = &b.mir;
                let taken = std::iter::once(f).chain(f.cleanup.as_deref()).flat_map(|f| f.blocks.iter().flat_map(|bb| &bb.insts)).filter(|x| !matches!(x, MirInst::Call { .. }));
                work.extend(taken.flat_map(named_labels).filter_map(|l| by_label.get(&l).copied()));
            }
        }
        if !drops && insts(i).any(|x| allocates(x) || matches!(x, MirInst::FreeEarly { .. })) {
            drops = true;
            work.extend(bodies.iter().enumerate().filter(|(_, b)| b.name.ends_with("::drop")).map(|(j, _)| j));
        }
    }
    reach
}

/// The ids of the types registered with a `drop`.
/// The types the program registers a `drop` for, as
/// [`types_with_drop`]; `None` when a registration names its type by a
/// word that is not a constant.
fn registered_drops(bodies: &[NativeBody]) -> Option<HashSet<u32>> {
    let register = common::host_native_id("gc_register_finalizer").map(|id| id as u16);
    let mut types = HashSet::default();
    for b in bodies {
        for inst in b.mir.blocks.iter().flat_map(|block| &block.insts) {
            let MirInst::HostInvoke { native_id, args, .. } = inst else { continue };
            if Some(*native_id) == register {
                let word = args.first().and_then(|&a| const_i64(&b.mir, a))?;
                types.insert(word as u32 & (common::EARLY_DROP_FLAG - 1));
            }
        }
    }
    Some(types)
}

fn types_with_drop(bodies: &[NativeBody]) -> HashSet<u32> {
    let register = common::host_native_id("gc_register_finalizer").map(|id| id as u16);
    let mut types = HashSet::default();
    for b in bodies {
        for inst in b.mir.blocks.iter().flat_map(|block| &block.insts) {
            let MirInst::HostInvoke { native_id, args, .. } = inst else { continue };
            if Some(*native_id) == register
                && let Some(word) = args.first().and_then(|&a| const_i64(&b.mir, a))
                && args.get(1).and_then(|&a| const_i64(&b.mir, a)) != Some(0)
            {
                types.insert(word as u32 & (common::EARLY_DROP_FLAG - 1));
            }
        }
    }
    types
}

impl Plan {
    /// The values of `f` no cycle can go through: new objects of a class
    /// that neither closes one nor holds what can ([`Self::cyclic_types`]). A
    /// count change of one marks nothing.
    fn calm_values(&self, f: &MirFunc) -> HashSet<ValueId> {
        let Some(types) = self.cyclic_types.as_ref().filter(|_| self.cycles) else { return HashSet::default() };
        f.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                MirInst::Alloc { dest, kind: MirAllocKind::Object { type_id, .. }, .. }
                    if (1..common::EARLY_DROP_FLAG).contains(type_id) && !types.contains(type_id) =>
                {
                    Some(*dest)
                }
                _ => None,
            })
            .collect()
    }
}

/// The classes a cycle can go through or be reached from: the registered
/// ones with `HOLDS_CYCLIC_TYPE_FLAG`. `None` for a program compiled before
/// the flag (archive 11.0), whose cyclic classes come without it.
fn cyclic_types(bodies: &[NativeBody]) -> Option<HashSet<u32>> {
    let register = common::host_native_id("gc_register_finalizer").map(|id| id as u16);
    let mut types = HashSet::default();
    for b in bodies {
        for inst in b.mir.blocks.iter().flat_map(|block| &block.insts) {
            let MirInst::HostInvoke { native_id, args, .. } = inst else { continue };
            if Some(*native_id) != register {
                continue;
            }
            let word = args.first().and_then(|&a| const_i64(&b.mir, a))? as u32;
            if word & common::HOLDS_CYCLIC_TYPE_FLAG != 0 {
                types.insert(word & (common::EARLY_DROP_FLAG - 1));
            } else if word & common::CYCLIC_TYPE_FLAG != 0 {
                return None;
            }
        }
    }
    Some(types)
}

/// Whether every view holds across a call to host native `id`: a leaf
/// ([`common::HostReach::Leaf`]) collects nothing and runs no code, and
/// one that changes no array it is handed (no `HEAP_MUT` effect, and not
/// `from_bytes_take`, which empties its buffer) moves no storage.
fn keeps_views(id: u16) -> bool {
    use common::EffectFlags as E;
    common::host_is_leaf(u64::from(id))
        && id != common::FROM_BYTES_TAKE_ID
        && common::HOST_NATIVES.get(usize::from(id)).is_some_and(|n| !n.effects.contains(E::HEAP_MUT))
}

/// An instruction that may run interpreted code: a function value's call, a free
/// (in a program with `drop`s) or collection that may run `drop`s.
fn reaches_runtime(inst: &MirInst, drops: bool) -> bool {
    match inst {
        MirInst::CallIndirect { .. } | MirInst::ResumeCoro { .. } | MirInst::Ffi { .. } | MirInst::ExternCall { .. } => true,
        MirInst::FreeEarly { .. } => drops,
        MirInst::HostInvoke { native_id, .. } => {
            common::host_enters_runtime(u64::from(*native_id))
        }
        _ => false,
    }
}

/// A complete pure body, lowered both at direct calls and at its entry.
/// Wide Coil tuples compose these 128-bit operations. Cranelift selects
/// the encoding and any required legalization for the target CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairOp {
    Float(MirBinOp),
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Splat(u8),
    Packed(usize, packed::Op),
}

impl PairOp {
    fn lane(self) -> MirTy {
        if matches!(self, Self::Float(_)) { MirTy::F64 } else { MirTy::I64 }
    }

    fn accepts(self, f: &MirFunc, args: &[ValueId]) -> bool {
        (match self {
            Self::Splat(_) => args.len() == 1,
            Self::Packed(_, packed::Op::Shuffle(mask)) => matches!(args.len(), 2 | 4) && mask.iter().all(|&b| usize::from(b) < 8 * args.len()),
            _ => args.len() == 4,
        }) && args.iter().all(|&v| ty_of(f, v) == self.lane())
    }
}

/// Only explicitly wrapping integer arithmetic can be packed. Ordinary
/// Coil integer arithmetic must preserve its overflow traps.
fn lane_op(inst: &MirInst) -> Option<(PairOp, ValueId, ValueId)> {
    match inst {
        MirInst::Bin { op, ty, lhs, rhs, .. } => {
            let op = match (ty, op) {
                (MirTy::F64, MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div) => PairOp::Float(*op),
                (MirTy::I64, MirBinOp::BitAnd) => PairOp::And,
                (MirTy::I64, MirBinOp::BitOr) => PairOp::Or,
                (MirTy::I64, MirBinOp::Xor) => PairOp::Xor,
                _ => return None,
            };
            Some((op, *lhs, *rhs))
        }
        MirInst::HostInvoke { native_id, dest_hi: None, args, .. } => {
            let [lhs, rhs] = args.as_slice() else { return None };
            let op = match *native_id {
                common::NUM_WRAPPING_ADD_ID => PairOp::Add,
                common::NUM_WRAPPING_SUB_ID => PairOp::Sub,
                common::NUM_WRAPPING_MUL_ID => PairOp::Mul,
                _ => return None,
            };
            Some((op, *lhs, *rhs))
        }
        _ => None,
    }
}

fn pair_op(f: &MirFunc) -> Option<PairOp> {
    let [block] = f.blocks.as_slice() else { return None };
    let Some(Terminator::Return { lo: Some(lo), hi: Some(hi), more }) = &block.term else { return None };
    if !more.is_empty() || !f.ret_more_tys.is_empty() || f.cleanup.is_some() || !f.homes.is_empty() || is_generator(f) {
        return None;
    }
    let op = match (f.params.as_slice(), block.insts.as_slice()) {
        ([a0, a1, b0, b1], [x, y]) if (x.dest(), y.dest()) == (*lo, *hi) => {
            let (op, l, r) = lane_op(x)?;
            if (l, r) != (*a0, *b0) || lane_op(y)? != (op, *a1, *b1) {
                return None;
            }
            op
        }
        // (n, n) where n repeats the low byte, halfword or dword.
        // Match every use, so even the interpreter needs only Coil code.
        ([x], [
            MirInst::Const { dest: mask, c: MirConst::I64(bits) },
            and,
            MirInst::Const { dest: factor, c: MirConst::I64(repeat) },
            mul,
        ]) if lo == hi && *lo == mul.dest()
            && lane_op(and)? == (PairOp::And, *x, *mask)
            && lane_op(mul)? == (PairOp::Mul, and.dest(), *factor) => match (*bits, *repeat) {
                (0xff, 0x0101_0101_0101_0101) => PairOp::Splat(8),
                (0xffff, 0x0001_0001_0001_0001) => PairOp::Splat(16),
                (0xffff_ffff, 0x1_0000_0001) => PairOp::Splat(32),
                _ => return None,
            },
        _ => packed::pair(f, *lo, *hi)?,
    };
    (f.ret_ty == Some(op.lane()) && f.ret_hi_ty == f.ret_ty && op.accepts(f, &f.params)).then_some(op)
}

/// [`used_params`] of each of `bodies` at `which`.
fn compile_used_params<'a>(bodies: &[NativeBody], which: impl Iterator<Item = &'a usize>) -> HashMap<usize, usize> {
    which.map(|&i| (i, used_params(&bodies[i].mir))).collect()
}

/// The blocks of each compiled body whose last op takes the frame, as the
/// interpreter's does: a planned tail call in a body with no `defer`s. Here
/// also none that holds a `gc::root` handle until it returns, and only where
/// both bodies return the same words, which `return_call` needs.
fn tail_sites(bodies: &[NativeBody], ok: &HashMap<usize, Vec<usize>>, by_label: &HashMap<Label, usize>, drops: &HashSet<usize>) -> HashMap<usize, HashSet<BlockId>> {
    let returns = |f: &MirFunc| (cl_ty(f.ret_ty.unwrap_or(MirTy::I64)), f.ret_hi_ty.map(cl_ty), f.ret_more_tys.iter().map(|&t| cl_ty(t)).collect::<Vec<_>>());
    let mut sites: HashMap<usize, HashSet<BlockId>> = HashMap::default();
    for &i in ok.keys() {
        let f = &bodies[i].mir;
        if !f.homes.is_empty() || f.cleanup.is_some() || !root_handles(f).is_empty() || is_generator(f) {
            continue;
        }
        for b in &f.blocks {
            let Some(inst) = b.insts.last().filter(|inst| compiler::native_mir::is_tail_call_inst(f, b, inst)) else {
                continue;
            };
            let MirInst::Call { target, .. } = inst else { continue };
            let Some(&callee) = by_label.get(target) else { continue };
            if ok.contains_key(&callee) && !drops.contains(&callee) && returns(f) == returns(&bodies[callee].mir) {
                sites.entry(i).or_default().insert(b.id);
            }
        }
    }
    sites
}

/// Whether any instruction or terminator of `f` reads `v`.
/// The arrays a word `VecLoop` reads (`false`) or stores (`true`) lanes
/// of, a push's output left out (it moves).
/// Whether `inst` may drop word views ([`Lower::drop_views`]) on its hot
/// path or in a collection it may run: anything but the ops known not to.
fn may_drop_views(inst: &MirInst) -> bool {
    !matches!(
        inst,
        MirInst::Const { .. }
            | MirInst::Bin { .. }
            | MirInst::Cmp { .. }
            | MirInst::Select { .. }
            | MirInst::Unary { .. }
            | MirInst::Cast { .. }
            | MirInst::Phi { .. }
            | MirInst::Index { .. }
            | MirInst::StoreIndex { .. }
            | MirInst::ArrayLen { .. }
            | MirInst::ProductLoad { .. }
            | MirInst::MatchPayload { .. }
            | MirInst::HeapFieldStore { .. }
            | MirInst::LaneIndex { .. }
            | MirInst::LaneStore { .. }
            | MirInst::HomeLoad { .. }
            | MirInst::HomeStore { .. }
            | MirInst::ClearWord { .. }
            | MirInst::KeepAlive { .. }
            // A count change frees only objects the frame no longer reads.
            | MirInst::RcInc { .. }
            | MirInst::RcDec { .. }
            | MirInst::RcReuse { .. }
    )
}

/// Whether a store of `value` into an array may move a byte array's
/// storage to words ([`Lower::drop_byte_views`]): a word that may not be a
/// byte. A float, a bool or an object is never stored into a byte array
/// (only `byte` / `bool` arrays and bytes the runtime made are packed, and
/// a bool is `0` or `1`).
fn store_may_widen(f: &MirFunc, value: ValueId) -> bool {
    matches!(ty_of(f, value), MirTy::I64 | MirTy::MaybeObj | MirTy::Value)
}

/// The `float32` values of a body, for [`Lower::round_single`].
#[derive(Default)]
struct SingleValues {
    /// `RoundF32` results and the φs of only such values and single
    /// constants: kept in an `F32` variable beside their double.
    vars: HashSet<ValueId>,
    /// Double constants that are exactly a single (their bits).
    consts: HashMap<ValueId, u64>,
    /// `+ - * /` of two of the above whose result a `RoundF32` rounds:
    /// `(op, lhs, rhs)` by result.
    bins: HashMap<ValueId, (MirBinOp, ValueId, ValueId)>,
    /// The variables declared so far.
    declared: HashMap<ValueId, Variable>,
    /// `Index` reads of a number that a `RoundF32` rounds (a `float32`
    /// element), and `SharedBuffer<float32>` element reads: the read keeps
    /// the rounded single in an `F32` variable, the element itself when it
    /// comes from a singles view or the buffer's cells.
    loads: HashMap<ValueId, Option<Variable>>,
    /// Values only `RoundF32`s read: of a [`Self::loads`] read, the word
    /// of a single read is not needed.
    only_rounded: HashSet<ValueId>,
}

fn single_values(f: &MirFunc) -> SingleValues {
    let insts = || f.blocks.iter().flat_map(|b| &b.insts);
    let exact = |bits: u64| f64::from(f64::from_bits(bits) as f32).to_bits() == bits;
    let consts: HashMap<ValueId, u64> = insts()
        .filter_map(|i| match i {
            MirInst::Const { dest, c: MirConst::F64(bits) } if exact(*bits) => Some((*dest, *bits)),
            _ => None,
        })
        .collect();
    let mut vars: HashSet<ValueId> = insts()
        .filter_map(|i| match i {
            MirInst::Cast { dest, kind: MirCastKind::RoundF32, .. } => Some(*dest),
            _ => None,
        })
        .collect();
    if vars.is_empty() {
        return SingleValues::default();
    }
    // φs of singles: start from every double φ, drop one with a source
    // that is not a single until none changes.
    let phis: Vec<(ValueId, Vec<ValueId>)> = insts()
        .filter_map(|i| match i {
            MirInst::Phi { dest, ty: MirTy::F64, args } => Some((*dest, args.iter().map(|(_, v)| *v).collect())),
            _ => None,
        })
        .collect();
    let mut live: HashSet<ValueId> = phis.iter().map(|(d, _)| *d).collect();
    loop {
        let is_single = |v: &ValueId, live: &HashSet<ValueId>| vars.contains(v) || consts.contains_key(v) || live.contains(v);
        let gone: Vec<ValueId> = phis.iter().filter(|(d, srcs)| live.contains(d) && !srcs.iter().all(|s| is_single(s, &live))).map(|(d, _)| *d).collect();
        if gone.is_empty() {
            break;
        }
        for d in gone {
            live.remove(&d);
        }
    }
    vars.extend(live);
    let single = |v: &ValueId| vars.contains(v) || consts.contains_key(v);
    let rounded: HashSet<ValueId> = insts()
        .filter_map(|i| match i {
            MirInst::Cast { kind: MirCastKind::RoundF32, src, .. } => Some(*src),
            _ => None,
        })
        .collect();
    let bins = insts()
        .filter_map(|i| match i {
            MirInst::Bin { dest, op: op @ (MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div), ty: MirTy::F64, lhs, rhs }
                if rounded.contains(dest) && single(lhs) && single(rhs) =>
            {
                Some((*dest, (*op, *lhs, *rhs)))
            }
            _ => None,
        })
        .collect();
    let loads = insts()
        .filter_map(|i| match i {
            MirInst::Index { dest, .. } if rounded.contains(dest) && ty_of(f, *dest) == MirTy::F64 => Some((*dest, None)),
            // A `SharedBuffer<float32>` element read in place (#3204).
            MirInst::HostInvoke { dest, native_id, args, .. }
                if rounded.contains(dest) && matches!(cells_op(f, *native_id, args), Some(CellsOp::Get(CellKind::Single))) =>
            {
                Some((*dest, None))
            }
            _ => None,
        })
        .collect();
    // Values something other than a `RoundF32` reads.
    let mut read: HashSet<ValueId> = insts()
        .filter(|i| !matches!(i, MirInst::Cast { kind: MirCastKind::RoundF32, .. }))
        .flat_map(|i| i.operands())
        .collect();
    read.extend(f.blocks.iter().filter_map(|b| b.term.as_ref()).flat_map(|t| t.uses().collect::<Vec<_>>()));
    read.extend(f.debug_slots.values().copied());
    let only_rounded = rounded.difference(&read).copied().collect();
    SingleValues { vars, consts, bins, declared: HashMap::default(), loads, only_rounded }
}

/// The viewed arrays whose byte view ([`VIEW_BYTES`]) the body
/// reads or writes through its pointer: those it reads bytes of
/// ([`MirFunc::byte_loads`]) and those it stores a word that may be a
/// byte into, and the sources of a φ among them (the φ takes its source's
/// view along the edge). A store that widens a byte array drops only these
/// views: of any other array a byte view's length stays right, and its
/// element accesses need a word view.
fn byte_views(f: &MirFunc, viewed: &HashSet<ValueId>, byte_read: &HashSet<ValueId>) -> HashSet<ValueId> {
    let insts = || f.blocks.iter().flat_map(|b| &b.insts);
    let mut set: HashSet<ValueId> = insts()
        .filter_map(|i| match i {
            MirInst::StoreIndex { array, value, .. } if store_may_widen(f, *value) => Some(*array),
            _ => None,
        })
        .chain(byte_read.iter().copied())
        .filter(|v| viewed.contains(v))
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for i in insts() {
            if let MirInst::Phi { dest, args, .. } = i
                && set.contains(dest)
            {
                for (_, v) in args {
                    changed |= viewed.contains(v) && set.insert(*v);
                }
            }
        }
    }
    set
}

/// [`views_dropped_in`]'s step over `inst`: after an op that may drop
/// views, every viewed array; a phi takes its view at once; an element
/// access or a store leaves its array's view taken.
///
/// A store that widens a byte array ([`Lower::drop_byte_views`]) is not an
/// op that may drop views here: it is rare (a byte array holds `byte` or
/// `bool` words), and marking views maybe dropped at every store that may
/// widen puts a refill test and its runtime call on every later access in
/// the loop, which costs a word loop far more than the store (#3087). The
/// views it drops go through the helpers until the next op that drops
/// views takes them again.
fn drop_transfer(inst: &MirInst, viewed: &HashSet<ValueId>, lazy: &HashSet<ValueId>, set: &mut HashSet<ValueId>) {
    if may_drop_views(inst) {
        set.extend(viewed.iter().copied());
    }
    // A lazy view is taken at the array's first access, not where it is
    // defined ([`Lower::view_of`]).
    if !matches!(inst, MirInst::Phi { .. }) && lazy.contains(&inst.dest()) {
        set.insert(inst.dest());
    }
    match inst {
        // A φ's word view comes from its sources, which may have dropped
        // theirs ([`Lower::edge_phis`]).
        MirInst::Phi { dest, .. } => {
            if viewed.contains(dest) {
                set.insert(*dest);
            }
        }
        // These define a value and take no view of it ([`Lower::set`]).
        MirInst::Cast { dest, .. } | MirInst::Select { dest, .. } | MirInst::ResumeWord { dest, .. } => {
            if viewed.contains(dest) {
                set.insert(*dest);
            }
        }
        MirInst::LaneIndex { dest, dest_hi, dest_more, .. } => {
            set.extend([dest, dest_hi].into_iter().chain(dest_more).copied().filter(|d| viewed.contains(d)));
        }
        MirInst::HostInvoke { dest_hi: Some(hi), .. } => {
            if viewed.contains(hi) {
                set.insert(*hi);
            }
        }
        MirInst::Index { array, .. } | MirInst::StoreIndex { array, .. } | MirInst::ArrayLen { array, .. } => {
            set.remove(array);
        }
        _ => {}
    }
}

/// What [`Lower::lower_block`] reads of the body's lowering.
struct BlockCx<'a> {
    bound_array: Option<ValueId>,
    preds: &'a [Vec<BlockId>],
    headers: &'a HashSet<BlockId>,
    spins: &'a HashSet<BlockId>,
    stills: &'a HashSet<BlockId>,
    dropped_in: &'a HashMap<BlockId, HashSet<ValueId>>,
    viewed: &'a HashSet<ValueId>,
}

/// How a guarded access reaches its array ([`GuardLoop`]): through the
/// word view (a store: a plain one), byte view or singles view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GuardView {
    Bytes,
    Words { store: bool },
    Singles,
}

/// An access index `c * iv + k + sum(m * v)`: `terms` are the `(v, m)` of
/// values `v` from outside the loop, by `v` (a row's start `r * w` in
/// `g[r * w + j]`, an offset `n` in `o[n + i]`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Affine {
    c: i64,
    k: i64,
    terms: Vec<(ValueId, i64)>,
}

/// How far a guard lets a loop counter or a term of an [`Affine`] index
/// range (`|x| <= 2^40`): an index's math then cannot overflow.
const GUARD_MAX: i64 = 1 << 40;

/// A counted loop `while iv < n { ...; iv = iv + 1 }` whose element
/// accesses index `c * iv + k` of arrays defined outside it, that nothing
/// in it may move or resize. Native code checks every access of every
/// trip once, on the way into the loop: when all are in their views, a
/// copy of the loop runs with no per-access check; otherwise the loop as
/// it is (as a vector loop's guard does, [`Lower::lanes_guard`]).
struct GuardLoop {
    packed: bool,
    bound_array: Option<ValueId>,
    header: BlockId,
    body: HashSet<BlockId>,
    iv: ValueId,
    bound: ValueId,
    /// Each array's view and its accesses' indexes.
    arrays: Vec<(ValueId, GuardView, Vec<Affine>)>,
    /// The `(array, index)` pairs the guard covers.
    covered: HashSet<(ValueId, ValueId)>,
    /// Range checks of the body the guard decides: a block ending in a
    /// branch on `c * iv + k < x` (or `>=`, signed or unsigned, `x` from
    /// outside) one of whose arms never returns (a bounds check's panic).
    /// Each maps to the arm it takes on every trip; `(c, k, x)` go in the
    /// guard.
    checks: HashMap<BlockId, BlockId>,
    bounds: Vec<(Affine, ValueId)>,
    /// The values from outside the loop the guarded indexes read: the
    /// guard tests each is within `±GUARD_MAX`.
    terms: Vec<ValueId>,
    /// The loop's integer ops that compute a guarded index: with the
    /// counter and every term within `±GUARD_MAX`, none overflows, so the
    /// copy runs them with no overflow check.
    no_overflow: HashSet<ValueId>,
}

/// `v` as an [`Affine`] in loop counter `iv` and values from outside the
/// loop (`outside`): adds, subtracts and multiplies by a constant of
/// 64-bit ints, a few deep. `ops` collects the loop's ops on the way,
/// `read` every outside value read (one whose terms cancel included). None
/// when `v` is not one, or when some step could pass `2^61` with `iv` and
/// every value read within `±GUARD_MAX`.
#[allow(clippy::too_many_arguments)]
fn affine_walk(
    f: &MirFunc,
    defs: &HashMap<ValueId, &MirInst>,
    outside: &dyn Fn(&ValueId) -> bool,
    iv: ValueId,
    v: ValueId,
    depth: u32,
    ops: &mut Vec<ValueId>,
    read: &mut Vec<ValueId>,
) -> Option<Affine> {
    if v == iv {
        return Some(Affine { c: 1, k: 0, terms: Vec::new() });
    }
    if let Some(k) = const_i64(f, v) {
        return Some(Affine { c: 0, k, terms: Vec::new() });
    }
    if outside(&v) {
        read.push(v);
        return Some(Affine { c: 0, k: 0, terms: vec![(v, 1)] });
    }
    if depth > 4 {
        return None;
    }
    let Some(MirInst::Bin { op: op @ (MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul), ty: MirTy::I64, lhs, rhs, .. }) = defs.get(&v).copied() else {
        return None;
    };
    let a = affine_walk(f, defs, outside, iv, *lhs, depth + 1, ops, read)?;
    let b = affine_walk(f, defs, outside, iv, *rhs, depth + 1, ops, read)?;
    let constant = |x: &Affine| (x.c == 0 && x.terms.is_empty()).then_some(x.k);
    let r = match op {
        MirBinOp::Mul => {
            let (x, m) = match (constant(&a), constant(&b)) {
                (_, Some(m)) => (a, m),
                (Some(m), None) => (b, m),
                _ => return None,
            };
            let terms = x.terms.iter().map(|&(t, n)| Some((t, n.checked_mul(m)?))).collect::<Option<Vec<_>>>()?;
            Affine { c: x.c.checked_mul(m)?, k: x.k.checked_mul(m)?, terms }
        }
        _ => {
            let sign = if *op == MirBinOp::Sub { -1 } else { 1 };
            let mut terms = a.terms.clone();
            for &(t, n) in &b.terms {
                let n = n.checked_mul(sign)?;
                match terms.iter_mut().find(|(u, _)| *u == t) {
                    Some((_, m)) => *m = m.checked_add(n)?,
                    None => terms.push((t, n)),
                }
            }
            terms.retain(|&(_, m)| m != 0);
            terms.sort_unstable();
            Affine { c: a.c.checked_add(b.c.checked_mul(sign)?)?, k: a.k.checked_add(b.k.checked_mul(sign)?)?, terms }
        }
    };
    // The largest the result can be.
    let coefs = i128::from(r.c).abs() + r.terms.iter().map(|&(_, m)| i128::from(m).abs()).sum::<i128>();
    if coefs * i128::from(GUARD_MAX) + i128::from(r.k).abs() > 1 << 61 {
        return None;
    }
    ops.push(v);
    Some(r)
}

/// Whether block `id` never comes back: it, or the blocks it jumps on
/// to (a few), end in `unreachable` (a panic's path).
fn never_returns(f: &MirFunc, by_id: &HashMap<BlockId, &compiler::native_mir::MirBlock>, id: BlockId) -> bool {
    let mut at = id;
    for _ in 0..4 {
        let Some(b) = by_id.get(&at) else { return false };
        match &b.term {
            Some(Terminator::Unreachable) => return true,
            Some(Terminator::Jump { dest }) => at = *dest,
            _ => return false,
        }
    }
    let _ = f;
    false
}

/// The loops of `f` native code guards ([`GuardLoop`]): innermost loops
/// with one back edge, whose header tests `iv < n` (`n` from outside) and
/// leaves on the other edge, `iv` a φ stepping by one, and whose blocks hold
/// only ops that leave arrays where they are. `viewed` are the arrays
/// with views.
fn guard_loops(f: &MirFunc, preds: &[Vec<BlockId>], viewed: &HashSet<ValueId>, singles: &SingleValues, lower: Option<&Lower<'_>>) -> Vec<GuardLoop> {
    const MAX_COEF: i64 = 1 << 16;
    const MAX_OFF: i64 = 1 << 20;
    const MAX_TERMS: usize = 4;
    let mut back: HashMap<BlockId, Vec<BlockId>> = HashMap::default();
    for (header, src) in back_edges(f, preds) {
        back.entry(header).or_default().push(src);
    }
    if back.is_empty() || viewed.is_empty() {
        return Vec::new();
    }
    let mut def_block: HashMap<ValueId, BlockId> = HashMap::default();
    let mut defs: HashMap<ValueId, &MirInst> = HashMap::default();
    for b in &f.blocks {
        for inst in &b.insts {
            let d = inst.dest();
            def_block.insert(d, b.id);
            defs.insert(d, inst);
        }
    }
    let by_id: HashMap<BlockId, &compiler::native_mir::MirBlock> = f.blocks.iter().map(|b| (b.id, b)).collect();
    // Where vector loops stop: a loop that starts there runs their last
    // few lanes, too few trips to pay for a guard and a second copy.
    let stops: HashSet<ValueId> = f
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MirInst::VecLoop { stop, .. } => *stop,
            _ => None,
        })
        .collect();
    let from_stop = |v: ValueId| {
        let mut work = vec![(v, 0)];
        while let Some((v, depth)) = work.pop() {
            if stops.contains(&v) {
                return true;
            }
            if let Some(MirInst::Phi { args, .. }) = defs.get(&v).copied()
                && depth < 4
            {
                work.extend(args.iter().map(|(_, a)| (*a, depth + 1)));
            }
        }
        false
    };
    let mut out = Vec::new();
    for (&header, srcs) in &back {
        let [latch] = srcs.as_slice() else { continue };
        let body = loop_body(preds, header, *latch);
        // Innermost: no other loop's header inside.
        if back.keys().any(|h| *h != header && body.contains(h)) || header == f.entry {
            continue;
        }
        let outside = |v: &ValueId| def_block.get(v).is_none_or(|b| !body.contains(b));
        let hb = by_id[&header];
        let Some(Terminator::Br { cond, taken, not_taken }) = &hb.term else { continue };
        if !body.contains(taken) || body.contains(not_taken) {
            continue;
        }
        let Some(MirInst::Cmp { op: MirCmpOp::Lt, ty: MirTy::I64, lhs: iv, rhs: bound, .. }) = defs.get(cond).copied() else { continue };
        if def_block.get(iv) != Some(&header) {
            continue;
        }
        if body.len() == 2 && preds[latch.index()].as_slice() == [header]
            && let Some(g) = lower.and_then(|lower| lower.block_loop(f, header, *latch, *bound, *iv, outside(bound)))
        {
            out.push(g);
            continue;
        }
        if !outside(bound) { continue; }
        // `iv` steps by one along the back edge, and only there.
        let Some(MirInst::Phi { args, .. }) = defs.get(iv).copied() else { continue };
        let step = args.iter().find(|(from, _)| from == latch).map(|(_, v)| *v);
        let steps_by_one = step.and_then(|s| defs.get(&s).copied()).is_some_and(|i| {
            matches!(i, MirInst::Bin { op: MirBinOp::Add, ty: MirTy::I64, lhs, rhs, .. }
                if (lhs == iv && const_i64(f, *rhs) == Some(1)) || (rhs == iv && const_i64(f, *lhs) == Some(1)))
        });
        if !steps_by_one || args.iter().any(|(from, _)| from != latch && body.contains(from)) {
            continue;
        }
        if args.iter().any(|(from, v)| from != latch && from_stop(*v)) {
            continue;
        }
        // `c * iv + k + sum(m * v)` of an index, by its value, with the
        // loop's ops that compute it and the outside values it reads.
        let affine = |v: ValueId| -> Option<(Affine, Vec<ValueId>, Vec<ValueId>)> {
            let (mut ops, mut read) = (Vec::new(), Vec::new());
            let a = affine_walk(f, &defs, &outside, *iv, v, 0, &mut ops, &mut read)?;
            let fits = (1..=MAX_COEF).contains(&a.c)
                && (-MAX_OFF..=MAX_OFF).contains(&a.k)
                && a.terms.len() <= MAX_TERMS
                && a.terms.iter().all(|&(_, m)| (-MAX_COEF..=MAX_COEF).contains(&m));
            fits.then_some((a, ops, read))
        };
        // Per array: its view kind, its accesses, their index values, the
        // loop's ops that compute them and the outside values they read.
        type Seen = (Option<GuardView>, Vec<Affine>, Vec<ValueId>, Vec<ValueId>, Vec<ValueId>);
        let mut arrays: HashMap<ValueId, Seen> = HashMap::default();
        let mut bad: HashSet<ValueId> = HashSet::default();
        let mut fine = true;
        let mut stores = false;
        for b in body.iter().map(|b| by_id[b]) {
            for inst in &b.insts {
                stores |= matches!(inst, MirInst::StoreIndex { .. });
                let access = match guard_step(f, singles, inst) {
                    GuardStep::Access(array, index, view) => Some((array, index, view)),
                    GuardStep::Plain => None,
                    GuardStep::Other => {
                        fine = false;
                        None
                    }
                };
                let Some((array, index, view)) = access else { continue };
                if b.id == header || !outside(&array) || !viewed.contains(&array) {
                    bad.insert(array);
                    continue;
                }
                let Some((ck, ops, read)) = affine(index) else {
                    bad.insert(array);
                    continue;
                };
                let e = arrays.entry(array).or_insert((None, Vec::new(), Vec::new(), Vec::new(), Vec::new()));
                e.0 = match (e.0, view) {
                    (None, v) => Some(v),
                    (Some(GuardView::Words { store: a }), GuardView::Words { store: b }) => Some(GuardView::Words { store: a || b }),
                    (Some(a), b) if a == b => Some(a),
                    _ => {
                        bad.insert(array);
                        e.0
                    }
                };
                e.1.push(ck);
                e.2.push(index);
                e.3.extend(ops);
                e.4.extend(read);
            }
        }
        if !fine {
            continue;
        }
        let mut covered = HashSet::default();
        let mut list = Vec::new();
        let mut no_overflow: HashSet<ValueId> = HashSet::default();
        let mut terms: Vec<ValueId> = Vec::new();
        for (array, (view, cks, indexes, ops, read)) in arrays {
            let Some(view) = view.filter(|_| !bad.contains(&array)) else { continue };
            // A store through any alias can widen packed bytes to words.
            // Only reuse a byte pointer across a read-only loop.
            if view == GuardView::Bytes && stores {
                continue;
            }
            covered.extend(indexes.into_iter().map(|i| (array, i)));
            no_overflow.extend(ops);
            terms.extend(read);
            list.push((array, view, cks));
        }
        // Range checks a guard decides: `c * iv + k` against a value from
        // outside, with an arm that never returns.
        let mut checks = HashMap::default();
        let mut bounds = Vec::new();
        for b in body.iter().filter(|b| **b != header).map(|b| by_id[b]) {
            let Some(Terminator::Br { cond, taken, not_taken }) = &b.term else { continue };
            let Some(MirInst::Cmp { op, ty: MirTy::I64, lhs, rhs, .. }) = defs.get(cond).copied() else { continue };
            if !outside(rhs) {
                continue;
            }
            let Some((ck, ops, read)) = affine(*lhs) else { continue };
            let (inside, out_arm) = match op {
                MirCmpOp::Lt | MirCmpOp::ULt => (*taken, *not_taken),
                MirCmpOp::Ge | MirCmpOp::UGe => (*not_taken, *taken),
                _ => continue,
            };
            if body.contains(&out_arm) || !never_returns(f, &by_id, out_arm) {
                continue;
            }
            checks.insert(b.id, inside);
            bounds.push((ck, *rhs));
            no_overflow.extend(ops);
            terms.extend(read);
        }
        if list.is_empty() && checks.is_empty() {
            continue;
        }
        list.sort_by_key(|(a, _, _)| *a);
        bounds.sort_by(|(a, x), (b, y)| (x, a).cmp(&(y, b)));
        bounds.dedup();
        terms.sort_unstable();
        terms.dedup();
        out.push(GuardLoop { packed: false, bound_array: None, header, body, iv: *iv, bound: *bound, arrays: list, covered, checks, bounds, terms, no_overflow });
    }
    out.sort_by_key(|g| g.header);
    out
}

/// By loop header: the loop's blocks, and the viewed arrays defined
/// outside it whose elements or length it reads or writes.
type LoopRefills = HashMap<BlockId, (HashSet<BlockId>, HashSet<ValueId>)>;

/// The arrays each loop takes its views of on entry ([`Lower::edge_refills`]):
/// those it accesses that are defined outside it and are not lazy. A view
/// an op before the loop dropped (a call, a copy) is then taken again on
/// the edge into the loop, not by a refill in the loop: a call there, even
/// on a path that runs once, has every value the loop keeps in a register
/// spilled around it, so the whole loop reads them from the stack (#3177).
fn loop_refills(f: &MirFunc, mut out: LoopRefills, viewed: &HashSet<ValueId>, lazy: &HashSet<ValueId>) -> LoopRefills {
    for (body, arrays) in out.values_mut() {
        arrays.extend(external_arrays(f, body).filter(|a| viewed.contains(a) && !lazy.contains(a)));
    }
    out.retain(|_, (_, arrays)| !arrays.is_empty());
    out
}

/// For each block, the viewed arrays whose view some path into it may have
/// dropped since it was taken (a forward union to a fixed point). An access
/// to any other array reads through its view as it is, or through the
/// helpers when it is not one.
fn views_dropped_in(f: &MirFunc, viewed: &HashSet<ValueId>, lazy: &HashSet<ValueId>, refills: &LoopRefills) -> HashMap<BlockId, HashSet<ValueId>> {
    let mut ins: HashMap<BlockId, HashSet<ValueId>> = HashMap::default();
    if viewed.is_empty() {
        return ins;
    }
    // Lazy parameters' views are taken at their first access too.
    ins.insert(f.entry, f.params.iter().copied().filter(|p| lazy.contains(p)).collect());
    let mut changed = true;
    while changed {
        changed = false;
        for blk in &f.blocks {
            let mut set = ins.get(&blk.id).cloned().unwrap_or_default();
            for inst in &blk.insts {
                drop_transfer(inst, viewed, lazy, &mut set);
            }
            for s in blk.term.as_ref().map(|t| t.succs()).unwrap_or_default() {
                // An edge into a loop takes the views the loop reads again
                // ([`loop_refills`]).
                let taken = refills.get(&s).filter(|(body, _)| !body.contains(&blk.id)).map(|(_, arrays)| arrays);
                let into = ins.entry(s).or_default();
                let n = into.len();
                into.extend(set.iter().copied().filter(|a| !taken.is_some_and(|t| t.contains(a))));
                changed |= into.len() != n;
            }
        }
    }
    ins
}

/// Every `(array, off, false)` load of `e`.
/// Lanes in one vector of a native lane loop (128-bit vectors of 64-bit
/// lanes), and lanes per iteration of its vector loop (four vectors).
const VEC_LANES: i64 = 2;
const VEC_BLOCK: i64 = 4 * VEC_LANES;
// A block's bytes are one 8-byte load (`vlane`).
const _: () = assert!(VEC_BLOCK == 8);

/// A native int add fold keeps a sum per lane while each term is in
/// `-2^REDUCE_ADD_TERM .. 2^REDUCE_ADD_TERM` and the loop's sum before the
/// lane sums is below `2^61` in size, for `REDUCE_ADD_BLOCKS` blocks at a
/// time: then every partial the scalar loop's left fold takes is below
/// `2^61 + 512 * 2^52 = 2^62`, so none overflows and the sum is the one it
/// gets. Past that the lane sums go into the loop's sum and start again.
const REDUCE_ADD_TERM: i64 = 52;
const REDUCE_ADD_BLOCKS: i64 = 512 / VEC_BLOCK;

/// Where a vector of a native lane loop's block sits: lanes `p`, `p + 1`,
/// vector `half` of the block from lane `p0`.
#[derive(Clone, Copy)]
struct VecAt {
    p0: cranelift_codegen::ir::Value,
    half: usize,
    p: cranelift_codegen::ir::Value,
}

/// What a native vector block found that it cannot take as it is: lanes
/// that would trap (a sign bit set in `vec`'s lanes, or `scal` non-zero).
/// The block then runs again one lane at a time.
#[derive(Default)]
struct VecBad {
    vec: Option<cranelift_codegen::ir::Value>,
    /// Lanes flagged when not zero (an `i64x2`).
    nz: Option<cranelift_codegen::ir::Value>,
    scal: Option<cranelift_codegen::ir::Value>,
}

impl VecBad {
    /// Flag the lanes of `of` (an `i64x2`) whose sign bit is set.
    fn vector(&mut self, g: &mut Lower<'_>, of: cranelift_codegen::ir::Value) {
        let of = g.vcoerce(of, types::I64X2);
        self.vec = Some(match self.vec {
            None => of,
            Some(v) => g.b.ins().bor(v, of),
        });
    }

    /// Flag the lanes of `x` (an `i64x2`) that are not zero.
    fn nonzero(&mut self, g: &mut Lower<'_>, x: cranelift_codegen::ir::Value) {
        self.nz = Some(match self.nz {
            None => x,
            Some(v) => g.b.ins().bor(v, x),
        });
    }

    /// Flag a lane when `flag` (an `i8`) is non-zero.
    fn scalar(&mut self, g: &mut Lower<'_>, flag: cranelift_codegen::ir::Value) {
        self.scal = Some(match self.scal {
            None => flag,
            Some(v) => g.b.ins().bor(v, flag),
        });
    }

    /// An `i8`, non-zero when any lane was flagged; `None` when none can be.
    fn any(&self, g: &mut Lower<'_>) -> Option<cranelift_codegen::ir::Value> {
        let v = self.vec.map(|v| g.b.ins().vhigh_bits(types::I8, v));
        let z = self.nz.map(|v| g.b.ins().vany_true(v));
        [v, z, self.scal].into_iter().flatten().reduce(|a, b| g.b.ins().bor(a, b))
    }
}

/// [`Lower::native_reduce`]'s fold and lane layout, as
/// [`Lower::reduce_loop`] emits it for each array layout.
#[derive(Clone, Copy)]
struct ReduceShape {
    fold: u8,
    float: bool,
    lanewise: bool,
    add: bool,
    vec: bool,
    lane_ty: Type,
}

/// Which of the arrays a lane op may take as singles ([`Lower::singles_arrays`])
/// to try in `f32` storage, one native loop each, after the all-words
/// loop: every nonempty subset, largest first, so a loop mixing
/// `Vec<float32>` and `Vec<float>` storage runs natively whichever of its
/// arrays hold singles. Past [`MAX_SINGLES_SPLIT`] arrays only all of them.
fn singles_layouts(arrays: &HashSet<ValueId>) -> Vec<HashSet<ValueId>> {
    let mut all: Vec<ValueId> = arrays.iter().copied().collect();
    all.sort_unstable();
    if all.len() > MAX_SINGLES_SPLIT {
        return vec![arrays.clone()];
    }
    let mut out: Vec<HashSet<ValueId>> = (1u32..1 << all.len())
        .map(|m| all.iter().enumerate().filter(|(i, _)| m & (1 << i) != 0).map(|(_, a)| *a).collect())
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

/// Most `float` arrays one lane op tries each mix of word and `f32`
/// storage for ([`singles_layouts`]: `2^n - 1` loops).
const MAX_SINGLES_SPLIT: usize = 3;

/// Each array `e` loads, with the lane type it loads (`dense::TY_*`).
fn lane_load_tys(e: &compiler::native_mir::VecExpr, out: &mut Vec<(ValueId, u8)>) {
    use compiler::native_mir::VecExpr;
    match e {
        VecExpr::Splat { .. } | VecExpr::Index => {}
        VecExpr::Load { array, ty, .. } => out.push((*array, *ty)),
        VecExpr::Bin { lhs, rhs, .. } => {
            lane_load_tys(lhs, out);
            lane_load_tys(rhs, out);
        }
        VecExpr::Unary { src, .. } => lane_load_tys(src, out),
        VecExpr::Select { mask, then, els } => {
            lane_load_tys(mask, out);
            lane_load_tys(then, out);
            lane_load_tys(els, out);
        }
        VecExpr::Fma { a, b, c, .. } => {
            lane_load_tys(a, out);
            lane_load_tys(b, out);
            lane_load_tys(c, out);
        }
    }
}

fn lane_refs(e: &compiler::native_mir::VecExpr, store: bool, out: &mut Vec<(ValueId, ValueId, bool)>) {
    use compiler::native_mir::VecExpr;
    match e {
        VecExpr::Splat { .. } | VecExpr::Index => {}
        VecExpr::Load { array, off, .. } => out.push((*array, *off, store)),
        VecExpr::Bin { lhs, rhs, .. } => {
            lane_refs(lhs, store, out);
            lane_refs(rhs, store, out);
        }
        VecExpr::Unary { src, .. } => lane_refs(src, store, out),
        VecExpr::Select { mask, then, els } => {
            lane_refs(mask, store, out);
            lane_refs(then, store, out);
            lane_refs(els, store, out);
        }
        VecExpr::Fma { a, b, c, .. } => {
            lane_refs(a, store, out);
            lane_refs(b, store, out);
            lane_refs(c, store, out);
        }
    }
}

fn vec_loop_arrays(kind: &compiler::native_mir::VecLoopKind, out: &mut Vec<(ValueId, bool)>) {
    use compiler::native_mir::{VecExpr, VecLoopKind};
    fn reads(e: &VecExpr, out: &mut Vec<(ValueId, bool)>) {
        match e {
            VecExpr::Splat { .. } | VecExpr::Index => {}
            VecExpr::Load { array, .. } => out.push((*array, false)),
            VecExpr::Bin { lhs, rhs, .. } => {
                reads(lhs, out);
                reads(rhs, out);
            }
            VecExpr::Unary { src, .. } => reads(src, out),
            VecExpr::Select { mask, then, els } => {
                reads(mask, out);
                reads(then, out);
                reads(els, out);
            }
            VecExpr::Fma { a, b, c, .. } => {
                reads(a, out);
                reads(b, out);
                reads(c, out);
            }
        }
    }
    match kind {
        VecLoopKind::Reduce { term, stores, .. } => {
            reads(term, out);
            for (array, _, _, value) in stores {
                reads(value, out);
                out.push((*array, true));
            }
        }
        VecLoopKind::Store { stores } => {
            for (array, _, _, value) in stores {
                reads(value, out);
                out.push((*array, true));
            }
        }
        VecLoopKind::Push { value, .. } => reads(value, out),
    }
}

/// Whether a lane value can differ from lane to lane: it reads an array
/// or the lane's index.
fn lane_varies(e: &compiler::native_mir::VecExpr) -> bool {
    use compiler::native_mir::VecExpr;
    match e {
        VecExpr::Splat { .. } => false,
        VecExpr::Index | VecExpr::Load { .. } => true,
        VecExpr::Bin { lhs, rhs, .. } => lane_varies(lhs) || lane_varies(rhs),
        VecExpr::Unary { src, .. } => lane_varies(src),
        VecExpr::Select { mask, then, els } => lane_varies(mask) || lane_varies(then) || lane_varies(els),
        VecExpr::Fma { a, b, c, .. } => lane_varies(a) || lane_varies(b) || lane_varies(c),
    }
}

fn value_used(f: &MirFunc, v: ValueId) -> bool {
    f.blocks.iter().any(|b| {
        b.insts.iter().any(|i| i.operands().contains(&v))
            || b.term.as_ref().is_some_and(|t| t.uses().any(|u| u == v) || t.binds().contains(&v))
    })
}

/// The callees of `f` when its body is in the numeric tier.
fn eligible(f: &MirFunc, by_label: &HashMap<Label, usize>) -> Result<Vec<usize>, String> {
    eligible_in(f, by_label, false)
}

/// [`eligible`] of a body, or of a cleanup pad (`pad`).
fn eligible_in(f: &MirFunc, by_label: &HashMap<Label, usize>, pad: bool) -> Result<Vec<usize>, String> {
    if let Some(why) = f.emit_refusal {
        return Err(format!("no emission: {why}"));
    }
    if let Some(t) = f.homes.iter().find(|t| !numeric(**t)) {
        return Err(format!("defer home of {t:?}"));
    }
    for &p in &f.params {
        if !numeric(ty_of(f, p)) {
            return Err(format!("parameter type {:?}", ty_of(f, p)));
        }
    }
    // One word, two (a two-slot return: `lo`, then `hi`), or none (the
    // runtime returns a `0` word).
    match (f.ret_ty, f.ret_hi_ty) {
        (None, None) => {}
        (Some(t), None) if numeric(t) => {}
        (Some(t), Some(h)) if numeric(t) && numeric(h) => {}
        other => return Err(format!("return type {other:?}")),
    }
    // Words 3.. of a wide return, beside `lo` and `hi`.
    if let Some(t) = f.ret_more_tys.iter().find(|t| !numeric(**t)) {
        return Err(format!("return type {t:?}"));
    }
    if f.ret_more_tys.len() > compiler::native_mir::MAX_CALL_RET_MORE || (!f.ret_more_tys.is_empty() && f.ret_hi_ty.is_none()) {
        return Err(format!("return of {} words past the second", f.ret_more_tys.len()));
    }
    let mut callees = Vec::new();
    let pairs = barrier_pairs(f);
    let need = |v: &ValueId| -> Result<(), String> {
        let t = ty_of(f, *v);
        if numeric(t) { Ok(()) } else { Err(format!("value type {t:?}")) }
    };
    let need_scalar = |v: &ValueId| -> Result<(), String> {
        let t = ty_of(f, *v);
        if scalar(t) { Ok(()) } else { Err(format!("{t:?} in arithmetic")) }
    };
    let need_heap = |v: &ValueId| -> Result<(), String> {
        let t = ty_of(f, *v);
        if t == MirTy::HeapRef { Ok(()) } else { Err(format!("{t:?} read as an object")) }
    };
    for b in &f.blocks {
        for inst in &b.insts {
            let mut one = || -> Result<(), String> {
                match inst {
                    MirInst::Const { dest, .. } => need(dest)?,
                    // Bit ops are exact on any word: niche matches tag and
                    // untag `Option` / `Result` words with them.
                    MirInst::Bin { dest, op: MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor, ty, lhs, rhs }
                        if *ty != MirTy::F64 =>
                    {
                        need(dest)?;
                        need(lhs)?;
                        need(rhs)?;
                    }
                    MirInst::Bin { dest, op, ty, lhs, rhs } => {
                        need_scalar(dest)?;
                        need_scalar(lhs)?;
                        need_scalar(rhs)?;
                        if *ty == MirTy::Bool && !op.requires_int() {
                            return Err("bool arithmetic".into());
                        }
                    }
                    // Heap words compare as `i64` words, as `DenseCmp` does.
                    MirInst::Cmp { dest, ty, lhs, rhs, .. } => {
                        if !scalar(*ty) && !heap_word(*ty) {
                            return Err(format!("compare of {ty:?}"));
                        }
                        need_scalar(dest)?;
                        need(lhs)?;
                        need(rhs)?;
                    }
                    MirInst::Select { dest, cond, then, els, .. } => {
                        need_scalar(dest)?;
                        need_scalar(cond)?;
                        need_scalar(then)?;
                        need_scalar(els)?;
                    }
                    // Native code roots every heap word it holds across a
                    // call that may collect: nothing to keep.
                    MirInst::KeepAlive { dest, value } => {
                        need(dest)?;
                        need(value)?;
                    }
                    MirInst::Probe { dest, .. } => need(dest)?,
                    // `!w` is `w == 0`, exact on any word (`None` is 0).
                    MirInst::Unary { dest, op: MirUnaryOp::Not, src } if ty_of(f, *src) != MirTy::F64 => {
                        need_scalar(dest)?;
                        need(src)?;
                    }
                    MirInst::Unary { dest, src, .. } => {
                        need_scalar(dest)?;
                        need_scalar(src)?;
                    }
                    MirInst::Cast { dest, kind, src, .. } => {
                        if *kind == MirCastKind::Word {
                            need(dest)?;
                            need(src)?;
                        } else {
                            need_scalar(dest)?;
                            need_scalar(src)?;
                        }
                    }
                    MirInst::Index { dest, array, index, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                        need_scalar(index)?;
                    }
                    MirInst::ArrayLen { dest, array } => {
                        need_scalar(dest)?;
                        need_heap(array)?;
                    }
                    MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, .. } => {
                        need(dest)?;
                        need(dest_hi)?;
                        for w in dest_more {
                            need(w)?;
                        }
                        need_heap(array)?;
                        need_scalar(index)?;
                    }
                    MirInst::LaneStore { dest, array, index, lo, hi, more, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                        need_scalar(index)?;
                        need(lo)?;
                        need(hi)?;
                        for w in more {
                            need(w)?;
                        }
                    }
                    MirInst::LanePush { dest, array, lo, hi, more, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                        need(lo)?;
                        need(hi)?;
                        for w in more {
                            need(w)?;
                        }
                    }
                    MirInst::LanesToWords { dest, array, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                    }
                    MirInst::ProductLoad { dest, object, .. } => {
                        need(dest)?;
                        need_heap(object)?;
                    }
                    MirInst::StoreIndex { dest, array, index, value, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                        need_scalar(index)?;
                        need(value)?;
                    }
                    MirInst::HeapFieldStore { dest, object, value, .. } => {
                        need(dest)?;
                        need_heap(object)?;
                        need(value)?;
                    }
                    MirInst::Alloc { dest, kind, elems, .. } => {
                        need(dest)?;
                        for e in elems {
                            need(e)?;
                        }
                        match kind {
                            MirAllocKind::Array | MirAllocKind::Lanes { .. } | MirAllocKind::Enum { .. } => {}
                            MirAllocKind::DropEnum { .. } => {}
                            MirAllocKind::Object { .. } if elems.is_empty() => {}
                            // A function value: its body must have an entry
                            // id, so it counts as a callee.
                            MirAllocKind::Fn { target, .. }
                            | MirAllocKind::PolyFn { target }
                            | MirAllocKind::PolyFnCapture { target, .. }
                            | MirAllocKind::Coro { target } => {
                                let Some(&callee) = by_label.get(target) else {
                                    return Err("function value of an unknown body".into());
                                };
                                callees.push(callee);
                            }
                            other => return Err(format!("allocation {other:?}")),
                        }
                    }
                    MirInst::ArrayPush { dest, array, value, .. } => {
                        need(dest)?;
                        need_heap(array)?;
                        need(value)?;
                    }
                    MirInst::GcBarrier { dest, .. } => {
                        need(dest)?;
                        if !pairs.contains_key(dest) {
                            return Err("GcBarrier without an allocation".into());
                        }
                    }
                    MirInst::Cow { dest, src, field, .. } => {
                        need(dest)?;
                        if field.is_some() {
                            need_heap(src)?;
                        } else {
                            need(src)?;
                        }
                    }
                    MirInst::CowIndex { dest, array, index } => {
                        need(dest)?;
                        need_heap(array)?;
                        need_scalar(index)?;
                    }
                    MirInst::CowPin { dest, src } => {
                        need_scalar(dest)?;
                        need(src)?;
                    }
                    MirInst::CowUnpin { dest, src, saved } => {
                        need(dest)?;
                        need(src)?;
                        need_scalar(saved)?;
                    }
                    MirInst::RcReuse { dest, src, .. } => {
                        need_scalar(dest)?;
                        need(src)?;
                    }
                    MirInst::AllocAt { dest, slot, kind, elems, .. } => {
                        need(dest)?;
                        if let Some(slot) = slot {
                            need_scalar(slot)?;
                        }
                        for e in elems {
                            need(e)?;
                        }
                        if !matches!(kind, MirAllocKind::Enum { .. } | MirAllocKind::Object { .. }) {
                            return Err("an allocation in place of a kind other than an enum or an instance".to_string());
                        }
                    }
                    MirInst::RcInc { dest, src, guard } | MirInst::RcDec { dest, src, guard } => {
                        need_scalar(dest)?;
                        need(src)?;
                        if let Some(g) = guard {
                            need_scalar(g)?;
                        }
                    }
                    MirInst::Phi { dest, args, .. } => {
                        need(dest)?;
                        for (_, v) in args {
                            need(v)?;
                        }
                    }
                    MirInst::Call { dest, dest_hi, dest_more, target, args } => {
                        if let Some(h) = dest_hi {
                            need(h)?;
                        }
                        for w in dest_more {
                            need(w)?;
                        }
                        need(dest)?;
                        for a in args {
                            need(a)?;
                        }
                        let Some(&callee) = by_label.get(target) else {
                            return Err("call to an unknown body".into());
                        };
                        callees.push(callee);
                    }
                    MirInst::MatchPayload { dest, scrutinee, .. } => {
                        need(dest)?;
                        if !heap_word(ty_of(f, *scrutinee)) {
                            return Err(format!("match payload of {:?}", ty_of(f, *scrutinee)));
                        }
                    }
                    MirInst::String { dest, .. } => need(dest)?,
                    // A code pointer (a dictionary method's entry id).
                    MirInst::CodePtr { dest, target } => {
                        need(dest)?;
                        let Some(&callee) = by_label.get(target) else {
                            return Err("code pointer of an unknown body".into());
                        };
                        callees.push(callee);
                    }
                    MirInst::HomeLoad { dest, home } => {
                        need(dest)?;
                        if usize::from(*home) >= f.homes.len() {
                            return Err("home out of range".into());
                        }
                    }
                    MirInst::HomeStore { dest, home, value } => {
                        need(dest)?;
                        need(value)?;
                        if usize::from(*home) >= f.homes.len() {
                            return Err("home out of range".into());
                        }
                    }
                    MirInst::LoadStatic { dest, .. } => need(dest)?,
                    MirInst::StoreStatic { dest, value, .. } => {
                        need(dest)?;
                        need(value)?;
                    }
                    MirInst::FreeEarly { dest, value, .. } => {
                        need(dest)?;
                        need(value)?;
                    }
                    MirInst::Print { dest, src } => {
                        need(dest)?;
                        need(src)?;
                    }
                    MirInst::CallIndirect { dest, callee, args, pair, .. } => {
                        need(dest)?;
                        need(callee)?;
                        for a in args {
                            need(a)?;
                        }
                        // A two-word result reads the callee's one word
                        // through `unpair` when it has no twin.
                        if let Some((hi, unpair)) = pair {
                            need(hi)?;
                            let Some(&un) = by_label.get(unpair) else {
                                return Err("call to an unknown body".into());
                            };
                            callees.push(un);
                        }
                    }
                    MirInst::ResumeCoro { dest, handle, send } => {
                        need(dest)?;
                        need(handle)?;
                        if let Some(s) = send {
                            need(s)?;
                        }
                    }
                    MirInst::DoneCoro { dest, handle } => {
                        need_scalar(dest)?;
                        need(handle)?;
                    }
                    MirInst::YieldWord { dest, value, .. } => {
                        need_scalar(dest)?;
                        need(value)?;
                    }
                    MirInst::ResumeWord { dest, .. } => need_scalar(dest)?,
                    // Through its stub on the runtime (`coil_native_ffi`).
                    MirInst::Ffi { dest, args, .. } => {
                        need(dest)?;
                        for a in args {
                            need(a)?;
                        }
                        if args.len() > 16 {
                            return Err("FFI op of more than 16 words".into());
                        }
                    }
                    MirInst::ExternCall { dest, sig, args } => {
                        need(dest)?;
                        for a in args {
                            need(a)?;
                        }
                        // The runtime's call takes all but the address.
                        if args.len() - 1 + sig.variadic.as_ref().map_or(0, Vec::len) > common::FFI_CALL_MAX_WORDS {
                            return Err("extern call of more words than the runtime's call takes".into());
                        }
                    }
                    // A generator body: it runs on a fiber of its own and a
                    // yield suspends it.
                    MirInst::Yield { dest, value, from, .. } => {
                        let _ = from;
                        if f.ret_hi_ty.is_some() {
                            return Err("generator returning two words".into());
                        }
                        need(dest)?;
                        need(value)?;
                    }
                    MirInst::Panic { msg, .. } => need(msg)?,
                    // The runtime's lane code (`VScan` / `VLoop`) over a
                    // frame of the values' words (`coil_native_vector`).
                    MirInst::ByteScan { .. } | MirInst::VecLoop { .. } => {
                        for v in inst.dests().chain(inst.operands()) {
                            need(&v)?;
                        }
                        if compiler::native_mir::vector_op(inst).is_none() {
                            return Err("vector op the lane encoding cannot hold".into());
                        }
                    }
                    // A cleanup pad's end (lowered to nothing).
                    MirInst::HostInvoke { dest, native_id, .. } if pad && *native_id == common::UNWIND_RESUME_ID => {
                        need(dest)?;
                    }
                    MirInst::HostInvoke { dest, dest_hi, native_id, args, .. } => {
                        need(dest)?;
                        if let Some(h) = dest_hi {
                            need(h)?;
                        }
                        for a in args {
                            need(a)?;
                        }
                        match common::HOST_NATIVES.get(usize::from(*native_id)) {
                            Some(_) if args.len() <= 16 => {}
                            Some(h) => return Err(format!("host call `{}` of more than 16 words", h.name)),
                            None => return Err(format!("host call {native_id} outside the standard table")),
                        }
                    }
                    MirInst::Stringify { dest, src, .. } => {
                        need(dest)?;
                        need(src)?;
                    }
                    MirInst::StrEq { dest, lhs, rhs, .. } => {
                        need_scalar(dest)?;
                        need(lhs)?;
                        need(rhs)?;
                    }
                    // Native code keeps no frame words for the collector to
                    // scan, so there is nothing to zero.
                    MirInst::ClearWord { dest, .. } => need(dest)?,
                }
                Ok(())
            };
            one().map_err(|e| if e.starts_with("instruction ") { e } else { format!("{e} in {}", inst_name(inst)) })?;
        }
        match &b.term {
            Some(Terminator::Jump { .. }) | Some(Terminator::Unreachable) => {}
            Some(Terminator::Br { cond, .. }) => need_scalar(cond)?,
            Some(Terminator::Return { lo, hi, more }) => {
                if lo.is_some() != f.ret_ty.is_some() || hi.is_some() != f.ret_hi_ty.is_some() || more.len() != f.ret_more_tys.len() {
                    return Err("return width".into());
                }
                for v in lo.iter().chain(hi).chain(more) {
                    need(v)?;
                }
            }
            Some(Terminator::JumpIfMatch { scrutinee, tag, payloads, .. }) => {
                match ty_of(f, *scrutinee) {
                    MirTy::HeapRef => {}
                    // A niche word is its own payload, read with `MatchPayload`.
                    MirTy::NicheOpt | MirTy::NicheRes if *tag <= 1 && payloads.is_empty() => {}
                    t => return Err(format!("match on {t:?} tag {tag}")),
                }
                for p in payloads {
                    need(p)?;
                }
            }
            None => return Err("block without terminator".into()),
        }
    }
    // A body with `defer`s compiles with its cleanup pad, or not at all.
    if let Some(cleanup) = &f.cleanup {
        if pad || cleanup.cleanup.is_some() {
            return Err("defer pad shape".into());
        }
        callees.extend(eligible_in(cleanup, by_label, true).map_err(|why| format!("defer pad: {why}"))?);
    }
    Ok(callees)
}

fn inst_name(i: &MirInst) -> String {
    let s = format!("{i:?}");
    s.split([' ', '{', '(']).next().unwrap_or("?").to_string()
}

// ---------------------------------------------------------------------------
// Declarations

struct Ids {
    /// Target capabilities checked once for all bodies in the module.
    byte_shuffle: bool,
    wide_compare: bool,
    /// Native-convention body: `(ctx, params..) -> ret`.
    imp: HashMap<usize, FuncId>,
    /// driver entry: `(ctx, *const u64) -> u64`.
    entry: HashMap<usize, FuncId>,
    /// Cleanup pad of a body with `defer`s: `(ctx, *const u64 homes) -> u64`.
    pad: HashMap<usize, FuncId>,
    defer: FuncId,
    claim: FuncId,
    fmod: FuncId,
    powf: FuncId,
    ipow: FuncId,
    /// Heap reads (`coil_native_*`).
    index: FuncId,
    len: FuncId,
    store_index: FuncId,
    set_field: FuncId,
    view: FuncId,
    lane_view: FuncId,
    str_view: FuncId,
    map_str_eq: FuncId,
    fn_entry: FuncId,
    /// [`define_value_call`], generated per module.
    value_call: FuncId,
    value_call_pair: FuncId,
    /// What a function value of each compiled body needs to know of it, and
    /// the values' code the module defines ([`ValueCode`]).
    value_bodies: HashMap<usize, ValueBody>,
    values: std::cell::RefCell<ValueCodes>,
    fn_entry_pair: FuncId,
    /// Copy-on-write (these allocate, never collect).
    cow: FuncId,
    cow_field: FuncId,
    cow_index: FuncId,
    /// Reference count ops (`coil_native_rc`).
    rc: FuncId,
    /// A decrement's last owner ([`define_rc_last`]), generated per module.
    rc_last: FuncId,
    /// A young enum tree's release ([`define_rc_last`]'s `tree` hook).
    rc_tree: FuncId,
    /// `coil_native_index` and `coil_native_store_index` behind calls that
    /// clobber no register ([`define_quiet_helpers`]), generated per module.
    quiet_index: FuncId,
    quiet_store_index: FuncId,
    /// Reuse in place (`coil_native_rc_reuse`, `coil_native_rc_take`,
    /// `coil_native_offer_slot`).
    rc_reuse: FuncId,
    rc_take: FuncId,
    offer_slot: FuncId,
    /// Allocation (`coil_native_alloc`, `coil_native_array_push`,
    /// `coil_native_array_reserve`).
    alloc: FuncId,
    array_push: FuncId,
    array_reserve: FuncId,
    /// Lane array element ops (`LaneIndex` / `LaneStore` / `LanePush`)
    /// and the in-place `LanesToWords`.
    lane_index: FuncId,
    lane_store: FuncId,
    lane_push: FuncId,
    lanes_to_words: FuncId,
    /// The same of a wide element, its words through a stack buffer
    /// (`coil_native_lane_index_wide` / `_store_wide` / `_push_wide`).
    lane_index_wide: FuncId,
    lane_store_wide: FuncId,
    lane_push_wide: FuncId,
    probe: FuncId,
    /// Boxed enum matches.
    enum_tag: FuncId,
    /// Program strings (`STRING`).
    string: FuncId,
    /// Content / structural `==` (`StrEq`).
    eq: FuncId,
    str_eq: FuncId,
    /// `STRINGIFY`.
    stringify: FuncId,
    /// `FreeEarly` (queued for the runtime).
    free_early: FuncId,
    /// Bails and native panics (`coil_native_unwind`).
    unwind: FuncId,
    /// `PRINT`.
    print: FuncId,
    /// Direct host natives.
    host: FuncId,
    /// The entry of each host native the runtime written in Coil has
    /// (`common::RUNTIME_HOST_FAMILIES`); empty on another.
    host_families: HashMap<u16, FuncId>,
    ffi: FuncId,
    /// `ByteScan` / `VecLoop` (`coil_native_vector`).
    vector: FuncId,
    /// Calls to bodies on the runtime.
    call_value: FuncId,
    resume: FuncId,
    coro_done: FuncId,
    gen_yield: FuncId,
    /// Collections at safepoints.
    collect: FuncId,
    /// What a long loop calls while a collector on another thread waits for
    /// this one, and the block with its word ([`Plan::stills`]).
    still: Option<(FuncId, cranelift_module::DataId)>,
    /// Explicit `panic`.
    panic: FuncId,
    ffi_arg: FuncId,
    ffi_done: FuncId,
    ffi_str: FuncId,
    ffi_struct_in: FuncId,
    ffi_struct_out: FuncId,
    va_call: FuncId,
    va_call_f: FuncId,
    va_call_p: FuncId,
    cb_fn: FuncId,
    /// A program whose C code may call back ([`Plan::ffi_callbacks`]): its
    /// direct calls' trampolines and its callbacks' thunks.
    cb: Option<CbIds>,
    /// Set when a lowered body calls an extern function through the
    /// runtime's call ([`Lower::runtime_extern_call`]).
    runtime_ffi: std::cell::Cell<bool>,
    /// The runtime written in Coil's functions ([`define_runtime`]), by body name.
    rt_ids: std::cell::RefCell<HashMap<String, FuncId>>,
    /// Under [`Plan::defer_rt`]: the runtime's functions, lowered and not
    /// compiled yet ([`coil_jit`] compiles the ones the module reaches).
    rt_pending: std::cell::RefCell<Vec<Job>>,
    /// The runtime's small bodies a program's call takes in place
    /// ([`inline_runtime_calls`]), as lowered, by function.
    rt_inline: std::cell::RefCell<Arc<RtBodies>>,
    /// The runtime helpers a cold call in a loop may take through a
    /// wrapper that clobbers no register ([`quiet_cold_calls`]).
    quietable: HashSet<FuncId>,
    /// Each such helper's wrapper, declared at its first use, in order.
    quiet: std::cell::RefCell<Vec<(FuncId, FuncId)>>,
    /// Each compiled function's code size, source lines and unwind info,
    /// for DWARF ([`dwarf::write`]).
    lines: std::cell::RefCell<Vec<FuncDebug>>,
    /// Each compiled function's `(body, part, spills, reloads)`, when
    /// [`Plan::count_spills`] asks.
    spills: std::cell::RefCell<Vec<(usize, &'static str, u32, u32)>>,
}

/// What a debugger needs of a compiled function.
struct FuncDebug {
    id: FuncId,
    /// Its code size.
    len: u32,
    lines: CodeLines,
    frame: Option<CodeFrame>,
    /// Where each labelled value is ([`label_ranges`]).
    labels: dwarf::LabelRanges,
}

/// Each function's named locals, by its body's name.
type DebugLocals<'a> = HashMap<&'a str, &'a [common::DebugLocal]>;

/// `debug`'s named locals as [`define_all`] looks them up.
fn debug_locals(debug: Option<&common::ProgramDebug>) -> DebugLocals<'_> {
    debug.map(|d| d.fn_locals.iter().map(|f| (f.function.as_str(), f.locals.as_slice())).collect()).unwrap_or_default()
}

/// The label of each value of `f` that binds a named local: the index in
/// `locals` of the local it binds (`MirFunc::local_binds`).
fn value_labels(f: &MirFunc, locals: &[common::DebugLocal]) -> HashMap<ValueId, u32> {
    if locals.is_empty() {
        return HashMap::default();
    }
    let by_local: HashMap<u32, u32> = locals.iter().enumerate().map(|(k, l)| (l.local, k as u32)).collect();
    f.local_binds.iter().filter_map(|(local, v)| Some((*v, *by_local.get(&local.0)?))).collect()
}

/// Where Cranelift placed each labelled value, as DWARF registers and
/// offsets from the canonical frame address.
fn label_ranges(isa: &dyn cranelift_codegen::isa::TargetIsa, ranges: &cranelift_codegen::ValueLabelsRanges) -> dwarf::LabelRanges {
    use cranelift_codegen::LabelValueLoc;
    let mut out: dwarf::LabelRanges = ranges
        .iter()
        .map(|(label, rs)| {
            let rs = rs
                .iter()
                .filter(|r| r.start < r.end)
                .filter_map(|r| {
                    let at = match r.loc {
                        LabelValueLoc::Reg(reg) => dwarf::VarAt::Reg(isa.map_regalloc_reg_to_dwarf(reg).ok()?),
                        LabelValueLoc::CFAOffset(off) => dwarf::VarAt::Cfa(off),
                    };
                    Some((r.start, r.end, at))
                })
                .collect();
            (label.as_u32(), rs)
        })
        .collect();
    out.sort_by_key(|l| l.0);
    out
}

/// How to unwind through a function's code.
type CodeFrame = cranelift_codegen::isa::unwind::systemv::UnwindInfo;

/// A function's code ranges and their source locations: `(start, end, loc)`.
type CodeLines = Vec<(u32, u32, common::DebugLoc)>;

/// [`CbIds`] a body uses, and its code pointers' body ids.
struct CbRefs {
    calls: HashMap<CShape, FuncRef>,
    thunks: HashMap<(u32, u32), FuncRef>,
    pcs: HashMap<ValueId, u32>,
}

/// [`Ids::cb`].
struct CbIds {
    /// A trampoline per [`CShape`]: `(ctx, addr, args..)`, which records its
    /// frame pointer and the call's context ([`coil_native_cb_enter`])
    /// around the C call.
    calls: HashMap<CShape, FuncId>,
    /// A C-convention thunk per callback: the coil function's body id and
    /// the callback signature ([`coil_native_callback`]).
    thunks: HashMap<(u32, u32), FuncId>,
    /// Those of the functions an executable on the runtime written in Coil
    /// may be passed as a value, which `coil_native_cb_fn` finds there.
    values: Vec<(u32, u32)>,
    enter: FuncId,
    leave: FuncId,
    callback: FuncId,
}

/// Whether C code may call back into coil while an extern call runs: an
/// extern function takes a callback, or the program declares or invokes
/// through `ffi::declare` / `ffi::invoke`, whose signatures only the run
/// knows. A callback a library kept may run during any later call.
fn may_call_back(bodies: &[NativeBody]) -> bool {
    // Module setup (each of its parts) declares each extern function: its
    // callbacks are the extern calls'.
    let setup = |b: &NativeBody| b.name.ends_with("__module_setup") || b.name.contains("__module_setup_part");
    bodies.iter().any(|b| {
        b.mir.blocks.iter().flat_map(|blk| &blk.insts).any(|i| match i {
            MirInst::ExternCall { sig, .. } => sig.params.iter().any(|&t| common::decode_tag_operand(t).0 == common::tag::CALLBACK),
            MirInst::Ffi { op: compiler::native_mir::MirFfiOp::Invoke, .. } => true,
            MirInst::Ffi { op: compiler::native_mir::MirFfiOp::Declare, .. } => !setup(b),
            _ => false,
        })
    })
}

/// How a direct extern call passes one argument.
#[derive(Clone, Copy)]
enum CArg {
    /// The word as this C type.
    Word(Type),
    /// A sized C integer (`int32`, `uint8`, …): the `int` word narrowed to
    /// this type and widened back (sign or zero extended, `signed`), passed
    /// as a whole register as C callers do.
    Int(Type, bool),
    /// The pointer [`coil_native_ffi_arg`] makes of the word
    /// (`FFI_ARG_*`).
    Ptr(u64),
    /// A struct by value: struct `id`'s C bytes
    /// ([`coil_native_ffi_struct_in`]) passed `how`, from a
    /// buffer of `size` bytes (a multiple of 8). `lends`: a field points at
    /// data the runtime makes for the call (a string, a lending field),
    /// dropped by [`coil_native_ffi_done`].
    Struct { id: u32, size: u32, how: SPass, lends: bool },
    /// A C function pointer: the native thunk that calls the coil function
    /// (its code pointer word) with this callback signature (a
    /// `tag::CALLBACK` aux).
    Callback(u32),
}

/// The C signature of a direct extern call as it is made: its parameters
/// (a struct result's hidden pointer, padding, a struct copied onto the
/// stack and a variadic call's address included) and results. A call that
/// a C callback may interrupt goes through one trampoline per shape
/// ([`define_callbacks`]), which forwards the special parameters as they
/// are.
type CShape = (Vec<AbiParam>, Vec<Type>);

/// [`CShape`] of a direct call passing `params` and taking `ret` (`va` for
/// a variadic one with `nfixed` declared parameters), as
/// [`Lower::direct_extern_call`] makes it.
fn c_shape(call: &CCall, nfixed: usize) -> CShape {
    use cranelift_codegen::ir::ArgumentPurpose;
    let CCall { ref params, ret, va, ref image } = *call;
    let word = AbiParam::new;
    let mut ps = Vec::new();
    if let Some(image) = image {
        ps.extend(image.slots().into_iter().map(|(s, t)| match s {
            ImageSlot::Sret => AbiParam::special(t, ArgumentPurpose::StructReturn),
            _ => word(t),
        }));
    } else if let CRet::Struct { n: 0, .. } = ret {
        ps.push(AbiParam::special(types::I64, ArgumentPurpose::StructReturn));
    }
    for (i, p) in params.iter().enumerate().filter(|_| image.is_none()) {
        if let (Some(CVa::Stack { gpad, fpad }), true) = (va, i == nfixed) {
            ps.extend(std::iter::repeat_n(word(types::I64), usize::from(gpad)));
            ps.extend(std::iter::repeat_n(word(types::F64), usize::from(fpad)));
        }
        ps.push(match *p {
            CArg::Word(t) => word(t),
            CArg::Int(..) | CArg::Ptr(_) | CArg::Callback(_) => word(types::I64),
            CArg::Struct { how: SPass::Regs(tys, _, n), .. } => {
                ps.extend(tys[..usize::from(n)].iter().map(|&t| word(t)));
                continue;
            }
            CArg::Struct { how: SPass::Ref, .. } => word(types::I64),
            CArg::Struct { how: SPass::Stack, size, .. } => AbiParam::special(types::I64, ArgumentPurpose::StructArgument(size)),
        });
    }
    match va {
        Some(CVa::Thunk { pad }) => ps.extend(std::iter::repeat_n(word(types::I64), usize::from(pad) + 1)),
        Some(CVa::ThunkF { pad }) => ps.extend(std::iter::repeat_n(word(types::F64), usize::from(pad) + 1)),
        _ => {}
    }
    let rs = match ret {
        CRet::Void | CRet::Struct { n: 0, .. } => Vec::new(),
        CRet::Word(t) | CRet::Int(t, _) => vec![t],
        CRet::Bool => vec![types::I8],
        CRet::Str => vec![types::I64],
        CRet::Struct { regs, n, .. } => regs[..usize::from(n)].to_vec(),
    };
    (ps, rs)
}

/// The [`CbIds::thunks`] key of a callback argument of signature `aux`
/// naming the body `pc`: a closure callback's (a `userdata` parameter) is
/// the signature's alone, [`CLOSURE_THUNK`], since its thunk calls the
/// closure C passes back.
fn thunk_key(aux: u32, pc: Option<u32>) -> Option<(u32, u32)> {
    let closure = common::decode_callback_sig(aux).is_some_and(|(ps, _)| ps.contains(&common::tag::USERDATA));
    if closure { Some((CLOSURE_THUNK, aux)) } else { pc.map(|pc| (pc, aux)) }
}

/// The body id of a closure callback's thunk: none, the driver calls the
/// closure in the userdata word (`Driver::callback`).
const CLOSURE_THUNK: u32 = u32::MAX;

/// A callback signature's C parameter and result types (`bool` a byte).
fn callback_c_types(aux: u32) -> Option<(Vec<Type>, Option<Type>)> {
    use common::tag;
    let (params, ret) = common::decode_callback_sig(aux)?;
    let ty = |t: u32| match t {
        tag::FLOAT => types::F64,
        tag::FLOAT32 => types::F32,
        tag::BOOL => types::I8,
        _ => types::I64,
    };
    Some((params.iter().map(|&t| ty(t)).collect(), (ret != tag::VOID).then(|| ty(ret))))
}

/// The code pointer each value of `f` holds that a `CodePtr` makes: the
/// body id of the function it names.
fn code_ptr_pcs(f: &MirFunc, plan: &Plan) -> HashMap<ValueId, u32> {
    f.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            MirInst::CodePtr { dest, target } => plan.pcs.get(target).map(|&pc| (*dest, pc)),
            _ => None,
        })
        .collect()
}

/// Where a struct argument's bytes go.
#[derive(Clone, Copy)]
enum SPass {
    /// In registers: its first `n` pieces, each loaded as that type from
    /// that byte offset.
    Regs([Type; 4], [u8; 4], u8),
    /// Copied onto the stack by the call (x86-64 System V's memory class).
    Stack,
    /// A pointer to the caller's copy (AArch64 and Windows x64, when large).
    Ref,
}

/// What a direct extern call's C result is.
#[derive(Clone, Copy)]
enum CRet {
    Void,
    /// A word of this C type (`int`, `float`, `ptr`).
    Word(Type),
    /// A C `bool`: any nonzero byte is `true`.
    Bool,
    /// A sized C integer of this type, sign or zero extended (`signed`) to
    /// an `int`.
    Int(Type, bool),
    /// A C string, made a coil string ([`coil_native_ffi_str`]).
    Str,
    /// A struct by value, made a record of struct `id`
    /// ([`coil_native_ffi_struct_out`]): in registers (the
    /// eightbytes as these types), or (`n` `0`) written through a hidden
    /// pointer to a buffer of `size` bytes.
    Struct { id: u32, size: u32, regs: [Type; 4], offs: [u8; 4], n: u8 },
}

/// How a direct call to a variadic C function passes the arguments after
/// the declared ones (`...`), beyond what a fixed call does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CVa {
    /// As declared ones: AArch64's AAPCS64, and Windows x64 with `float`
    /// arguments in the integer registers (the `CArg`s say so).
    Plain,
    /// x86-64 System V: `al` holds an upper bound of the vector registers
    /// used. The call goes through [`coil_native_va_call`],
    /// which sets it, with `pad` zero words and the C function's address
    /// after the arguments (so the address is in `r9`).
    Thunk { pad: u8 },
    /// x86-64 System V with every integer register taken by arguments: as
    /// `Thunk`, through [`coil_native_va_call_f`], with
    /// `pad` zero `double`s and the address in `xmm7`.
    ThunkF { pad: u8 },
    /// Apple arm64: every variadic argument in an 8-byte stack slot. `gpad`
    /// integer and `fpad` floating-point zero words after the declared
    /// arguments use up the registers left.
    Stack { gpad: u8, fpad: u8 },
}

/// A direct extern call as [`direct_extern`] places it: each argument's
/// value, the result, and either the per-argument placement (`va` for a
/// variadic call) or an [`Image`].
#[derive(Clone)]
struct CCall {
    params: Vec<CArg>,
    ret: CRet,
    va: Option<CVa>,
    image: Option<Image>,
}

/// A direct extern call placed register by register and stack word by
/// stack word from the classifier's plan: every argument register is a
/// parameter (zero where the plan leaves it free), then the stack
/// arguments as 8-byte words, which Cranelift puts in that order from the
/// stack pointer, where the plan has laid them out. The shapes the
/// per-argument placement cannot say go here: a struct the AArch64 plan
/// puts on the stack, Apple arm64's packed stack arguments, and an x86-64
/// System V variadic call that takes every register.
#[derive(Clone)]
struct Image {
    plan: common::c_abi::CallPlan,
    /// The argument registers of each kind.
    gprs: u8,
    fprs: u8,
    /// x86-64 System V variadic: through
    /// [`coil_native_va_call_p`], with the C function's
    /// address in the pinned register.
    va: bool,
    /// Windows x64: four positional registers, each an integer or a vector
    /// one, and the stack from byte 32.
    win64: bool,
}

/// A parameter of an [`Image`] call.
#[derive(Clone, Copy)]
enum ImageSlot {
    /// AArch64's indirect result pointer (`x8`).
    Sret,
    Gpr(u8),
    Fpr(u8),
    /// The stack word at this byte offset.
    Word(u32),
}

impl Image {
    /// The call's parameters in order, with their Cranelift types.
    fn slots(&self) -> Vec<(ImageSlot, Type)> {
        use common::c_abi::{Reg, RetPlan};
        let mut out = Vec::new();
        if self.plan.ret == (RetPlan::Indirect { reg: Reg::Gpr(8) }) {
            out.push((ImageSlot::Sret, types::I64));
        }
        if self.win64 {
            // A position the plan gives only a vector register is a
            // `double`; a variadic `double` (both) goes in the integer one,
            // which the callee reads.
            let used = |r: Reg| {
                self.plan.ret == (RetPlan::Indirect { reg: r })
                    || self.plan.args.iter().any(|a| match a {
                        common::c_abi::ArgPlan::Direct(pieces) => pieces.iter().any(|p| p.loc == common::c_abi::Loc::Reg(r)),
                        common::c_abi::ArgPlan::Indirect { loc } => *loc == common::c_abi::Loc::Reg(r),
                    })
            };
            out.extend((0..4).map(|n| if used(Reg::Fpr(n)) && !used(Reg::Gpr(n)) { (ImageSlot::Fpr(n), types::F64) } else { (ImageSlot::Gpr(n), types::I64) }));
            out.extend((32..self.plan.stack_size).step_by(8).map(|off| (ImageSlot::Word(off), types::I64)));
            return out;
        }
        out.extend((0..self.gprs).map(|n| (ImageSlot::Gpr(n), types::I64)));
        out.extend((0..self.fprs).map(|n| (ImageSlot::Fpr(n), types::F64)));
        out.extend((0..self.plan.stack_size).step_by(8).map(|off| (ImageSlot::Word(off), types::I64)));
        out
    }
}

/// The C calling convention a direct extern call follows, as far as
/// passing structs by value and variadic arguments differs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CAbi {
    /// x86-64 System V (Linux, macOS, the BSDs).
    SysV64,
    /// Windows x64.
    Win64,
    /// AArch64 (AAPCS64, and Apple's variant of it, which passes structs
    /// the same way and variadic arguments on the stack).
    Arm64 { apple: bool },
    /// Anything else: struct calls go through the runtime.
    Other,
}

impl CAbi {
    fn of(isa: &dyn cranelift_codegen::isa::TargetIsa) -> Self {
        match (isa.name(), isa.default_call_conv()) {
            ("x64", CallConv::SystemV) => Self::SysV64,
            ("x64", CallConv::WindowsFastcall) => Self::Win64,
            ("aarch64", CallConv::SystemV) => Self::Arm64 { apple: false },
            ("aarch64", CallConv::AppleAarch64) => Self::Arm64 { apple: true },
            _ => Self::Other,
        }
    }

    /// The classifier's convention (`common::c_abi`); none for `Other`.
    fn c_abi(self) -> Option<common::c_abi::Abi> {
        use common::c_abi::Abi;
        match self {
            Self::SysV64 => Some(Abi::SysV64),
            Self::Win64 => Some(Abi::Win64),
            Self::Arm64 { apple: false } => Some(Abi::Arm64),
            Self::Arm64 { apple: true } => Some(Abi::AppleArm64),
            Self::Other => None,
        }
    }
}

/// Whether a flattened `extern struct` field is a number or bool, which the
/// runtime packs for a direct call without allocating.
fn c_plain_field(t: u32) -> bool {
    use common::tag;
    matches!(t, tag::INT | tag::FLOAT | tag::FLOAT32 | tag::BOOL | tag::INT8 | tag::INT16 | tag::INT32 | tag::UINT8 | tag::UINT16 | tag::UINT32 | tag::UINT64)
}

/// The C scalar a number or bool tag is (a field, a parameter or a
/// result): `int` an `int64_t`, `bool` a byte.
fn c_scalar(t: u32) -> Option<common::c_abi::Scalar> {
    use common::c_abi::Scalar;
    use common::tag;
    Some(match t {
        tag::INT => Scalar::I64,
        tag::UINT64 => Scalar::U64,
        tag::FLOAT => Scalar::F64,
        tag::FLOAT32 => Scalar::F32,
        tag::BOOL | tag::UINT8 => Scalar::U8,
        tag::INT8 => Scalar::I8,
        tag::INT16 => Scalar::I16,
        tag::UINT16 => Scalar::U16,
        tag::INT32 => Scalar::I32,
        tag::UINT32 => Scalar::U32,
        _ => return None,
    })
}

/// A struct field's C scalar: a number or bool as [`c_scalar`], a
/// `string`, `ptr`, callback or lending field (`readonly Vec<…>`,
/// `readonly S`) a pointer, which the runtime makes when it packs the
/// struct.
fn c_field(t: u32) -> Option<common::c_abi::Scalar> {
    use common::tag;
    match t {
        tag::STRING | tag::PTR | tag::CALLBACK | tag::CONST_BYTES | tag::FLOATS32 | tag::INTS | tag::STRINGS | tag::STRUCT_REF | tag::CONST_STRUCTS => Some(common::c_abi::Scalar::Ptr),
        _ => c_scalar(t),
    }
}

/// An `extern struct` as the classifier sees it (`None`: a field a direct
/// call does not place, or an empty struct).
fn c_struct(st: &compiler::native_mir::MirCStruct) -> Option<common::c_abi::CStruct> {
    if st.size == 0 || st.fields.is_empty() {
        return None;
    }
    let fields = st.fields.iter().map(|&(off, t)| Some((off, c_field(t)?))).collect::<Option<Vec<_>>>()?;
    Some(common::c_abi::CStruct { size: st.size, align: st.align.max(1), fields })
}

/// A sized C integer tag's Cranelift type and whether it is signed.
fn sized_int(t: u32) -> (Type, bool) {
    use common::tag;
    match t {
        tag::INT8 => (types::I8, true),
        tag::INT16 => (types::I16, true),
        tag::INT32 => (types::I32, true),
        tag::UINT8 => (types::I8, false),
        tag::UINT16 => (types::I16, false),
        _ => (types::I32, false),
    }
}

/// The registers a struct's pieces travel in, as Cranelift types and byte
/// offsets in the struct: an integer register as an `i64`, a vector one as
/// a `double` (on AArch64 a C `float` of a homogeneous aggregate as an
/// `f32`, four bytes apart). `None` when a piece is not in a register.
fn piece_regs(pieces: &[common::c_abi::Piece], abi: CAbi) -> Option<([Type; 4], [u8; 4], u8)> {
    use common::c_abi::{Loc, Reg};
    if pieces.len() > 4 {
        return None;
    }
    let (mut tys, mut offs) = ([types::I64; 4], [0u8; 4]);
    for (k, p) in pieces.iter().enumerate() {
        tys[k] = match p.loc {
            Loc::Reg(Reg::Gpr(_)) => types::I64,
            Loc::Reg(Reg::Fpr(_)) if p.size == 4 && matches!(abi, CAbi::Arm64 { .. }) => types::F32,
            Loc::Reg(Reg::Fpr(_)) => types::F64,
            Loc::Stack(_) => return None,
        };
        offs[k] = u8::try_from(p.src).ok()?;
    }
    Some((tys, offs, pieces.len() as u8))
}

/// How a direct call passes an extern call's arguments and takes its
/// result: `int`, the sized integers, `float`, `bool`, `string`, byte
/// views and buffers, `ptr` and (on x86-64 and AArch64) structs of numbers
/// and bools by value; the same results, but byte views, and `void`; a
/// variadic function's arguments after the declared ones (`...`) as C's
/// default promotions make them, structs as declared ones, with the
/// [`CVa`] the convention needs. Where each value goes is `common::c_abi::classify`'s
/// plan, placed per argument, or word by word ([`Image`]) where that
/// cannot say it. `None`: it has another struct or callback type, and
/// goes through the runtime.
fn direct_extern(sig: &compiler::native_mir::MirExternSig, abi: CAbi) -> Option<CCall> {
    use common::c_abi::{ArgPlan, CType, Loc, RetPlan, Scalar};
    use common::tag;
    let c_abi = abi.c_abi()?;
    // A variadic call's tags name every argument; the declared ones first.
    let tail = match &sig.variadic {
        Some(tags) => Some(tags.get(sig.params.len()..)?),
        None => None,
    };
    let struct_type = |id: u32| Some(CType::Struct(c_struct(sig.struct_layout(id)?)?));
    let (ret, ret_c) = match common::decode_tag_operand(sig.ret) {
        (tag::VOID, _) => (CRet::Void, None),
        (tag::INT | tag::PTR | tag::UINT64, _) => (CRet::Word(types::I64), Some(CType::Scalar(Scalar::I64))),
        (tag::FLOAT, _) => (CRet::Word(types::F64), Some(CType::Scalar(Scalar::F64))),
        (tag::FLOAT32, _) => (CRet::Word(types::F32), Some(CType::Scalar(Scalar::F32))),
        (t @ (tag::INT8 | tag::INT16 | tag::INT32 | tag::UINT8 | tag::UINT16 | tag::UINT32), _) => {
            let (ty, signed) = sized_int(t);
            (CRet::Int(ty, signed), Some(CType::Scalar(c_scalar(t)?)))
        }
        (tag::BOOL, _) => (CRet::Bool, Some(CType::Scalar(Scalar::U8))),
        (tag::STRING, _) => (CRet::Str, Some(CType::Scalar(Scalar::Ptr))),
        (tag::STRUCT, id) => {
            let size = sig.struct_layout(id)?.size.next_multiple_of(8);
            // Placed below, from the plan.
            (CRet::Struct { id, size, regs: [types::I64; 4], offs: [0; 4], n: 0 }, Some(struct_type(id)?))
        }
        _ => return None,
    };
    let mut params = Vec::with_capacity(sig.params.len());
    let mut c_params = Vec::with_capacity(sig.params.len());
    for &t in &sig.params {
        let ptr = CType::Scalar(Scalar::Ptr);
        let (p, c) = match common::decode_tag_operand(t) {
            (tag::INT | tag::UINT64, _) => (CArg::Word(types::I64), CType::Scalar(Scalar::I64)),
            (tag::FLOAT, _) => (CArg::Word(types::F64), CType::Scalar(Scalar::F64)),
            (tag::FLOAT32, _) => (CArg::Word(types::F32), CType::Scalar(Scalar::F32)),
            (tag::BOOL, _) => (CArg::Word(types::I8), CType::Scalar(Scalar::U8)),
            (t @ (tag::INT8 | tag::INT16 | tag::INT32 | tag::UINT8 | tag::UINT16 | tag::UINT32), _) => {
                let (ty, signed) = sized_int(t);
                (CArg::Int(ty, signed), CType::Scalar(c_scalar(t)?))
            }
            (tag::STRING, _) => (CArg::Ptr(FFI_ARG_CSTR), ptr),
            (tag::CONST_BYTES, _) => (CArg::Ptr(FFI_ARG_CONST_BYTES), ptr),
            (tag::BYTES, _) => (CArg::Ptr(FFI_ARG_BYTES), ptr),
            (tag::FLOATS32, _) => (CArg::Ptr(FFI_ARG_FLOATS32), ptr),
            (tag::STRINGS, _) => (CArg::Ptr(FFI_ARG_STRINGS), ptr),
            (tag::INTS, aux) if aux <= 0xFFFF => (CArg::Ptr(FFI_ARG_INTS | (u64::from(aux) << 16)), ptr),
            // A packed C array of structs (#3271), made by the runtime.
            (t @ (tag::STRUCTS | tag::CONST_STRUCTS | tag::STRUCT_REF | tag::STRUCT_MUT), id) if id <= 0xFFFF => {
                let flags = match t {
                    tag::STRUCTS => 0,
                    tag::CONST_STRUCTS => FFI_STRUCTS_CONST,
                    tag::STRUCT_REF => FFI_STRUCTS_ONE | FFI_STRUCTS_CONST,
                    _ => FFI_STRUCTS_ONE,
                };
                // A `mut S` writes back as the runtime's call does: a
                // lending field keeps its data.
                let st = sig.struct_layout(id)?;
                (CArg::Ptr(ffi_arg_structs(id, st.size, flags)), ptr)
            }
            (tag::PTR, _) => (CArg::Ptr(FFI_ARG_PTR), ptr),
            (tag::CALLBACK, aux) => (CArg::Callback(aux), ptr),
            (tag::STRUCT, id) => {
                let st = sig.struct_layout(id)?;
                let size = st.size.next_multiple_of(8);
                let lends = !st.fields.iter().all(|&(_, t)| c_plain_field(t));
                // Placed below, from the plan.
                (CArg::Struct { id, size, how: SPass::Ref, lends }, struct_type(id)?)
            }
            _ => return None,
        };
        params.push(p);
        c_params.push(c);
    }
    let mut c_tail = Vec::new();
    for &t in tail.unwrap_or_default() {
        let (p, c) = match common::decode_tag_operand(t) {
            // A `bool` is promoted to `int`.
            (tag::INT | tag::BOOL | tag::UINT64, _) => (CArg::Word(types::I64), Scalar::I64),
            // A sized integer too, sign or zero extended.
            (t @ (tag::INT8 | tag::INT16 | tag::INT32 | tag::UINT8 | tag::UINT16 | tag::UINT32), _) => {
                let (ty, signed) = sized_int(t);
                (CArg::Int(ty, signed), Scalar::I64)
            }
            // Windows x64 reads a variadic `double` from the integer
            // register of its position.
            // A C `float` is promoted to `double`, which the word already is.
            (tag::FLOAT | tag::FLOAT32, _) if abi == CAbi::Win64 => (CArg::Word(types::I64), Scalar::F64),
            (tag::FLOAT | tag::FLOAT32, _) => (CArg::Word(types::F64), Scalar::F64),
            (tag::STRING, _) => (CArg::Ptr(FFI_ARG_CSTR), Scalar::Ptr),
            (tag::CONST_BYTES, _) => (CArg::Ptr(FFI_ARG_CONST_BYTES), Scalar::Ptr),
            (tag::BYTES, _) => (CArg::Ptr(FFI_ARG_BYTES), Scalar::Ptr),
            (tag::PTR, _) => (CArg::Ptr(FFI_ARG_PTR), Scalar::Ptr),
            // A struct by value, placed below from the plan as a declared
            // one is (#3709).
            (tag::STRUCT, id) => {
                let st = sig.struct_layout(id)?;
                let size = st.size.next_multiple_of(8);
                let lends = !st.fields.iter().all(|&(_, t)| c_plain_field(t));
                params.push(CArg::Struct { id, size, how: SPass::Ref, lends });
                c_tail.push(struct_type(id)?);
                continue;
            }
            _ => return None,
        };
        params.push(p);
        c_tail.push(CType::Scalar(c));
    }
    let plan = common::c_abi::classify(c_abi, &c_params, tail.map(|_| c_tail.as_slice()), ret_c.as_ref()).ok()?;
    let ret = match ret {
        CRet::Struct { id, size, .. } => match &plan.ret {
            RetPlan::Direct(pieces) => {
                let (regs, offs, n) = piece_regs(pieces, abi)?;
                CRet::Struct { id, size, regs, offs, n }
            }
            // Through a hidden pointer (`rdi`, `rcx`, `x8`).
            RetPlan::Indirect { .. } => CRet::Struct { id, size, regs: [types::I64; 4], offs: [0; 4], n: 0 },
            RetPlan::Void => return None,
        },
        r => r,
    };
    let (ng, nf) = c_abi.arg_regs();
    let image = |plan: common::c_abi::CallPlan, params: Vec<CArg>, va: bool| Some(CCall { params, ret, va: None, image: Some(Image { plan, gprs: ng, fprs: nf, va, win64: abi == CAbi::Win64 }) });
    // Apple arm64 packs stack arguments at their own size, which a
    // Cranelift parameter (a whole word for a sized integer) does not.
    let on_stack = |a: &ArgPlan| match a {
        ArgPlan::Direct(pieces) => pieces.iter().any(|p| matches!(p.loc, Loc::Stack(_))),
        ArgPlan::Indirect { loc } => matches!(loc, Loc::Stack(_)),
    };
    if abi == (CAbi::Arm64 { apple: true }) && plan.args[..sig.params.len()].iter().any(on_stack) {
        return image(plan, params, false);
    }
    for (p, a) in params.iter_mut().zip(&plan.args) {
        let CArg::Struct { how, .. } = p else { continue };
        *how = match a {
            ArgPlan::Indirect { .. } => SPass::Ref,
            ArgPlan::Direct(pieces) => match piece_regs(pieces, abi) {
                Some((tys, offs, n)) => SPass::Regs(tys, offs, n),
                // x86-64 System V's memory class: the whole struct copied
                // onto the stack.
                None if abi == CAbi::SysV64 => SPass::Stack,
                // Windows x64: a struct of 1, 2, 4 or 8 bytes past the
                // fourth position, a word Cranelift puts on the stack.
                None if abi == CAbi::Win64 && pieces.len() == 1 => SPass::Regs([types::I64; 4], [0; 4], 1),
                // AArch64: a struct after the registers ran out (the next
                // register number set to 8), which Cranelift does not do.
                None => return image(plan, params, false),
            },
        };
    }
    let Some(_) = tail else {
        return Some(CCall { params, ret, va: None, image: None });
    };
    let va = match abi {
        // The C function's address takes an integer register of its own.
        CAbi::SysV64 if plan.gprs_used < ng => CVa::Thunk { pad: ng - plan.gprs_used - 1 },
        // Otherwise the last vector register it has left.
        CAbi::SysV64 if plan.fprs_used < nf => CVa::ThunkF { pad: nf - plan.fprs_used - 1 },
        // Otherwise the pinned register.
        CAbi::SysV64 => return image(plan, params, true),
        // Apple arm64: the registers the declared arguments leave are padded.
        CAbi::Arm64 { apple: true } => {
            let fixed = common::c_abi::classify(c_abi, &c_params, None, ret_c.as_ref()).ok()?;
            CVa::Stack { gpad: ng - fixed.gprs_used, fpad: nf - fixed.fprs_used }
        }
        CAbi::Arm64 { apple: false } | CAbi::Win64 => CVa::Plain,
        CAbi::Other => return None,
    };
    // Every tail argument in its own slot on Apple arm64, as the plan says.
    debug_assert!(!matches!(va, CVa::Stack { .. }) || plan.args[sig.params.len()..].iter().all(|a| matches!(a, ArgPlan::Direct(p) if p.iter().all(|p| matches!(p.loc, Loc::Stack(_))))));
    Some(CCall { params, ret, va: Some(va), image: None })
}

/// A host call native code runs in place (`Lower::lower_map_op`).
#[derive(Clone, Copy, Debug)]
enum MapOp {
    /// `hash_string`: the string's cached hash.
    StrHash,
    /// `map_len`.
    Len,
    /// `map_live`.
    Live,
    /// `map_probe` from the key's home (`after < 0`): the first live
    /// cell with the key's tag, for keys the probe cannot compare itself
    /// (an enum, a class), whose candidates the caller compares with `==`.
    Probe,
    /// `map_find` with keys compared as `key` says.
    Find { key: KeyCmp },
    /// `map_upsert`, likewise.
    Upsert { key: KeyCmp },
    /// `map_put`, keys likewise; `object` when the value word may name an
    /// object (counted as it is stored), `replace` when a found key's value
    /// is overwritten.
    Put { key: KeyCmp, object: bool, replace: bool },
}

/// How an in-place map probe compares a candidate key with the one it
/// looks for, by the constant `eq_mode` (`common::KEY_EQ_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyCmp {
    /// The words (`int`).
    Word,
    /// The same word, else the string contents.
    String,
    /// The same word, else the enum tags (an enum of unit variants).
    Tag,
}

/// Whether `vec_drain(a, from, to)` takes one element: `to` is `from + 1`.
fn drains_one(f: &MirFunc, args: &[ValueId]) -> bool {
    let &[_, from, to] = args else { return false };
    f.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(i, MirInst::Bin { dest, op: MirBinOp::Add, lhs, rhs, .. }
            if *dest == to && (*lhs == from && const_i64(f, *rhs) == Some(1) || *rhs == from && const_i64(f, *lhs) == Some(1)))
    })
}

/// The constant `v` holds, when a `Const` defines it.
fn const_i64(f: &MirFunc, v: ValueId) -> Option<i64> {
    f.blocks.iter().flat_map(|b| &b.insts).find_map(|i| match i {
        MirInst::Const { dest, c: MirConst::I64(k) } if *dest == v => Some(*k),
        _ => None,
    })
}

/// A `thread::Atomic` or `thread::SharedBuffer` host call that native code
/// runs in place on the lock object's cells ([`MUTEX_CELLS`]):
/// an element read or write with its kind a constant, or an atomic
/// operation on the one cell.
#[derive(Clone, Copy)]
enum CellsOp {
    Get(CellKind),
    Set(CellKind),
    Load,
    Store,
    Add,
    Swap,
    Cas,
}

/// How a `SharedBuffer` holds its elements, by `BufferElement::element_kind`:
/// a word (`int`, `float`), a packed byte, or a packed `float32`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CellKind {
    Word,
    Byte,
    Single,
}

fn cells_op(f: &MirFunc, native_id: u16, args: &[ValueId]) -> Option<CellsOp> {
    let kind = |at: usize| match args.get(at).and_then(|&k| const_i64(f, k))? {
        0 | 1 => Some(CellKind::Word),
        2 => Some(CellKind::Byte),
        3 => Some(CellKind::Single),
        _ => None,
    };
    match (native_id, args.len()) {
        (common::THREAD_BUFFER_GET_ID, 3) => kind(2).map(CellsOp::Get),
        (common::THREAD_BUFFER_SET_ID, 4) => kind(3).map(CellsOp::Set),
        (common::THREAD_ATOMIC_LOAD_ID, 1) => Some(CellsOp::Load),
        (common::THREAD_ATOMIC_STORE_ID, 2) => Some(CellsOp::Store),
        (common::THREAD_ATOMIC_ADD_ID, 2) => Some(CellsOp::Add),
        (common::THREAD_ATOMIC_SWAP_ID, 2) => Some(CellsOp::Swap),
        (common::THREAD_ATOMIC_CAS_ID, 3) => Some(CellsOp::Cas),
        _ => None,
    }
}

/// Which map table op host call `native_id(args)` is, when native code
/// runs it in place: a find or upsert only with its key mode a constant the
/// probe compares itself (word, string or tag).
fn map_op(f: &MirFunc, native_id: u16, args: &[ValueId]) -> Option<MapOp> {
    let mode = |at: usize| match args.get(at).and_then(|&m| const_i64(f, m)) {
        Some(common::KEY_EQ_WORD) => Some(KeyCmp::Word),
        Some(common::KEY_EQ_STRING) => Some(KeyCmp::String),
        Some(common::KEY_EQ_TAG) => Some(KeyCmp::Tag),
        _ => None,
    };
    match (native_id, args.len()) {
        (common::HASH_STRING_ID, 1) => Some(MapOp::StrHash),
        (common::MAP_LEN_ID, 1) => Some(MapOp::Len),
        (common::MAP_LIVE_ID, 2) => Some(MapOp::Live),
        (common::MAP_PROBE_ID, 3) => Some(MapOp::Probe),
        (common::MAP_FIND_ID, 5) => mode(4).map(|key| MapOp::Find { key }),
        (common::MAP_UPSERT_ID, 5) => mode(4).map(|key| MapOp::Upsert { key }),
        (common::MAP_PUT_ID, 7) => {
            let key = mode(4)?;
            let object = match const_i64(f, args[5])? {
                common::WORD_MODE_NUMBER => false,
                common::WORD_MODE_OBJECT => true,
                _ => return None,
            };
            let replace = match const_i64(f, args[6])? {
                0 => false,
                1 => true,
                _ => return None,
            };
            Some(MapOp::Put { key, object, replace })
        }
        _ => None,
    }
}

/// A `mem::raw` native native code makes in place ([`Lower::lower_raw_mem`])
/// with its arity. `copy` stays a runtime call (`memmove`).
fn raw_mem_op(native_id: u16, args: usize) -> bool {
    match native_id {
        common::MEM_LOAD8_ID | common::MEM_LOAD16_ID | common::MEM_LOAD32_ID | common::MEM_LOAD64_ID => args == 1,
        common::MEM_STORE8_ID | common::MEM_STORE16_ID | common::MEM_STORE32_ID | common::MEM_STORE64_ID | common::MEM_FETCH_ADD64_ID => args == 2,
        common::MEM_CAS64_ID => args == 3,
        common::MEM_HEAP_ID | common::MEM_SHARES_ID | common::MEM_CYCLIC_ID | common::MEM_COUNTERS_ID | common::MEM_BUMPS_ID => args == 0,
        common::MEM_COUNT_SHARED_ID => args == 2,
        common::MEM_RELEASE_LAST_ID => args == 1,
        _ => false,
    }
}

/// A `prelude::num` native ([`Lower::lower_num_op`]) with its arity.
fn num_op(native_id: u16, args: usize) -> bool {
    match native_id {
        common::NUM_SQRT_ID | common::NUM_WRAPPING_NEG_ID => args == 1,
        common::NUM_WRAPPING_ADD_ID | common::NUM_WRAPPING_SUB_ID | common::NUM_WRAPPING_MUL_ID | common::NUM_MUL_FITS_ID => args == 2,
        _ => false,
    }
}

fn cl_ty(t: MirTy) -> Type {
    if t == MirTy::F64 { types::F64 } else { types::I64 }
}

fn impl_signature(module: &impl Module, f: &MirFunc, tail: bool, steps: bool) -> Signature {
    if steps {
        // Its context and its record's words ([`steps`]).
        return entry_signature(module);
    }
    let mut sig = module.make_signature();
    if tail {
        sig.call_conv = CallConv::Tail;
    }
    // No context word: a coil body reads the context from the pinned
    // register, which its caller (another body, an entry or a pad) set.
    sig.params.extend(f.params.iter().map(|&p| AbiParam::new(cl_ty(ty_of(f, p)))));
    sig.returns.push(AbiParam::new(cl_ty(f.ret_ty.unwrap_or(MirTy::I64))));
    if let Some(h) = f.ret_hi_ty {
        sig.returns.push(AbiParam::new(cl_ty(h)));
    }
    for &t in &f.ret_more_tys {
        sig.returns.push(AbiParam::new(cl_ty(t)));
    }
    sig
}

fn entry_signature(module: &impl Module) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

fn declare(module: &mut impl Module, bodies: &[NativeBody], plan: &Plan) -> Result<Ids, String> {
    let compile = &plan.compile;
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut imp = HashMap::default();
    let mut entry = HashMap::default();
    let mut pad = HashMap::default();
    for &i in compile {
        let sig = impl_signature(module, &bodies[i].mir, plan.tail_conv.contains(&i), plan.steps.contains_key(&i));
        let id = module.declare_function(&format!("coil_impl_{i}"), Linkage::Local, &sig).map_err(e)?;
        imp.insert(i, id);
        let esig = entry_signature(module);
        // A state machine takes what an entry does.
        entry.insert(i, if plan.steps.contains_key(&i) { id } else { module.declare_function(&format!("coil_entry_{i}"), Linkage::Local, &esig).map_err(e)? });
        if bodies[i].mir.cleanup.is_some() {
            pad.insert(i, module.declare_function(&format!("coil_pad_{i}"), Linkage::Local, &esig).map_err(e)?);
        }
    }
    let mut f2 = module.make_signature();
    f2.params.push(AbiParam::new(types::F64));
    f2.params.push(AbiParam::new(types::F64));
    f2.returns.push(AbiParam::new(types::F64));
    let fmod = module.declare_function("coil_native_fmod", Linkage::Import, &f2).map_err(e)?;
    let powf = module.declare_function("coil_native_powf", Linkage::Import, &f2).map_err(e)?;
    let mut i3 = module.make_signature();
    i3.params.extend((0..3).map(|_| AbiParam::new(types::I64)));
    i3.returns.push(AbiParam::new(types::I64));
    let ipow = module.declare_function("coil_native_ipow", Linkage::Import, &i3).map_err(e)?;
    let words = |n: usize| {
        let mut sig = module.make_signature();
        sig.params.extend((0..n).map(|_| AbiParam::new(types::I64)));
        sig.returns.push(AbiParam::new(types::I64));
        sig
    };
    let (s5, s4, s3, s1, s2) = (words(5), words(4), words(3), words(1), words(2));
    let (s8, s7) = (words(8), words(7));
    let index = module.declare_function("coil_native_index", Linkage::Import, &s3).map_err(e)?;
    let len = module.declare_function("coil_native_len", Linkage::Import, &s1).map_err(e)?;
    let store_index = module.declare_function("coil_native_store_index", Linkage::Import, &s4).map_err(e)?;
    let set_field = module.declare_function("coil_native_set_field", Linkage::Import, &s4).map_err(e)?;
    let view = module.declare_function("coil_native_view", Linkage::Import, &s3).map_err(e)?;
    let lane_view = module.declare_function("coil_native_lane_view", Linkage::Import, &s4).map_err(e)?;
    let str_view = module.declare_function("coil_native_str_view", Linkage::Import, &s2).map_err(e)?;
    let map_str_eq = module.declare_function("coil_native_map_str_eq", Linkage::Import, &s2).map_err(e)?;
    let fn_entry = module.declare_function("coil_native_fn_entry", Linkage::Import, &s5).map_err(e)?;
    let value_call = module.declare_function("coil_value_call", Linkage::Local, &s5).map_err(e)?;
    let mut s5p = s5.clone();
    s5p.returns.push(AbiParam::new(types::I64));
    let value_call_pair = module.declare_function("coil_value_call_pair", Linkage::Local, &s5p).map_err(e)?;
    let fn_entry_pair = module.declare_function("coil_native_fn_entry_pair", Linkage::Import, &s5).map_err(e)?;
    let mut s1v = module.make_signature();
    s1v.params.push(AbiParam::new(types::I64));
    let cow = module.declare_function("coil_native_cow", Linkage::Import, &s3).map_err(e)?;
    let cow_field = module.declare_function("coil_native_cow_field", Linkage::Import, &s3).map_err(e)?;
    let cow_index = module.declare_function("coil_native_cow_index", Linkage::Import, &s3).map_err(e)?;
    let rc = module.declare_function("coil_native_rc", Linkage::Import, &s3).map_err(e)?;
    let rc_last = module.declare_function("coil_rc_last", Linkage::Local, &s2).map_err(e)?;
    let rc_tree = module.declare_function("coil_rc_tree", Linkage::Local, &s2).map_err(e)?;
    let quiet = |n: usize| {
        let mut sig = Signature::new(CallConv::PreserveAll);
        sig.params.extend((0..n).map(|_| AbiParam::new(types::I64)));
        sig
    };
    let quiet_index = module.declare_function("coil_quiet_index", Linkage::Local, &quiet(4)).map_err(e)?;
    let quiet_store_index = module.declare_function("coil_quiet_store_index", Linkage::Local, &quiet(4)).map_err(e)?;
    let rc_reuse = module.declare_function("coil_native_rc_reuse", Linkage::Import, &s3).map_err(e)?;
    let rc_take = module.declare_function("coil_native_rc_take", Linkage::Import, &s3).map_err(e)?;
    let offer_slot = module.declare_function("coil_native_offer_slot", Linkage::Import, &s2).map_err(e)?;
    let alloc = module.declare_function("coil_native_alloc", Linkage::Import, &s5).map_err(e)?;
    let array_push = module.declare_function("coil_native_array_push", Linkage::Import, &s3).map_err(e)?;
    let array_reserve = module.declare_function("coil_native_array_reserve", Linkage::Import, &s3).map_err(e)?;
    let lane_index = module.declare_function("coil_native_lane_index", Linkage::Import, &s3).map_err(e)?;
    let lane_store = module.declare_function("coil_native_lane_store", Linkage::Import, &s8).map_err(e)?;
    let lane_push = module.declare_function("coil_native_lane_push", Linkage::Import, &s7).map_err(e)?;
    let lanes_to_words = module.declare_function("coil_native_lanes_to_words", Linkage::Import, &s5).map_err(e)?;
    let lane_index_wide = module.declare_function("coil_native_lane_index_wide", Linkage::Import, &s5).map_err(e)?;
    let lane_store_wide = module.declare_function("coil_native_lane_store_wide", Linkage::Import, &s5).map_err(e)?;
    let lane_push_wide = module.declare_function("coil_native_lane_push_wide", Linkage::Import, &s4).map_err(e)?;
    let probe = module.declare_function("coil_native_probe", Linkage::Import, &s2).map_err(e)?;
    let free_early = module.declare_function("coil_native_free_early", Linkage::Import, &s3).map_err(e)?;
    let stringify = module.declare_function("coil_native_stringify", Linkage::Import, &s3).map_err(e)?;
    let eq = module.declare_function("coil_native_eq", Linkage::Import, &s3).map_err(e)?;
    let str_eq = module.declare_function("coil_native_str_eq", Linkage::Import, &s3).map_err(e)?;
    let string = module.declare_function("coil_native_string", Linkage::Import, &s2).map_err(e)?;
    let enum_tag = module.declare_function("coil_native_enum_tag", Linkage::Import, &s1).map_err(e)?;
    let mut s3v = module.make_signature();
    s3v.params.extend((0..3).map(|_| AbiParam::new(types::I64)));
    let unwind = module.declare_function("coil_native_unwind", Linkage::Import, &s3v).map_err(e)?;
    let print = module.declare_function("coil_native_print", Linkage::Import, &s2).map_err(e)?;
    let host = module.declare_function("coil_native_host", Linkage::Import, &s5).map_err(e)?;
    // The other host families of the runtime written in Coil.
    let mut host_families = HashMap::default();
    if !plan.rt_funcs.is_empty() {
        for (symbol, _, names) in common::RUNTIME_HOST_FAMILIES {
            let id = module.declare_function(symbol, Linkage::Import, &s5).map_err(e)?;
            host_families.extend(names.iter().filter_map(|n| Some((common::host_native_id(n)? as u16, id))));
        }
    }
    let ffi = module.declare_function("coil_native_ffi", Linkage::Import, &s5).map_err(e)?;
    let mut s9 = module.make_signature();
    s9.params.extend((0..9).map(|_| AbiParam::new(types::I64)));
    s9.returns.push(AbiParam::new(types::I64));
    let vector = module.declare_function("coil_native_vector", Linkage::Import, &s9).map_err(e)?;
    let call_value = module.declare_function("coil_native_call_value", Linkage::Import, &s5).map_err(e)?;
    let resume = module.declare_function("coil_native_resume", Linkage::Import, &s4).map_err(e)?;
    let coro_done = module.declare_function("coil_native_coro_done", Linkage::Import, &s2).map_err(e)?;
    let gen_yield = module.declare_function("coil_native_yield", Linkage::Import, &s2).map_err(e)?;
    let mut s4v = module.make_signature();
    s4v.params.extend((0..4).map(|_| AbiParam::new(types::I64)));
    let defer = module.declare_function("coil_native_defer", Linkage::Import, &s4v).map_err(e)?;
    let claim = module.declare_function("coil_native_claim", Linkage::Import, &s3).map_err(e)?;
    let mut s1v2 = module.make_signature();
    s1v2.params.push(AbiParam::new(types::I64));
    let collect = module.declare_function("coil_native_collect", Linkage::Import, &s1v2).map_err(e)?;
    let still = match plan.rt_funcs.is_empty() {
        true => None,
        false => {
            let still = module.declare_function("coil_native_still", Linkage::Import, &s1v2).map_err(e)?;
            Some((still, module.declare_data(RT_GLOBAL, Linkage::Local, true, false).map_err(e)?))
        }
    };
    let panic = module.declare_function("coil_native_panic", Linkage::Import, &s3).map_err(e)?;
    let ffi_arg = module.declare_function("coil_native_ffi_arg", Linkage::Import, &s4).map_err(e)?;
    let ffi_done = module.declare_function("coil_native_ffi_done", Linkage::Import, &s1v2).map_err(e)?;
    let ffi_str = module.declare_function("coil_native_ffi_str", Linkage::Import, &s2).map_err(e)?;
    let ffi_struct_in = module.declare_function("coil_native_ffi_struct_in", Linkage::Import, &s4).map_err(e)?;
    let ffi_struct_out = module.declare_function("coil_native_ffi_struct_out", Linkage::Import, &s3).map_err(e)?;
    // Its signature is each call's own (it jumps to the C function).
    let va_call = module.declare_function("coil_native_va_call", Linkage::Import, &module.make_signature()).map_err(e)?;
    let va_call_f = module.declare_function("coil_native_va_call_f", Linkage::Import, &module.make_signature()).map_err(e)?;
    let va_call_p = module.declare_function("coil_native_va_call_p", Linkage::Import, &module.make_signature()).map_err(e)?;
    let cb_fn = module.declare_function("coil_native_cb_fn", Linkage::Import, &s3).map_err(e)?;
    let cb = if plan.ffi_callbacks { Some(declare_callbacks(module, bodies, plan)?) } else { None };
    // Older x64 targets would need a shuffle libcall. Keep the Coil
    // expression there and for qword comparisons without SSE4.2.
    let flags = module.isa().isa_flags();
    let supports = |name| module.isa().name() != "x64" || flags.iter().any(|f| f.name == name && f.as_bool() == Some(true));
    Ok(Ids {
        byte_shuffle: supports("has_ssse3"),
        wide_compare: supports("has_sse42"),
        imp,
        entry,
        pad,
        defer,
        claim,
        fmod,
        powf,
        ipow,
        index,
        len,
        store_index,
        set_field,
        view,
        lane_view,
        str_view,
        map_str_eq,
        fn_entry,
        value_call,
        value_call_pair,
        value_bodies: value_bodies(bodies, plan),
        values: Default::default(),
        fn_entry_pair,
        cow,
        cow_field,
        cow_index,
        rc,
        rc_last,
        rc_tree,
        quiet_index,
        quiet_store_index,
        rc_reuse,
        rc_take,
        offer_slot,
        alloc,
        array_push,
        array_reserve,
        lane_index,
        lane_store,
        lane_push,
        lanes_to_words,
        lane_index_wide,
        lane_store_wide,
        lane_push_wide,
        probe,
        enum_tag,
        string,
        eq,
        str_eq,
        stringify,
        free_early,
        unwind,
        print,
        host,
        host_families,
        ffi,
        vector,
        call_value,
        resume,
        coro_done,
        gen_yield,
        collect,
        still,
        panic,
        ffi_arg,
        ffi_done,
        ffi_str,
        ffi_struct_in,
        ffi_struct_out,
        va_call,
        va_call_f,
        va_call_p,
        cb_fn,
        cb,
        runtime_ffi: Default::default(),
        rt_ids: Default::default(),
        rt_pending: Default::default(),
        rt_inline: Default::default(),
        // Helpers that return at most one word, switch no frame and call
        // none of the program's own code. Not frees, allocations, pushes
        // or counts: their "cold" paths run often enough that saving every
        // register each time costs more than the spills it saves.
        quietable: [
            len, str_view, cow, cow_field, cow_index, array_reserve, string, host,
            panic, index, store_index, set_field, view, stringify, eq, str_eq, collect, enum_tag, probe,
            free_early, rc_reuse, rc_take, offer_slot, map_str_eq,
        ]
        .into_iter()
        .collect(),
        quiet: Default::default(),
        lines: Default::default(),
        spills: Default::default(),
    })
}

/// [`CbIds`] for the direct extern calls and callbacks of `plan`'s bodies.
fn declare_callbacks(module: &mut impl Module, bodies: &[NativeBody], plan: &Plan) -> Result<CbIds, String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let abi = CAbi::of(module.isa());
    let mut shapes = HashSet::default();
    let mut callbacks = HashSet::default();
    let mut by_value = HashSet::default();
    for &i in &plan.compile {
        let f = &bodies[i].mir;
        let pcs = code_ptr_pcs(f, plan);
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            let MirInst::ExternCall { sig, args, .. } = inst else { continue };
            let Some(call) = direct_extern(sig, abi) else { continue };
            shapes.insert(c_shape(&call, sig.params.len()));
            for (k, p) in call.params.iter().enumerate() {
                let CArg::Callback(aux) = *p else { continue };
                match thunk_key(aux, args.get(3 + k).and_then(|a| pcs.get(a)).copied()) {
                    Some(key) => _ = callbacks.insert(key),
                    None => _ = by_value.insert(aux),
                }
            }
        }
    }
    let mut values = Vec::new();
    if !plan.rt_funcs.is_empty() && !by_value.is_empty() {
        let taken = value_functions(bodies, plan);
        for &aux in &by_value {
            // A function of no parameter takes the unit word.
            let Some(arity) = callback_c_types(aux).map(|(ps, _)| ps.len().max(1)) else { continue };
            values.extend(taken.iter().filter(|(_, n)| *n == arity).map(|&(pc, _)| (pc, aux)));
        }
        values.sort_unstable();
        callbacks.extend(&values);
    }
    let mut shapes: Vec<CShape> = shapes.into_iter().collect();
    shapes.sort_by_key(|(p, r)| (p.iter().map(|t| t.to_string()).collect::<Vec<_>>(), r.iter().map(|t| t.to_string()).collect::<Vec<_>>()));
    let mut callbacks: Vec<(u32, u32)> = callbacks.into_iter().collect();
    callbacks.sort_unstable();
    let mut calls = HashMap::default();
    for (k, shape) in shapes.into_iter().enumerate() {
        let sig = cb_call_signature(module, &shape);
        calls.insert(shape, module.declare_function(&format!("coil_cb_call_{k}"), Linkage::Local, &sig).map_err(e)?);
    }
    let mut thunks = HashMap::default();
    for (pc, aux) in callbacks {
        let Some(sig) = callback_signature(module, aux) else { continue };
        thunks.insert((pc, aux), module.declare_function(&format!("coil_cb_thunk_{pc}_{aux}"), Linkage::Local, &sig).map_err(e)?);
    }
    let words = |n: usize| {
        let mut sig = module.make_signature();
        sig.params.extend((0..n).map(|_| AbiParam::new(types::I64)));
        sig.returns.push(AbiParam::new(types::I64));
        sig
    };
    let (s1, s2, s4) = (words(1), words(2), words(4));
    Ok(CbIds {
        calls,
        thunks,
        values,
        enter: module.declare_function("coil_native_cb_enter", Linkage::Import, &s1).map_err(e)?,
        leave: module.declare_function("coil_native_cb_leave", Linkage::Import, &s2).map_err(e)?,
        callback: module.declare_function("coil_native_callback", Linkage::Import, &s4).map_err(e)?,
    })
}

/// The functions the program uses as values without anything captured: each
/// one's body id and parameter count.
fn value_functions(bodies: &[NativeBody], plan: &Plan) -> HashSet<(u32, usize)> {
    let count: HashMap<u32, usize> = plan.compile.iter().filter_map(|&i| Some((plan.pcs.get(&bodies[i].entry?).copied()?, bodies[i].mir.params.len()))).collect();
    plan.compile
        .iter()
        .flat_map(|&i| bodies[i].mir.blocks.iter().flat_map(|b| &b.insts))
        .filter_map(|i| match i {
            MirInst::CodePtr { target, .. }
            | MirInst::Alloc { kind: MirAllocKind::Fn { target, .. } | MirAllocKind::PolyFn { target }, .. } => plan.pcs.get(target).copied(),
            _ => None,
        })
        .filter_map(|pc| Some((pc, *count.get(&pc)?)))
        .collect()
}

/// A [`CbIds::calls`] trampoline's signature: the context, the C
/// function's address and its arguments, its results.
fn cb_call_signature(module: &impl Module, (params, rets): &CShape) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.params.extend(params.iter().copied());
    sig.returns.extend(rets.iter().map(|&t| AbiParam::new(t)));
    sig
}

/// A callback thunk's C signature.
fn callback_signature(module: &impl Module, aux: u32) -> Option<Signature> {
    let (params, ret) = callback_c_types(aux)?;
    let mut sig = Signature::new(module.isa().default_call_conv());
    sig.params.extend(params.iter().map(|&t| AbiParam::new(t)));
    sig.returns.extend(ret.map(AbiParam::new));
    Some(sig)
}

/// An `extern fn`'s C signature.
fn export_signature(module: &impl Module, sig: &common::ExportSig) -> Signature {
    use common::ExportType as E;
    let ty = |t: E| match t {
        E::Float => types::F64,
        E::Bool => types::I8,
        _ => types::I64,
    };
    let mut s = Signature::new(module.isa().default_call_conv());
    s.params.extend(sig.params.iter().map(|&t| AbiParam::new(ty(t))));
    match sig.ret {
        E::Void => {}
        // Written through a trailing `T *out`.
        E::Struct(_) => s.params.push(AbiParam::new(types::I64)),
        t => s.returns.push(AbiParam::new(ty(t))),
    }
    s
}

/// A C-convention entry's body for the body at `pc` (the function's own
/// signature): its arguments stored as words, then the `extra` words (an
/// export's struct layout ids), `callee(pc, aux, words, n)` with `n` the
/// argument count (`coil_native_callback` with the callback signature, or
/// `coil_native_export` with the [`common::ExportSig`] word), and the
/// result word returned as C's type.
fn thunk_body(b: &mut FunctionBuilder<'_>, callee: FuncRef, pc: u64, aux: u64, extra: &[u64]) {
    let ret = b.func.signature.returns.first().map(|p| p.value_type);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let params = b.block_params(blk).to_vec();
    let n = params.len();
    let slot = b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, ((n + extra.len()).max(1) * 8) as u32, 3));
    for (k, &p) in params.iter().enumerate() {
        let w = match b.func.dfg.value_type(p) {
            types::F64 => b.ins().bitcast(types::I64, MemFlagsData::new(), p),
            // A C `float`, widened exactly to the `float` coil takes.
            types::F32 => {
                let x = b.ins().fpromote(types::F64, p);
                b.ins().bitcast(types::I64, MemFlagsData::new(), x)
            }
            types::I8 => {
                let nz = b.ins().icmp_imm_u(IntCC::NotEqual, p, 0);
                b.ins().uextend(types::I64, nz)
            }
            _ => p,
        };
        b.ins().stack_store(types::I64, w, slot, (k * 8) as i32);
    }
    for (k, &w) in extra.iter().enumerate() {
        let w = b.ins().iconst(types::I64, w as i64);
        b.ins().stack_store(types::I64, w, slot, ((n + k) * 8) as i32);
    }
    let at = b.ins().stack_addr(types::I64, slot, 0);
    let pc = b.ins().iconst(types::I64, pc as i64);
    let aux = b.ins().iconst(types::I64, aux as i64);
    let n = b.ins().iconst(types::I64, n as i64);
    let call = b.ins().call(callee, &[pc, aux, at, n]);
    let w = b.inst_results(call)[0];
    match ret {
        None => {
            b.ins().return_(&[]);
        }
        Some(types::F64) => {
            let x = b.ins().bitcast(types::F64, MemFlagsData::new(), w);
            b.ins().return_(&[x]);
        }
        // The `float` result rounded to a C `float`.
        Some(types::F32) => {
            let x = b.ins().bitcast(types::F64, MemFlagsData::new(), w);
            let x = b.ins().fdemote(types::F32, x);
            b.ins().return_(&[x]);
        }
        Some(types::I8) => {
            let x = b.ins().ireduce(types::I8, w);
            b.ins().return_(&[x]);
        }
        Some(_) => {
            b.ins().return_(&[w]);
        }
    }
    b.seal_all_blocks();
}

/// Name of the strategy's allocation entry ([`define_strategy_entries`]).
pub const STRATEGY_ALLOC_SYMBOL: &str = "coil_strategy_alloc";

/// Define the strategy's entry points the runtime calls
/// (`docs/internals/memory-in-coil.md`, step 7b): `coil_strategy_alloc`,
/// the program's `alloc` hook ([`Plan::hooks`]) as a function of the C
/// convention, `(ctx, class, slot) -> addr` (no bytes counted, no type's
/// `drop` to check: the runtime does both), on `ctx` (a
/// context whose heap, counters and cursors are the allocating heap's): the
/// hook's body, which [`Lower`] emits as it does in place. The runtime's own
/// allocations take their young slots there, so the strategy's Coil code
/// is the one allocator of native code and of the runtime.
fn define_strategy_entries<M: Module>(module: &mut M, ids: &Ids, plan: &Plan) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let hook = &plan.hooks[ALLOC];
    if hook.params.len() != 4 {
        return Ok(());
    }
    let symbols = [STRATEGY_ALLOC_SYMBOL, "coil_strategy_stack", "coil_strategy_free_stack"]
        .into_iter().chain(common::SLAB_SYMBOLS);
    for (index, symbol) in symbols.enumerate() {
        let Some(hook) = (match index {
            0 => Some(hook),
            1 | 2 => plan.stack_hooks[index - 1].as_ref(),
            _ => plan.slab_hooks[index - 3].as_ref().filter(|h| h.params.len() == 2),
        }) else { continue };
        let fcfg = module.isa().frontend_config();
        let mut fbc = FunctionBuilderContext::new();
        let mut ctx = module.make_context();
        let mut sig = Signature::new(module.isa().default_call_conv());
        sig.params.extend((0..3).map(|_| AbiParam::new(types::I64)));
        sig.returns.push(AbiParam::new(types::I64));
        let entry = module.declare_function(symbol, Linkage::Export, &sig).map_err(e)?;
        ctx.func.signature = sig;
        {
            let mut sites = Vec::new();
            let mut lower = Lower::new(module, &mut ctx.func, &mut fbc, ids, plan, &mut sites, hook);
            let entry_block = lower.b.current_block().expect("entry block");
            let params = lower.b.block_params(entry_block).to_vec();
            // The hook reads its context from `ctx` itself: it calls no body,
            // so the pinned register stays the caller's.
            lower.ctx = params[0];
            lower.pinned = false;
            let r = match index {
                0 => {
                    // Heap::alloc counted the bytes and checked the type's drop.
                    let size = lower.b.ins().iconst(types::I64, 0);
                    let no_type = lower.b.ins().iconst(types::I64, -1);
                    let args = [(params[1], None), (params[2], None), (size, Some(0)), (no_type, Some(-1))];
                    lower.emit_hook_with(ALLOC, &args, None).expect("alloc returns its slot")
                }
                3.. => lower.emit_hook_body(hook, true, &[(params[1], None), (params[2], None)], None).expect("slab hook returns a word"),
                1 => lower.emit_hook_body(hook, true, &[(params[1], None)], None).expect("stack returns its mapping"),
                _ => {
                    lower.emit_hook_body(hook, false, &[(params[1], None), (params[2], None)], None);
                    lower.b.ins().iconst(types::I64, 0)
                }
            };
            lower.b.ins().return_(&[r]);
            // Nothing bails in a hook: the bail block only returns.
            lower.b.switch_to_block(lower.bail);
            let zero = lower.b.ins().iconst(types::I64, 0);
            lower.b.ins().return_(&[zero]);
            lower.b.seal_all_blocks();
            lower.b.finalize(fcfg);
        }
        module.define_function(entry, &mut ctx).map_err(|e| format!("cranelift strategy entry: {e:?}"))?;
        module.clear_context(&mut ctx);
    }
    Ok(())
}

/// A body of the runtime written in Coil (`coil_rt`), as [`define_runtime`]
/// compiles it.
struct RtFunc {
    name: String,
    label: Option<compiler::native_mir::Label>,
    /// The runtime entry it implements ([`common::RUNTIME_ENTRIES`]).
    symbol: Option<&'static str>,
    mir: MirFunc,
}

/// Whether a C function of signature tag `tag` returns a word: the runtime
/// written in Coil passes and takes only `int`s.
fn rt_c_word(tag: u32, what: &str) -> Result<bool, String> {
    match common::decode_tag_operand(tag).0 {
        common::tag::INT => Ok(true),
        common::tag::VOID => Ok(false),
        _ => Err(format!("{what}: the runtime written in Coil passes C functions `int`s only")),
    }
}

/// The body that body `of` of the runtime written in Coil calls for the C
/// allocator's `symbol` in a program that traces
/// ([`common::RUNTIME_TRACE_ALLOC`]), or in a library or one whose strategy
/// has byte hooks ([`common::RUNTIME_EMBED_ALLOC`]).
fn own_alloc(plan: &Plan, of: &str, symbol: &str) -> Option<&'static str> {
    // `mem::host`'s blocks are the program's.
    let own = ["coil_rt::clib_", "coil_rt::host_alloc_"].iter().any(|p| of.starts_with(p)) || common::RUNTIME_EMBED_ALLOC.iter().any(|(_, body)| *body == of);
    let table = match (plan.born_traced, plan.embed || plan.byte_hooks) {
        _ if own => return None,
        (true, _) => common::RUNTIME_TRACE_ALLOC,
        (false, true) => common::RUNTIME_EMBED_ALLOC,
        (false, false) => return None,
    };
    table.iter().find(|(s, _)| *s == symbol).map(|(_, body)| *body)
}

/// Define the runtime written in Coil ([`Plan::rt_funcs`]):
/// each `coil_rt` body as a plain C function, compiled in place as
/// a hook is ([`Lower::emit_hook_body`]). An entry's under its C symbol, in
/// place of the function the backend declared, with the
/// call's arguments (the context first) as its parameters; any other as
/// `coil_rt_fn_N`, taking and returning words. They call each other and C
/// functions directly. All stay local to the object.
fn define_runtime<M: Module>(module: &mut M, ids: &Ids, plan: &Plan, isa: &dyn cranelift_codegen::isa::TargetIsa) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut funcs = Vec::with_capacity(plan.rt_funcs.len());
    for (k, f) in plan.rt_funcs.iter().enumerate() {
        // Native code that makes no call back names no callback entry.
        let named = |symbol: &&str| module.get_name(symbol).is_some() || !common::RUNTIME_CALLBACK_ENTRIES.iter().any(|(s, _)| s == symbol);
        let (name, sig) = match f.symbol.filter(named) {
            Some(symbol) => {
                let Some(cranelift_module::FuncOrDataId::Func(id)) = module.get_name(symbol) else {
                    return Err(format!("runtime entry `{symbol}` is not one native code calls"));
                };
                let sig = module.declarations().get_function_decl(id).signature.clone();
                if sig.params.len() != f.mir.params.len() {
                    return Err(format!("runtime entry `{symbol}` takes {} words, its body `{}` {}", sig.params.len(), f.name, f.mir.params.len()));
                }
                (symbol.to_string(), sig)
            }
            None => {
                let mut sig = module.make_signature();
                sig.params.extend(f.mir.params.iter().map(|_| AbiParam::new(types::I64)));
                sig.returns.push(AbiParam::new(types::I64));
                (format!("coil_rt_fn_{k}"), sig)
            }
        };
        let id = module.declare_function(&name, Linkage::Local, &sig).map_err(e)?;
        ids.rt_ids.borrow_mut().insert(f.name.clone(), id);
        funcs.push((id, !sig.returns.is_empty()));
    }
    let by_label: HashMap<compiler::native_mir::Label, (FuncId, bool)> =
        plan.rt_funcs.iter().zip(&funcs).filter_map(|(f, &id)| Some((f.label?, id))).collect();
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut global = None;
    // Each body is lowered before any is compiled: a body takes the small
    // ones it calls in place, as program code does. Compiled on threads.
    let mut lowered = Vec::with_capacity(funcs.len());
    for (k, (f, &(id, ret))) in plan.rt_funcs.iter().zip(&funcs).enumerate() {
        let mut ctx = module.make_context();
        ctx.func.signature = module.declarations().get_function_decl(id).signature.clone();
        let mut rt_calls = HashMap::default();
        let mut c_calls = HashMap::default();
        let mut rt_indirect = HashMap::default();
        let mut rt_data = HashMap::default();
        for inst in f.mir.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                MirInst::Call { target, .. } => {
                    let &(callee, word) = by_label.get(target).ok_or_else(|| format!("`{}` calls a function outside the runtime written in Coil", f.name))?;
                    rt_calls.insert(*target, (module.declare_func_in_func(callee, &mut ctx.func), word));
                }
                MirInst::ExternCall { sig, args, .. } if sig.symbol.starts_with(RT_INDIRECT) && !rt_indirect.contains_key(&sig.symbol) => {
                    // `coil_rt_call<N>(f, words...)`: a call of the native
                    // function `f` on the words, returning one.
                    if args.len() != 3 + sig.params.len() || sig.params.is_empty() || !rt_c_word(sig.ret, &sig.symbol)? {
                        return Err(format!("`{}`: a call through a pointer takes the pointer, then words, and returns a word", sig.symbol));
                    }
                    let mut c = module.make_signature();
                    c.params.extend((1..sig.params.len()).map(|_| AbiParam::new(types::I64)));
                    c.returns.push(AbiParam::new(types::I64));
                    rt_indirect.insert(sig.symbol.clone(), ctx.func.import_signature(c));
                }
                MirInst::ExternCall { sig, .. } if sig.symbol.starts_with(RT_INDIRECT) => {}
                MirInst::ExternCall { sig, .. } if sig.symbol == RT_GLOBAL => {
                    let id = module.declare_data(RT_GLOBAL, Linkage::Local, true, false).map_err(e)?;
                    global = Some(id);
                    rt_data.insert(sig.symbol.clone(), module.declare_data_in_func(id, &mut ctx.func));
                }
                MirInst::ExternCall { sig, .. } if let Some(&(_, data, linkage, writable)) = RT_DATA.iter().find(|(s, ..)| *s == sig.symbol) => {
                    let id = module.declare_data(data, linkage, writable, false).map_err(e)?;
                    rt_data.insert(sig.symbol.clone(), module.declare_data_in_func(id, &mut ctx.func));
                }
                MirInst::ExternCall { sig, .. } if let Some(name) = sig.symbol.strip_prefix(RT_CODE) => {
                    let id = ids.rt_ids.borrow().get(&format!("coil_rt::{name}")).copied();
                    let id = id.ok_or_else(|| format!("`{}`: the runtime written in Coil has no `{name}`", sig.symbol))?;
                    c_calls.insert(sig.symbol.clone(), (module.declare_func_in_func(id, &mut ctx.func), true));
                }
                MirInst::ExternCall { sig, args, .. } if rt_builtin(&sig.symbol) => {
                    let &(_, n) = RT_OPS.iter().find(|(s, _)| *s == sig.symbol).expect("a runtime op");
                    if args.len() != 3 + n || sig.params.len() != n || !rt_c_word(sig.ret, &sig.symbol)? {
                        return Err(format!("`{}` takes {n} word(s) and returns a word", sig.symbol));
                    }
                    if let Some(c) = rt_libm(&sig.symbol)
                        && !c_calls.contains_key(c)
                    {
                        let mut d = module.make_signature();
                        d.params.extend((0..n).map(|_| AbiParam::new(types::F64)));
                        d.returns.push(AbiParam::new(types::F64));
                        let callee = module.declare_function(c, Linkage::Import, &d).map_err(e)?;
                        c_calls.insert(c.to_string(), (module.declare_func_in_func(callee, &mut ctx.func), true));
                    }
                }
                // A library's bytes come from its host, once that says so,
                // and the tracing collector looks at the runtime's blocks.
                MirInst::ExternCall { sig, .. } if let Some(body) = own_alloc(plan, &f.name, &sig.symbol) => {
                    let id = ids.rt_ids.borrow().get(body).copied().ok_or_else(|| format!("the runtime written in Coil has no `{body}`"))?;
                    let word = rt_c_word(sig.ret, &sig.symbol)?;
                    c_calls.insert(sig.symbol.clone(), (module.declare_func_in_func(id, &mut ctx.func), word));
                }
                MirInst::ExternCall { sig, args, .. } if !c_calls.contains_key(&sig.symbol) => {
                    let word = rt_c_word(sig.ret, &sig.symbol)?;
                    let mut c = module.make_signature();
                    for &p in &sig.params {
                        rt_c_word(p, &sig.symbol)?;
                        c.params.push(AbiParam::new(types::I64));
                    }
                    // Its library handle, id and address come first.
                    if args.len() != 3 + sig.params.len() || sig.variadic.is_some() {
                        return Err(format!("`{}`: the runtime written in Coil calls C functions of fixed arity only", sig.symbol));
                    }
                    if word {
                        c.returns.push(AbiParam::new(types::I64));
                    }
                    let callee = module.declare_function(&sig.symbol, Linkage::Import, &c).map_err(e)?;
                    c_calls.insert(sig.symbol.clone(), (module.declare_func_in_func(callee, &mut ctx.func), word));
                }
                _ => {}
            }
        }
        {
            let mut sites = Vec::new();
            let mut lower = Lower::new(module, &mut ctx.func, &mut fbc, ids, plan, &mut sites, &f.mir);
            lower.rt_calls = rt_calls;
            lower.c_calls = c_calls;
            lower.rt_indirect = rt_indirect;
            lower.rt_data = rt_data;
            let entry_block = lower.b.current_block().expect("entry block");
            let params = lower.b.block_params(entry_block).to_vec();
            // An entry is called with the context as an argument; the
            // runtime's own functions name no context.
            // A double the entry takes or returns is a word's bits in the
            // body.
            let params: Vec<_> = params
                .into_iter()
                .map(|p| match lower.b.func.dfg.value_type(p) {
                    types::F64 => lower.b.ins().bitcast(types::I64, MemFlagsData::new(), p),
                    _ => p,
                })
                .collect();
            let float_ret = lower.b.func.signature.returns.first().is_some_and(|r| r.value_type == types::F64);
            lower.ctx = params.first().copied().unwrap_or_else(|| lower.b.ins().iconst(types::I64, 0));
            lower.pinned = false;
            let args: Vec<_> = params.iter().map(|&p| (p, None)).collect();
            match lower.emit_hook_body(&f.mir, ret, &args, None) {
                Some(r) if ret && float_ret => {
                    let r = lower.b.ins().bitcast(types::F64, MemFlagsData::new(), r);
                    lower.b.ins().return_(&[r])
                }
                Some(r) if ret => lower.b.ins().return_(&[r]),
                _ if ret => return Err(format!("runtime function `{}` returns no word", f.name)),
                _ => lower.b.ins().return_(&[]),
            };
            // Nothing bails in the runtime: the bail block only returns.
            lower.b.switch_to_block(lower.bail);
            if ret && float_ret {
                let zero = lower.b.ins().f64const(0.0);
                lower.b.ins().return_(&[zero]);
            } else if ret {
                let zero = lower.b.ins().iconst(types::I64, 0);
                lower.b.ins().return_(&[zero]);
            } else {
                lower.b.ins().return_(&[]);
            }
            lower.b.seal_all_blocks();
            lower.b.finalize(fcfg);
        }
        if plan.rt_inline && rt_may_inline(&f.mir) {
            let body = RtBody { func: ctx.func.clone(), inline: Default::default(), callee: Default::default() };
            Arc::get_mut(&mut ids.rt_inline.borrow_mut()).expect("no function took them yet").insert(id, body);
        }
        lowered.push((id, k, std::mem::replace(&mut ctx.func, cranelift_codegen::ir::Function::new())));
    }
    // Each takes the small bodies in place on the thread that compiles it.
    let inline = plan.rt_inline.then(|| (ids.rt_inline.borrow().clone(), RT_INLINE_GROWTH / 4));
    let ((), done) = compile_while(isa, compile_threads(lowered.len()), plan.func_cache.as_deref().map(|cache| Kept { cache, named: None }), |submit| {
        for (id, k, func) in lowered {
            let mut ctx = cranelift_codegen::Context::for_function(func);
            if inline.is_none() {
                drop_unused_slots(&mut ctx.func);
            }
            let mut job = Job::take(id, k, "", &mut ctx);
            job.plain = true;
            job.inline = inline.clone();
            match plan.defer_rt {
                true => ids.rt_pending.borrow_mut().push(job),
                false => submit(job),
            }
        }
    });
    for done in done {
        let func = done.map_err(|(k, why)| format!("runtime function `{}`: {why}", plan.rt_funcs[k].name))?;
        module.define_function_bytes(func.id, func.align, &func.bytes, &func.relocs).map_err(|e| format!("cranelift: {e:?}"))?;
    }
    if let Some(global) = global {
        let mut data = cranelift_module::DataDescription::new();
        data.define_zeroinit(RT_GLOBAL_BYTES);
        data.set_align(16);
        module.define_data(global, &data).map_err(e)?;
    }
    if plan.rt_funcs.is_empty() {
        return Ok(());
    }
    define_fibers(module, plan.probes, plan.cow_sites.is_some(), plan.stops.is_some())
}

/// The most CLIF instructions of a runtime body a call takes in place
/// ([`inline_runtime_calls`]), once optimized: a fast path and the call of
/// its slow one, not much more than the call's own moves, frame and
/// register saves.
const RT_INLINE_INSTS: usize = 48;

/// The most of a runtime body that calls nothing (`coil_native_view`). One
/// that calls out is kept smaller: in place, its call would have the caller
/// save registers on every way, which a slow case moved to a body of its
/// own (`free_slot_noted`) is there to spare.
const RT_INLINE_LEAF_INSTS: usize = 72;

/// The most instructions inlining adds to one program function (a quarter
/// of it to one of the runtime's).
const RT_INLINE_GROWTH: usize = 2048;

/// The runtime's bodies a call may take in place ([`rt_may_inline`]).
type RtBodies = HashMap<FuncId, RtBody>;

/// One of [`RtBodies`].
struct RtBody {
    /// As lowered.
    func: cranelift_codegen::ir::Function,
    /// [`rt_inline_body`] of it, once a call asks.
    inline: std::sync::OnceLock<Option<cranelift_codegen::ir::Function>>,
    /// What it is, once a function that names it asks
    /// ([`func_cache::runtime_key`]).
    callee: std::sync::OnceLock<func_cache::Callee>,
}

/// Whether a call may take runtime body `mir` in place, as far as its MIR
/// tells: not a large body, nor one that saves registers or switches
/// stacks (`coil_rt_save`, `coil_rt_fiber_*`), which an inlined copy would
/// do for its caller.
fn rt_may_inline(mir: &MirFunc) -> bool {
    let stacks = |sym: &str| sym == "coil_rt_save" || sym.starts_with("coil_rt_fiber_");
    // A body that asks the C library for memory (a list that grows) is a
    // slow path: the allocation outweighs the call, and in place its call
    // would have the caller save registers on every way.
    let allocates = |sym: &str| matches!(sym, "malloc" | "calloc" | "realloc");
    if mir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MirInst::ExternCall { sig, .. } if stacks(&sig.symbol) || allocates(&sig.symbol))) {
        return false;
    }
    let ops: usize = mir.blocks.iter().map(|b| b.insts.len() + 1).sum();
    ops <= 2 * RT_INLINE_LEAF_INSTS
}

/// Runtime body `func` ([`rt_may_inline`]) optimized as a call takes it in
/// place ([`inline_runtime_calls`]), or `None` when a call keeps it: too
/// large yet, a loop, or one that reads the frame or stack pointer.
fn rt_inline_body(isa: &dyn cranelift_codegen::isa::TargetIsa, func: &cranelift_codegen::ir::Function) -> Option<cranelift_codegen::ir::Function> {
    use cranelift_codegen::ir::Opcode;
    let mut ctx = cranelift_codegen::Context::for_function(func.clone());
    ctx.optimize(isa, &mut Default::default()).ok()?;
    let func = ctx.func;
    let insts: Vec<_> = func.layout.blocks().flat_map(|b| func.layout.block_insts(b)).collect();
    let calls = insts.iter().any(|&i| func.dfg.insts[i].opcode().is_call());
    if insts.len() > if calls { RT_INLINE_INSTS } else { RT_INLINE_LEAF_INSTS } {
        return None;
    }
    let frame = |op: Opcode| {
        matches!(op, Opcode::GetFramePointer | Opcode::GetStackPointer | Opcode::GetReturnAddress | Opcode::SetPinnedReg | Opcode::StackSwitch | Opcode::ReturnCall | Opcode::ReturnCallIndirect)
    };
    if insts.iter().any(|&i| frame(func.dfg.insts[i].opcode())) {
        return None;
    }
    // A loop stays a call: its body runs many times for one call's cost.
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&func);
    let domtree = cranelift_codegen::dominator_tree::DominatorTree::with_function(&func, &cfg);
    let mut loops = cranelift_codegen::loop_analysis::LoopAnalysis::new();
    loops.compute(&func, &cfg, &domtree);
    if loops.loops().next().is_some() {
        return None;
    }
    let mut func = func;
    drop_unused_slots(&mut func);
    Some(func)
}

/// Lowering makes a scratch slot for every body; one no instruction names
/// would only take room in its frame, and in each caller's it is inlined
/// into.
fn drop_unused_slots(func: &mut cranelift_codegen::ir::Function) {
    let used: HashSet<_> = func.layout.blocks().flat_map(|b| func.layout.block_insts(b)).filter_map(|i| func.dfg.insts[i].stack_slot()).collect();
    for (ss, data) in func.sized_stack_slots.iter_mut() {
        if !used.contains(&ss) {
            data.size = 0;
        }
    }
}

/// Take each call of `ctx.func` (a program's function, or the runtime's
/// own `own`) to a small runtime body ([`rt_inline_body`]) in place,
/// outside cold blocks, so Cranelift's optimizations see through it, until
/// `budget` instructions are added: on the runtime written in Coil, the
/// runtime's bodies and the program's are compiled into one object
/// (docs/internals/coil-runtime-aot.md, "Runtime bodies in place").
fn inline_runtime_calls(isa: &dyn cranelift_codegen::isa::TargetIsa, ctx: &mut cranelift_codegen::Context, ids: &Ids, own: Option<FuncId>, budget: usize) -> Result<(), String> {
    inline_bodies(isa, ctx, &ids.rt_inline.borrow(), own, budget)
}

/// [`inline_runtime_calls`] with the runtime's small bodies `bodies`.
fn inline_bodies(isa: &dyn cranelift_codegen::isa::TargetIsa, ctx: &mut cranelift_codegen::Context, bodies: &RtBodies, own: Option<FuncId>, budget: usize) -> Result<(), String> {
    use cranelift_codegen::inline::{Inline, InlineCommand};
    use cranelift_codegen::ir::{ExternalName, Function, Inst, Opcode, Value};
    struct Inliner<'a> {
        isa: &'a dyn cranelift_codegen::isa::TargetIsa,
        bodies: &'a RtBodies,
        own: Option<FuncId>,
        budget: usize,
    }
    impl Inline for Inliner<'_> {
        fn inline(&mut self, caller: &Function, inst: Inst, opcode: Opcode, callee: cranelift_codegen::ir::FuncRef, _: &[Value]) -> InlineCommand<'_> {
            let block = caller.layout.inst_block(inst);
            if opcode != Opcode::Call || block.is_none_or(|b| caller.layout.is_cold(b)) {
                return InlineCommand::KeepCall;
            }
            let ExternalName::User(n) = &caller.dfg.ext_funcs[callee].name else { return InlineCommand::KeepCall };
            let name = &caller.params.user_named_funcs()[*n];
            if name.namespace != 0 {
                return InlineCommand::KeepCall;
            }
            let id = FuncId::from_u32(name.index);
            let Some(body) = self.bodies.get(&id).filter(|_| self.own != Some(id)) else { return InlineCommand::KeepCall };
            let Some(body) = body.inline.get_or_init(|| rt_inline_body(self.isa, &body.func)) else { return InlineCommand::KeepCall };
            let size = body.dfg.num_insts();
            if size > self.budget {
                return InlineCommand::KeepCall;
            }
            self.budget -= size;
            // Its own small calls go in place too, while the budget lasts.
            InlineCommand::Inline { callee: std::borrow::Cow::Borrowed(body), visit_callee: true }
        }
    }
    if bodies.is_empty() {
        return Ok(());
    }
    ctx.inline(Inliner { isa, bodies, own, budget }).map_err(|e| format!("cranelift: inlining the runtime: {e:?}"))?;
    Ok(())
}

/// The two functions generators switch stacks with on the runtime written
/// in Coil, as machine code (`coil_rt_fiber_start`, `coil_rt_fiber_switch`
/// in `compiler/src/prelude/rt.coil`), for the targets the runtime runs
/// on. A fiber record's first words are the resumer's stack pointer, the
/// fiber's, the word the body returned and its done flag.
///
/// `coil_rt_fiber_start(rec, top, code, ctx, words)` saves the
/// callee-saved registers, keeps the stack pointer in `rec[0]`, moves to
/// the stack at `top` and calls `code(ctx, words)`; once that returns it
/// stores the result in `rec[2]`, sets `rec[3]` and goes back to the stack
/// in `rec[0]`, as from a switch. `coil_rt_fiber_switch(slot, sp)` saves
/// the registers, keeps the stack pointer in `*slot`, and goes on with the
/// stack at `sp`. `coil_rt_save(at)` leaves the stack pointer and the
/// callee-saved registers at `at`, for the tracing collector.
///
/// `cow`: it counts its copies ([`COW_COUNTS`]).
/// `stops`: a debugger stops it ([`stops::DEBUG_HOOK`]).
/// `probes`: the program has coverage probes (`coil test --coverage`), so
/// `coil_native_probe` counts ([`define_probe`]).
fn define_fibers<M: Module>(module: &mut M, probes: bool, cow: bool, stops: bool) -> Result<(), String> {
    let windows = module.isa().triple().operating_system == target_lexicon::OperatingSystem::Windows;
    let (start, switch, save): (&[u8], &[u8], &[u8]) = match module.isa().triple().architecture {
        target_lexicon::Architecture::X86_64 if windows => (&FIBER_START_WIN64, &FIBER_SWITCH_WIN64, &SAVE_WIN64),
        target_lexicon::Architecture::X86_64 => (&FIBER_START_X64, &FIBER_SWITCH_X64, &SAVE_X64),
        target_lexicon::Architecture::Aarch64(_) => (&FIBER_START_A64, &FIBER_SWITCH_A64, &SAVE_A64),
        _ => return Ok(()),
    };
    let e = |e: cranelift_module::ModuleError| e.to_string();
    for (name, params, bytes) in [("coil_rt_fiber_start", 5, start), ("coil_rt_fiber_switch", 2, switch), ("coil_rt_save", 1, save)] {
        let mut sig = module.make_signature();
        sig.params.extend((0..params).map(|_| AbiParam::new(types::I64)));
        let id = module.declare_function(name, Linkage::Local, &sig).map_err(e)?;
        module.define_function_bytes(id, 16, bytes, &[]).map_err(e)?;
    }
    // Variadic calls on x86-64 System V (`coil_native_va_call`
    // and its kin): the C function's address from `r9`, `xmm7` or `r15` to
    // `r11`, eight vector registers in use (`mov al, 8`), `jmp r11`. Nothing
    // calls them elsewhere, nor `coil_native_probe` in an ordinary build, but
    // lld refuses a COFF object that names a symbol nothing defines, used or
    // not: a trap stands in (`ud2`, `brk #1`).
    let x64 = matches!(module.isa().triple().architecture, target_lexicon::Architecture::X86_64);
    let trap: &[u8] = if x64 { &[0x0f, 0x0b] } else { &[0x20, 0x00, 0x20, 0xd4] };
    let sysv = x64 && !windows;
    for (name, bytes) in [
        ("coil_native_va_call", &[0x4d, 0x89, 0xcb, 0xb0, 0x08, 0x41, 0xff, 0xe3][..]),
        ("coil_native_va_call_f", &[0x66, 0x49, 0x0f, 0x7e, 0xfb, 0xb0, 0x08, 0x41, 0xff, 0xe3]),
        ("coil_native_va_call_p", &[0x4d, 0x89, 0xfb, 0xb0, 0x08, 0x41, 0xff, 0xe3]),
    ] {
        let sig = module.make_signature();
        let id = module.declare_function(name, Linkage::Local, &sig).map_err(e)?;
        module.define_function_bytes(id, 16, if sysv { bytes } else { trap }, &[]).map_err(e)?;
    }
    let mut sig = module.make_signature();
    sig.params.extend([AbiParam::new(types::I64); 2]);
    sig.returns.push(AbiParam::new(types::I64));
    let id = module.declare_function("coil_native_probe", Linkage::Local, &sig).map_err(e)?;
    for name in [cow.then_some(COW_COUNTS), stops.then_some(stops::DEBUG_HOOK)].into_iter().flatten() {
        let mut word = cranelift_module::DataDescription::new();
        word.define_zeroinit(8);
        word.set_align(8);
        let data = module.declare_data(name, Linkage::Export, true, false).map_err(e)?;
        module.define_data(data, &word).map_err(e)?;
    }
    match probes {
        true => define_probe(module, id, sig),
        false => module.define_function_bytes(id, 16, trap, &[]).map_err(e),
    }
}

/// `coil_native_probe(ctx, id)`: one more hit in the `u32` of probe `id`, in
/// the table the word [`PROBES`] points at (0: nobody counts).
fn define_probe<M: Module>(module: &mut M, id: FuncId, sig: cranelift_codegen::ir::Signature) -> Result<(), String> {
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let mut word = cranelift_module::DataDescription::new();
    word.define_zeroinit(8);
    word.set_align(8);
    let data = module.declare_data(PROBES, Linkage::Export, true, false).map_err(e)?;
    module.define_data(data, &word).map_err(e)?;
    let frontend = module.target_config();
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let word = module.declare_data_in_func(data, &mut ctx.func);
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let [entry, count, done] = [b.create_block(), b.create_block(), b.create_block()];
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let probe = b.block_params(entry)[1];
    let at = b.ins().symbol_value(types::I64, word);
    let table = b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
    b.ins().brif(table, count, &[], done, &[]);
    b.switch_to_block(count);
    let offset = b.ins().ishl_imm_u(probe, 2);
    let cell = b.ins().iadd(table, offset);
    let one = b.ins().iconst(types::I32, 1);
    // Threads and tasks of the case count too.
    b.ins().atomic_rmw(types::I32, MemFlagsData::trusted(), AtomicRmwOp::Add, cell, one);
    b.ins().jump(done, &[]);
    b.switch_to_block(done);
    let zero = b.ins().iconst(types::I64, 0);
    b.ins().return_(&[zero]);
    b.seal_all_blocks();
    b.finalize(frontend);
    module.define_function(id, &mut ctx).map_err(|e| format!("cranelift: {e:?}"))
}

// Assembled from (x86-64, System V):
//   start:  push rbp, rbx, r12-r15; mov [rdi], rsp; mov rsp, rsi;
//           push rdi; sub rsp, 8; xor ebp, ebp; mov rdi, rcx;
//           mov rsi, r8; call rdx; add rsp, 8; pop rdi;
//           mov [rdi+16], rax; mov qword [rdi+24], 1; mov rsp, [rdi];
//           pop r15-r12, rbx, rbp; ret
//   switch: push rbp, rbx, r12-r15; mov [rdi], rsp; mov rsp, rsi;
//           pop r15-r12, rbx, rbp; ret
// and (x86-64, Windows; the thread's block at `gs` has the stack's base,
// limit and lowest address, by which the system grows it; a stack made by
// `stack_new` in `rt.coil` keeps the last two in its top words):
//   save:    push rbp, rbx, rdi, rsi, r12-r15; sub rsp, 160;
//            movups xmm6-xmm15 to [rsp]; push gs:[8], gs:[0x10],
//            gs:[0x1478]; mov [rcx], rsp
//   restore: the same back; ret
//   start:   mov r10, [rsp+40]; save; gs:[0x10] = [rdx-8];
//            gs:[0x1478] = [rdx-16]; gs:[8] = rdx; lea rsp, [rdx-16];
//            push rcx, rdx; sub rsp, 32; xor ebp, ebp; mov rcx, r9;
//            mov rdx, r10; call r8; add rsp, 32; pop rdx, rcx;
//            [rdx-8] = gs:[0x10]; mov [rcx+16], rax;
//            mov qword [rcx+24], 1; mov rsp, [rcx]; restore
//   switch:  save; mov rsp, rdx; restore
// and (AArch64, AAPCS64; x18 is left alone):
//   save:    sub sp, sp, #160; stp x19..x30 and d8..d15 to [sp]
//   restore: ldp them back; add sp, sp, #160; ret
//   start:  save; mov x9, sp; str x9, [x0]; mov sp, x1;
//           str x0, [sp, #-16]!; mov x29, xzr; mov x0, x3; mov x1, x4;
//           blr x2; ldr x9, [sp], #16; str x0, [x9, #16];
//           mov x10, #1; str x10, [x9, #24]; ldr x10, [x9];
//           mov sp, x10; restore
//   switch: save; mov x9, sp; str x9, [x0]; mov sp, x1; restore
// and `save`, the stack pointer first:
//   x86-64:  mov [rdi], rsp, then rbx, rbp, r12-r15; ret
//   Windows: mov [rcx], rsp, then rbx, rbp, r12-r15, rsi, rdi; ret
//   AArch64: mov x9, sp; str x9, [x0]; stp x19..x30 to [x0, #8]; ret
const SAVE_X64: [u8; 28] = [
    0x48, 0x89, 0x27, 0x48, 0x89, 0x5f, 0x08, 0x48, 0x89, 0x6f, 0x10, 0x4c, 0x89, 0x67, 0x18, 0x4c, 0x89, 0x6f, 0x20, 0x4c,
    0x89, 0x77, 0x28, 0x4c, 0x89, 0x7f, 0x30, 0xc3,
];
const SAVE_WIN64: [u8; 36] = [
    0x48, 0x89, 0x21, 0x48, 0x89, 0x59, 0x08, 0x48, 0x89, 0x69, 0x10, 0x4c, 0x89, 0x61, 0x18, 0x4c, 0x89, 0x69, 0x20, 0x4c,
    0x89, 0x71, 0x28, 0x4c, 0x89, 0x79, 0x30, 0x48, 0x89, 0x71, 0x38, 0x48, 0x89, 0x79, 0x40, 0xc3,
];
const SAVE_A64: [u8; 36] = [
    0xe9, 0x03, 0x00, 0x91, 0x09, 0x00, 0x00, 0xf9, 0x13, 0xd0, 0x00, 0xa9, 0x15, 0xd8, 0x01, 0xa9, 0x17, 0xe0, 0x02, 0xa9,
    0x19, 0xe8, 0x03, 0xa9, 0x1b, 0xf0, 0x04, 0xa9, 0x1d, 0xf8, 0x05, 0xa9, 0xc0, 0x03, 0x5f, 0xd6,
];
const FIBER_START_X64: [u8; 62] = [
    0x55, 0x53, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x89, 0x27, 0x48, 0x89, 0xf4,
    0x57, 0x48, 0x83, 0xec, 0x08, 0x31, 0xed, 0x48, 0x89, 0xcf, 0x4c, 0x89, 0xc6, 0xff, 0xd2, 0x48,
    0x83, 0xc4, 0x08, 0x5f, 0x48, 0x89, 0x47, 0x10, 0x48, 0xc7, 0x47, 0x18, 0x01, 0x00, 0x00, 0x00,
    0x48, 0x8b, 0x27, 0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5b, 0x5d, 0xc3,
];
const FIBER_SWITCH_X64: [u8; 27] = [
    0x55, 0x53, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x89, 0x27, 0x48, 0x89, 0xf4,
    0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5b, 0x5d, 0xc3,
];
const FIBER_START_WIN64: [u8; 311] = [
    0x4c, 0x8b, 0x54, 0x24, 0x28, 0x55, 0x53, 0x57, 0x56, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41,
    0x57, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x0f, 0x11, 0x34, 0x24, 0x0f, 0x11, 0x7c, 0x24,
    0x10, 0x44, 0x0f, 0x11, 0x44, 0x24, 0x20, 0x44, 0x0f, 0x11, 0x4c, 0x24, 0x30, 0x44, 0x0f, 0x11,
    0x54, 0x24, 0x40, 0x44, 0x0f, 0x11, 0x5c, 0x24, 0x50, 0x44, 0x0f, 0x11, 0x64, 0x24, 0x60, 0x44,
    0x0f, 0x11, 0x6c, 0x24, 0x70, 0x44, 0x0f, 0x11, 0xb4, 0x24, 0x80, 0x00, 0x00, 0x00, 0x44, 0x0f,
    0x11, 0xbc, 0x24, 0x90, 0x00, 0x00, 0x00, 0x65, 0xff, 0x34, 0x25, 0x08, 0x00, 0x00, 0x00, 0x65,
    0xff, 0x34, 0x25, 0x10, 0x00, 0x00, 0x00, 0x65, 0xff, 0x34, 0x25, 0x78, 0x14, 0x00, 0x00, 0x48,
    0x89, 0x21, 0x48, 0x8b, 0x42, 0xf8, 0x65, 0x48, 0x89, 0x04, 0x25, 0x10, 0x00, 0x00, 0x00, 0x48,
    0x8b, 0x42, 0xf0, 0x65, 0x48, 0x89, 0x04, 0x25, 0x78, 0x14, 0x00, 0x00, 0x65, 0x48, 0x89, 0x14,
    0x25, 0x08, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x62, 0xf0, 0x51, 0x52, 0x48, 0x83, 0xec, 0x20, 0x31,
    0xed, 0x4c, 0x89, 0xc9, 0x4c, 0x89, 0xd2, 0x41, 0xff, 0xd0, 0x48, 0x83, 0xc4, 0x20, 0x5a, 0x59,
    0x65, 0x4c, 0x8b, 0x14, 0x25, 0x10, 0x00, 0x00, 0x00, 0x4c, 0x89, 0x52, 0xf8, 0x48, 0x89, 0x41,
    0x10, 0x48, 0xc7, 0x41, 0x18, 0x01, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x21, 0x65, 0x8f, 0x04, 0x25,
    0x78, 0x14, 0x00, 0x00, 0x65, 0x8f, 0x04, 0x25, 0x10, 0x00, 0x00, 0x00, 0x65, 0x8f, 0x04, 0x25,
    0x08, 0x00, 0x00, 0x00, 0x0f, 0x10, 0x34, 0x24, 0x0f, 0x10, 0x7c, 0x24, 0x10, 0x44, 0x0f, 0x10,
    0x44, 0x24, 0x20, 0x44, 0x0f, 0x10, 0x4c, 0x24, 0x30, 0x44, 0x0f, 0x10, 0x54, 0x24, 0x40, 0x44,
    0x0f, 0x10, 0x5c, 0x24, 0x50, 0x44, 0x0f, 0x10, 0x64, 0x24, 0x60, 0x44, 0x0f, 0x10, 0x6c, 0x24,
    0x70, 0x44, 0x0f, 0x10, 0xb4, 0x24, 0x80, 0x00, 0x00, 0x00, 0x44, 0x0f, 0x10, 0xbc, 0x24, 0x90,
    0x00, 0x00, 0x00, 0x48, 0x81, 0xc4, 0xa0, 0x00, 0x00, 0x00, 0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d,
    0x41, 0x5c, 0x5e, 0x5f, 0x5b, 0x5d, 0xc3,
];
const FIBER_SWITCH_WIN64: [u8; 219] = [
    0x55, 0x53, 0x57, 0x56, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x81, 0xec, 0xa0,
    0x00, 0x00, 0x00, 0x0f, 0x11, 0x34, 0x24, 0x0f, 0x11, 0x7c, 0x24, 0x10, 0x44, 0x0f, 0x11, 0x44,
    0x24, 0x20, 0x44, 0x0f, 0x11, 0x4c, 0x24, 0x30, 0x44, 0x0f, 0x11, 0x54, 0x24, 0x40, 0x44, 0x0f,
    0x11, 0x5c, 0x24, 0x50, 0x44, 0x0f, 0x11, 0x64, 0x24, 0x60, 0x44, 0x0f, 0x11, 0x6c, 0x24, 0x70,
    0x44, 0x0f, 0x11, 0xb4, 0x24, 0x80, 0x00, 0x00, 0x00, 0x44, 0x0f, 0x11, 0xbc, 0x24, 0x90, 0x00,
    0x00, 0x00, 0x65, 0xff, 0x34, 0x25, 0x08, 0x00, 0x00, 0x00, 0x65, 0xff, 0x34, 0x25, 0x10, 0x00,
    0x00, 0x00, 0x65, 0xff, 0x34, 0x25, 0x78, 0x14, 0x00, 0x00, 0x48, 0x89, 0x21, 0x48, 0x89, 0xd4,
    0x65, 0x8f, 0x04, 0x25, 0x78, 0x14, 0x00, 0x00, 0x65, 0x8f, 0x04, 0x25, 0x10, 0x00, 0x00, 0x00,
    0x65, 0x8f, 0x04, 0x25, 0x08, 0x00, 0x00, 0x00, 0x0f, 0x10, 0x34, 0x24, 0x0f, 0x10, 0x7c, 0x24,
    0x10, 0x44, 0x0f, 0x10, 0x44, 0x24, 0x20, 0x44, 0x0f, 0x10, 0x4c, 0x24, 0x30, 0x44, 0x0f, 0x10,
    0x54, 0x24, 0x40, 0x44, 0x0f, 0x10, 0x5c, 0x24, 0x50, 0x44, 0x0f, 0x10, 0x64, 0x24, 0x60, 0x44,
    0x0f, 0x10, 0x6c, 0x24, 0x70, 0x44, 0x0f, 0x10, 0xb4, 0x24, 0x80, 0x00, 0x00, 0x00, 0x44, 0x0f,
    0x10, 0xbc, 0x24, 0x90, 0x00, 0x00, 0x00, 0x48, 0x81, 0xc4, 0xa0, 0x00, 0x00, 0x00, 0x41, 0x5f,
    0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5e, 0x5f, 0x5b, 0x5d, 0xc3,
];
const FIBER_START_A64: [u8; 148] = [
    0xff, 0x83, 0x02, 0xd1, 0xf3, 0x53, 0x00, 0xa9, 0xf5, 0x5b, 0x01, 0xa9, 0xf7, 0x63, 0x02, 0xa9,
    0xf9, 0x6b, 0x03, 0xa9, 0xfb, 0x73, 0x04, 0xa9, 0xfd, 0x7b, 0x05, 0xa9, 0xe8, 0x27, 0x06, 0x6d,
    0xea, 0x2f, 0x07, 0x6d, 0xec, 0x37, 0x08, 0x6d, 0xee, 0x3f, 0x09, 0x6d, 0xe9, 0x03, 0x00, 0x91,
    0x09, 0x00, 0x00, 0xf9, 0x3f, 0x00, 0x00, 0x91, 0xe0, 0x0f, 0x1f, 0xf8, 0xfd, 0x03, 0x1f, 0xaa,
    0xe0, 0x03, 0x03, 0xaa, 0xe1, 0x03, 0x04, 0xaa, 0x40, 0x00, 0x3f, 0xd6, 0xe9, 0x07, 0x41, 0xf8,
    0x20, 0x09, 0x00, 0xf9, 0x2a, 0x00, 0x80, 0xd2, 0x2a, 0x0d, 0x00, 0xf9, 0x2a, 0x01, 0x40, 0xf9,
    0x5f, 0x01, 0x00, 0x91, 0xf3, 0x53, 0x40, 0xa9, 0xf5, 0x5b, 0x41, 0xa9, 0xf7, 0x63, 0x42, 0xa9,
    0xf9, 0x6b, 0x43, 0xa9, 0xfb, 0x73, 0x44, 0xa9, 0xfd, 0x7b, 0x45, 0xa9, 0xe8, 0x27, 0x46, 0x6d,
    0xea, 0x2f, 0x47, 0x6d, 0xec, 0x37, 0x48, 0x6d, 0xee, 0x3f, 0x49, 0x6d, 0xff, 0x83, 0x02, 0x91,
    0xc0, 0x03, 0x5f, 0xd6,
];
const FIBER_SWITCH_A64: [u8; 104] = [
    0xff, 0x83, 0x02, 0xd1, 0xf3, 0x53, 0x00, 0xa9, 0xf5, 0x5b, 0x01, 0xa9, 0xf7, 0x63, 0x02, 0xa9,
    0xf9, 0x6b, 0x03, 0xa9, 0xfb, 0x73, 0x04, 0xa9, 0xfd, 0x7b, 0x05, 0xa9, 0xe8, 0x27, 0x06, 0x6d,
    0xea, 0x2f, 0x07, 0x6d, 0xec, 0x37, 0x08, 0x6d, 0xee, 0x3f, 0x09, 0x6d, 0xe9, 0x03, 0x00, 0x91,
    0x09, 0x00, 0x00, 0xf9, 0x3f, 0x00, 0x00, 0x91, 0xf3, 0x53, 0x40, 0xa9, 0xf5, 0x5b, 0x41, 0xa9,
    0xf7, 0x63, 0x42, 0xa9, 0xf9, 0x6b, 0x43, 0xa9, 0xfb, 0x73, 0x44, 0xa9, 0xfd, 0x7b, 0x45, 0xa9,
    0xe8, 0x27, 0x46, 0x6d, 0xea, 0x2f, 0x47, 0x6d, 0xec, 0x37, 0x48, 0x6d, 0xee, 0x3f, 0x49, 0x6d,
    0xff, 0x83, 0x02, 0x91, 0xc0, 0x03, 0x5f, 0xd6,
];


/// Define the module's `coil_rc_last(ctx, word)`, which an inline
/// decrement calls when it reads the last owner of an object word: the
/// strategy's `last` hook ([`Plan::hooks`], `mem_rc::last` under the
/// counting strategy), compiled from Coil as a function of its own
/// (`docs/internals/memory-in-coil.md`, step 8). It frees what it can in
/// place and hands the rest to the runtime (`coil_native_rc`). Returns `0`.
/// And `coil_rc_tree(ctx, object)`, the `tree` hook a last owner's young
/// enum goes to, apart so that `last` saves no registers for its loop.
fn define_rc_last<M: Module>(module: &mut M, ids: &Ids, plan: &Plan) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    for (id, which) in [(ids.rc_last, LAST), (ids.rc_tree, TREE)] {
    let mut sig = module.make_signature();
    sig.params.extend([AbiParam::new(types::I64), AbiParam::new(types::I64)]);
    sig.returns.push(AbiParam::new(types::I64));
    ctx.func.signature = sig;
    let hook = &plan.hooks[which];
    {
        let mut sites = Vec::new();
        let mut lower = Lower::new(module, &mut ctx.func, &mut fbc, ids, plan, &mut sites, hook);
        let entry_block = lower.b.current_block().expect("entry block");
        let params = lower.b.block_params(entry_block).to_vec();
        // The hook reads its context from `ctx` itself: it calls no body,
        // so the pinned register stays the caller's.
        lower.ctx = params[0];
        lower.pinned = false;
        lower.emit_hook_with(which, &[(params[1], None)], None);
        let zero = lower.b.ins().iconst(types::I64, 0);
        lower.b.ins().return_(&[zero]);
        // Nothing bails in a hook: the bail block only returns.
        lower.b.switch_to_block(lower.bail);
        let zero = lower.b.ins().iconst(types::I64, 0);
        lower.b.ins().return_(&[zero]);
        lower.b.seal_all_blocks();
        lower.b.finalize(fcfg);
    }
    module.define_function(id, &mut ctx).map_err(|e| format!("cranelift {}: {e:?}", hook.name))?;
    module.clear_context(&mut ctx);
    }
    Ok(())
}

/// What [`ValueCode`] reads of a compiled body.
struct ValueBody {
    /// Its parameters, and how many of them it reads.
    params: usize,
    reads: usize,
    /// Every parameter and result is an integer word taken as it is.
    words: bool,
    generator: bool,
    /// Its two-word twin ([`twin_index`]).
    twin: Option<usize>,
}

fn value_bodies(bodies: &[NativeBody], plan: &Plan) -> HashMap<usize, ValueBody> {
    plan.compile
        .iter()
        .map(|&i| {
            let f = &bodies[i].mir;
            let word = |t: MirTy| cl_ty(t) == types::I64 && t != MirTy::Bool;
            let body = ValueBody {
                params: f.params.len(),
                reads: plan.used_params.get(&i).copied().unwrap_or(f.params.len()),
                words: f.params.iter().all(|&p| word(ty_of(f, p))) && f.ret_more_tys.is_empty() && [f.ret_ty, f.ret_hi_ty].into_iter().flatten().all(|t| cl_ty(t) == types::I64),
                generator: is_generator(f),
                twin: twin_index(bodies, plan, i),
            };
            (i, body)
        })
        .collect()
}

/// The code a function value carries (`FN_CODE_OFFSET`, #3723): a call of
/// `body` on the words the value holds and those the call gives.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ValueCode {
    body: usize,
    /// The body's words, in order.
    words: Vec<ValueWord>,
    /// How many words the value holds.
    held: usize,
    /// The arguments a call gives.
    args: usize,
    /// The body is a two-word twin and the code returns both words.
    pair: bool,
    /// The call also gives dictionaries ([`value_signature`]).
    dicts: bool,
}

/// Where a word of a [`ValueCode`]'s body comes from.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ValueWord {
    /// The value's word of this index.
    Held(usize),
    /// The call's argument of this index.
    Arg(usize),
    /// The call's dictionary of this index (`common::dict_from_call`).
    Dict(usize),
    /// No word: bits of the word before it, from the call's last dictionary
    /// (`common::kinds_from_call`).
    Kinds(i64),
}

impl ValueCode {
    /// The parameters it reads: with dictionaries, up to the last it takes.
    fn signature(&self, module: &impl Module) -> Signature {
        let last = self.words.iter().map(|w| if let ValueWord::Dict(j) = w { j + 1 } else { 0 }).max().unwrap_or(0);
        value_signature(module.isa().default_call_conv(), self.args, if self.dicts { last.max(1) } else { 0 }, self.pair)
    }

    /// What `FN_DIRECT_OFFSET` says of a value with this code.
    fn direct(&self) -> Option<u16> {
        direct_word(self.args, self.pair, self.dicts)
    }

    /// The code of a `MakeFn` of `target`'s body, `held` words in the value:
    /// its captures, then the parameters `mask` names.
    fn function(ids: &Ids, target: usize, operand: u32, mask: u32, held: usize) -> Option<Self> {
        let shape = ids.value_bodies.get(&target)?;
        // Bit 8: a rest parameter, whose arguments the runtime gathers.
        let (arity, filled) = (((operand >> 16) & 511) as usize, mask.count_ones() as usize);
        if arity > 255 || filled > arity {
            return None;
        }
        let mut words: Vec<_> = (0..held.checked_sub(filled)?).map(ValueWord::Held).collect();
        let (mut next, mut args) = (words.len(), 0);
        for i in 0..arity {
            if i < 32 && mask & (1 << i) != 0 {
                words.push(ValueWord::Held(next));
                next += 1;
            } else {
                words.push(ValueWord::Arg(args));
                args += 1;
            }
        }
        // Parameters past the words are ones the body does not read.
        let enters = !shape.generator && words.len() >= shape.reads;
        enters.then(|| Self { body: shape.twin.unwrap_or(target), words, held, args, pair: shape.twin.is_some(), dicts: false })
    }

    /// The code of a generic function's value, whose words `elems` are its
    /// dictionaries (`apply_dicts` in `rt.coil`): after the arguments, each
    /// is the value's own or one the call gives. `None` when what a word is
    /// shows only at run time, or the count of arguments is not its own.
    fn generic(ids: &Ids, target: usize, params: u32, elems: &[ValueId], body: &MirFunc) -> Option<Self> {
        let shape = ids.value_bodies.get(&target)?;
        let mut taken = Vec::with_capacity(elems.len());
        for (k, &e) in elems.iter().enumerate() {
            taken.push(match const_i64(body, e) {
                Some(0) => ValueWord::Dict(k),
                Some(w) => match (common::dict_from_call_parts(w as u64), common::kinds_from_call_parts(w as u64).is_some()) {
                    (Some(j), _) => ValueWord::Dict(j as usize),
                    (None, true) => ValueWord::Kinds(w),
                    (None, false) => ValueWord::Held(k),
                },
                None if ty_of(body, e) == MirTy::HeapRef => ValueWord::Held(k),
                None => return None,
            });
        }
        let dicts = taken.iter().any(|w| matches!(w, ValueWord::Dict(_) | ValueWord::Kinds(_)));
        let after = taken.iter().filter(|w| !matches!(w, ValueWord::Kinds(_))).count();
        let args = shape.params.checked_sub(after)?;
        if shape.generator || (params != 0 && params as usize != args) {
            return None;
        }
        let words = (0..args).map(ValueWord::Arg).chain(taken).collect();
        Some(Self { body: target, words, held: elems.len(), args, pair: false, dicts })
    }
}

/// The function values' code a module defines, in the order their
/// allocations name it.
#[derive(Default)]
struct ValueCodes {
    ids: HashMap<ValueCode, FuncId>,
    made: Vec<(ValueCode, FuncId)>,
}

impl ValueCodes {
    fn id(&mut self, module: &mut impl Module, code: ValueCode) -> FuncId {
        if let Some(&id) = self.ids.get(&code) {
            return id;
        }
        let sig = code.signature(module);
        let id = module.declare_function(&format!("coil_value_{}", self.made.len()), Linkage::Local, &sig).expect("a new name");
        self.ids.insert(code.clone(), id);
        self.made.push((code, id));
        id
    }
}

/// The signature of the code in a function value called with `args` words:
/// they and the value itself, last, so that a body which takes the arguments
/// alone is such code as it is. A call that also gives dictionaries (as many
/// as its type asks for, which the value does not know) passes the value,
/// the last dictionary, the arguments, then every dictionary.
fn value_signature(conv: CallConv, args: usize, dicts: usize, pair: bool) -> Signature {
    let mut sig = Signature::new(conv);
    let words = if dicts == 0 { args + 1 } else { args + dicts + 2 };
    sig.params.extend((0..words).map(|_| AbiParam::new(types::I64)));
    sig.returns.extend((0..1 + usize::from(pair)).map(|_| AbiParam::new(types::I64)));
    sig
}

/// `FN_DIRECT_OFFSET` of a value whose code takes `args` words, or what a
/// call of `args` words looks for there: `None` past what it can say.
fn direct_word(args: usize, pair: bool, dicts: bool) -> Option<u16> {
    let kind = if pair { FN_DIRECT_PAIR } else { 0 } | if dicts { FN_DIRECT_DICTS } else { 0 };
    (args < 1 << 12).then_some((args as u16 + 1) | kind)
}

/// The code of each function value `body` makes that a call may enter
/// itself, and what the value says of it: its body as it is when it takes
/// the arguments alone, else a [`ValueCode`] the module defines.
fn value_codes(module: &mut impl Module, func: &mut cranelift_codegen::ir::Function, ids: &Ids, plan: &Plan, body: &MirFunc) -> HashMap<ValueId, (FuncRef, u16)> {
    let mut out = HashMap::default();
    for inst in body.blocks.iter().flat_map(|b| &b.insts) {
        let (MirInst::Alloc { dest, kind, elems, .. } | MirInst::AllocAt { dest, kind, elems, .. }) = inst else { continue };
        let body_of = |t: &Label| plan.by_label.get(t).copied();
        let code = match kind {
            MirAllocKind::Fn { target, operand, mask } => body_of(target).and_then(|t| ValueCode::function(ids, t, *operand, *mask, elems.len())),
            MirAllocKind::PolyFn { target } => body_of(target).and_then(|t| ValueCode::generic(ids, t, 0, elems, body)),
            MirAllocKind::PolyFnCapture { target, params } => body_of(target).and_then(|t| ValueCode::generic(ids, t, *params, elems, body)),
            _ => None,
        };
        let Some((code, direct)) = code.and_then(|c| c.direct().map(|d| (c, d))) else { continue };
        let shape = &ids.value_bodies[&code.body];
        let as_it_is = elems.is_empty() && !code.dicts && shape.words && shape.params <= code.args && !plan.tail_conv.contains(&code.body);
        let id = if as_it_is { ids.imp[&code.body] } else { ids.values.borrow_mut().id(module, code) };
        out.insert(*dest, (module.declare_func_in_func(id, func), direct));
    }
    out
}

/// Define `value`'s code: a call of its body on the words the value holds
/// and the arguments, as [`build_entry`] converts them.
fn build_value_code(
    module: &mut impl Module,
    func: &mut cranelift_codegen::ir::Function,
    fbc: &mut FunctionBuilderContext,
    ids: &Ids,
    value: &ValueCode,
    f: &MirFunc,
) {
    let callee = module.declare_func_in_func(ids.imp[&value.body], func);
    let mut b = FunctionBuilder::new(func, fbc);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let p = b.block_params(blk).to_vec();
    let (this, args) = if value.dicts { (p[0], &p[2..]) } else { (p[value.args], &p[..value.args]) };
    let t = MemFlagsData::trusted();
    // Past `FN_INLINE_WORDS` the words are in a block of their own.
    let (at, off) = if value.held > FN_INLINE_WORDS { (b.ins().load(types::I64, t, this, FN_WORDS_OFFSET), 0) } else { (this, FN_WORDS_OFFSET) };
    let mut words = Vec::with_capacity(value.words.len());
    for word in &value.words {
        let w = match *word {
            ValueWord::Held(k) => b.ins().load(types::I64, t, at, off + 8 * k as i32),
            ValueWord::Arg(i) => args[i],
            ValueWord::Dict(j) => args[value.args + j],
            ValueWord::Kinds(w) => {
                let Some(before) = words.pop() else { continue };
                kinds_word(&mut b, w, before, p[1])
            }
        };
        words.push(w);
    }
    // Parameters past the words given are ones it does not read.
    let args: Vec<_> = f
        .params
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            let w = words.get(i).copied().unwrap_or_else(|| b.ins().iconst(types::I64, 0));
            param_word(&mut b, ty_of(f, p), w)
        })
        .collect();
    let call = b.ins().call(callee, &args);
    let results = b.inst_results(call).to_vec();
    let out: Vec<_> = results
        .into_iter()
        .map(|x| if b.func.dfg.value_type(x) == types::F64 { b.ins().bitcast(types::I64, MemFlagsData::new(), x) } else { x })
        .collect();
    b.ins().return_(&out);
    b.seal_all_blocks();
    b.finalize(module.isa().frontend_config());
}

/// `before` with the bits marker `w` (`common::kinds_from_call`) takes from
/// `last`, the call's word of its type's variables, as `apply_dicts` in
/// `rt.coil` adds them: when that is a word of as many variables.
fn kinds_word(b: &mut FunctionBuilder<'_>, w: i64, before: cranelift_codegen::ir::Value, last: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
    let bits = b.ins().ushr_imm_u(last, 2 * (w & 63));
    let bits = b.ins().band_imm_u(bits, 3);
    let bits = b.ins().ishl_imm_u(bits, 2 * ((w >> 6) & 63));
    let with = b.ins().bor(before, bits);
    // Its sign bit clear and its count the marker's.
    let count = b.ins().ushr_imm_u(last, 56);
    let count = b.ins().band_imm_u(count, 0xbf);
    let same = b.ins().icmp_imm_u(IntCC::Equal, count, (w >> 12) & 63);
    b.ins().select(same, with, before)
}

/// The parameter of type `ty` a body is given as word `w`.
fn param_word(b: &mut FunctionBuilder<'_>, ty: MirTy, w: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
    match ty {
        MirTy::F64 => b.ins().bitcast(types::F64, MemFlagsData::new(), w),
        // The runtime reads a bool word's low byte: `== 1` is true.
        MirTy::Bool => {
            let low = b.ins().band_imm_u(w, 0xff);
            let t = b.ins().icmp_imm_s(IntCC::Equal, low, 1);
            b.ins().uextend(types::I64, t)
        }
        _ => w,
    }
}

/// Define the module's `coil_value_call(ctx, callee, args, n, dicts)`: the
/// call of function value `callee` on the `n` words at `args`, the last
/// `dicts` of them dictionaries, whose own code does not take them as the
/// call gives them (a partial application made by the runtime, a rest
/// parameter, a generic function's value). An exact call enters the body here
/// (`coil_native_fn_entry`); any other goes through the runtime.
/// `coil_value_call_pair` is the call of a two-word result: it also returns
/// whether the body gave the two words, the second at `NATIVE_CTX_RET_HI`.
fn define_value_call<M: Module>(module: &mut M, ids: &Ids, id: FuncId, pair: bool) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    ctx.func.signature = module.declarations().get_function_decl(id).signature.clone();
    let entry_of = module.declare_func_in_func(if pair { ids.fn_entry_pair } else { ids.fn_entry }, &mut ctx.func);
    let call_value = module.declare_func_in_func(ids.call_value, &mut ctx.func);
    let entry_sig = ctx.func.import_signature(entry_signature(module));
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let start = b.create_block();
    b.append_block_params_for_function_params(start);
    b.switch_to_block(start);
    let p = b.block_params(start).to_vec();
    let (cx, c, args, n, dicts) = (p[0], p[1], p[2], p[3], p[4]);
    let (plain, direct, slow) = (b.create_block(), b.create_block(), b.create_block());
    b.ins().brif(dicts, slow, &[], plain, &[]);
    b.switch_to_block(plain);
    // The two-word call's helper also writes whether it gave the twin, past
    // the words.
    let slot = b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
        ((FN_ENTRY_WORDS + 1) * 8) as u32,
        3,
    ));
    let out = b.ins().stack_addr(types::I64, slot, 0);
    let call = b.ins().call(entry_of, &[cx, c, args, n, out]);
    let entry = b.inst_results(call)[0];
    b.ins().brif(entry, direct, &[], slow, &[]);
    b.switch_to_block(direct);
    let call = b.ins().call_indirect(entry_sig, entry, &[cx, out]);
    let w = b.inst_results(call)[0];
    if pair {
        let gave = b.ins().stack_load(types::I64, types::I64, slot, (FN_ENTRY_WORDS * 8) as i32);
        b.ins().return_(&[w, gave]);
    } else {
        b.ins().return_(&[w]);
    }
    b.switch_to_block(slow);
    let call = b.ins().call(call_value, &[cx, c, args, n, dicts]);
    let w = b.inst_results(call)[0];
    if pair {
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().return_(&[w, zero]);
    } else {
        b.ins().return_(&[w]);
    }
    b.seal_all_blocks();
    b.finalize(fcfg);
    module.define_function(id, &mut ctx).map_err(|e| format!("cranelift value call: {e:?}"))?;
    module.clear_context(&mut ctx);
    Ok(())
}

/// Define the module's `coil_quiet_index(ctx, array, index, out)` and
/// `coil_quiet_store_index(ctx, array, index, word)`: the element helpers
/// behind a call that clobbers no register (`CallConv::PreserveAll`, the
/// callee saves what the helper's call clobbers). An element access in a
/// loop takes its helper through them: a call that clobbers registers,
/// even on a path that never runs, has the register allocator keep every
/// value the loop holds across it on the stack (#3177). The index helper's
/// word goes to `out`; the store helper's is not read.
fn define_quiet_helpers<M: Module>(module: &mut M, ids: &Ids) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    for (id, helper, store_out) in [(ids.quiet_index, ids.index, true), (ids.quiet_store_index, ids.store_index, false)] {
        let mut ctx = module.make_context();
        let mut sig = Signature::new(CallConv::PreserveAll);
        sig.params.extend((0..4).map(|_| AbiParam::new(types::I64)));
        ctx.func.signature = sig;
        let h = module.declare_func_in_func(helper, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let p = b.block_params(entry).to_vec();
        if store_out {
            let call = b.ins().call(h, &[p[0], p[1], p[2]]);
            let w = b.inst_results(call)[0];
            b.ins().store(MemFlagsData::trusted(), w, p[3], 0);
        } else {
            b.ins().call(h, &[p[0], p[1], p[2], p[3]]);
        }
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(fcfg);
        module.define_function(id, &mut ctx).map_err(|e| format!("cranelift quiet helper: {e:?}"))?;
        module.clear_context(&mut ctx);
    }
    Ok(())
}

/// Take each call to a [`Ids::quietable`] helper in a cold block of a loop
/// through a wrapper that clobbers no register (`CallConv::PreserveAll`):
/// the wrapper saves what the helper's call clobbers, and only when the
/// cold path runs. A call that clobbers registers, even on a path that
/// never runs, has the register allocator keep every value the loop holds
/// across it on the stack, and reload it on the hot path (#3177). The
/// helper's word comes back through a stack slot.
fn quiet_cold_calls<M: Module>(module: &mut M, func: &mut cranelift_codegen::ir::Function, ids: &Ids) -> Result<(), String> {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::{ExternalName, InstructionData, StackSlotData, StackSlotKind};
    if !func.layout.blocks().any(|b| func.layout.is_cold(b)) {
        return Ok(());
    }
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(func);
    let domtree = cranelift_codegen::dominator_tree::DominatorTree::with_function(func, &cfg);
    let mut loops = cranelift_codegen::loop_analysis::LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    let cold: Vec<Block> = func.layout.blocks().filter(|&b| func.layout.is_cold(b) && loops.innermost_loop(b).is_some()).collect();
    let mut refs: HashMap<FuncRef, Option<(FuncRef, bool)>> = HashMap::default();
    let mut slot = None;
    for b in cold {
        let insts: Vec<_> = func.layout.block_insts(b).collect();
        for inst in insts {
            let InstructionData::Call { func_ref, .. } = func.dfg.insts[inst] else { continue };
            let quiet = match refs.get(&func_ref) {
                Some(&q) => q,
                None => {
                    let q = match &func.dfg.ext_funcs[func_ref].name {
                        ExternalName::User(n) => {
                            let helper = FuncId::from_u32(func.params.user_named_funcs()[*n].index);
                            match ids.quietable.contains(&helper) {
                                true => Some(quiet_wrapper(module, ids, helper)?),
                                false => None,
                            }
                        }
                        _ => None,
                    };
                    let q = q.map(|(id, ret)| (module.declare_func_in_func(id, func), ret));
                    refs.insert(func_ref, q);
                    q
                }
            };
            let Some((q, ret)) = quiet else { continue };
            let mut args = func.dfg.inst_args(inst).to_vec();
            let loc = func.srcloc(inst);
            let mut pos = FuncCursor::new(func).at_inst(inst);
            pos.set_srcloc(loc);
            if ret {
                let ss = *slot.get_or_insert_with(|| pos.func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3)));
                let addr = pos.ins().stack_addr(types::I64, ss, 0);
                args.push(addr);
                pos.ins().call(q, &args);
                let w = pos.ins().load(types::I64, MemFlagsData::trusted(), addr, 0);
                let old = pos.func.dfg.inst_results(inst)[0];
                pos.func.dfg.clear_results(inst);
                pos.func.dfg.change_to_alias(old, w);
            } else {
                pos.ins().call(q, &args);
            }
            pos.remove_inst();
        }
    }
    Ok(())
}

/// `helper`'s [`quiet_cold_calls`] wrapper, declared at its first use, and
/// whether `helper` returns a word (the wrapper's last parameter is then
/// where it goes).
fn quiet_wrapper<M: Module>(module: &mut M, ids: &Ids, helper: FuncId) -> Result<(FuncId, bool), String> {
    let decl = module.declarations().get_function_decl(helper);
    let ret = !decl.signature.returns.is_empty();
    let n = decl.signature.params.len();
    if let Some(&(_, id)) = ids.quiet.borrow().iter().find(|(h, _)| *h == helper) {
        return Ok((id, ret));
    }
    let name = format!("coil_quiet_{}", decl.linkage_name(helper).trim_start_matches("coil_native_"));
    let mut sig = Signature::new(CallConv::PreserveAll);
    sig.params.extend((0..n + usize::from(ret)).map(|_| AbiParam::new(types::I64)));
    let id = module.declare_function(&name, Linkage::Local, &sig).map_err(|e| e.to_string())?;
    ids.quiet.borrow_mut().push((helper, id));
    Ok((id, ret))
}

/// Define each [`quiet_wrapper`] the program's bodies called: call the
/// helper with its arguments, and store its word to the last parameter.
fn define_quiet_wrappers<M: Module>(module: &mut M, ids: &Ids) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let mut fbc = FunctionBuilderContext::new();
    let wrappers = ids.quiet.borrow().clone();
    for (helper, id) in wrappers {
        let mut ctx = module.make_context();
        ctx.func.signature = module.declarations().get_function_decl(id).signature.clone();
        let ret = !module.declarations().get_function_decl(helper).signature.returns.is_empty();
        let h = module.declare_func_in_func(helper, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let p = b.block_params(entry).to_vec();
        if ret {
            let (out, args) = p.split_last().expect("a returning wrapper has an out parameter");
            let call = b.ins().call(h, args);
            let w = b.inst_results(call)[0];
            b.ins().store(MemFlagsData::trusted(), w, *out, 0);
        } else {
            b.ins().call(h, &p);
        }
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(fcfg);
        module.define_function(id, &mut ctx).map_err(|e| format!("cranelift quiet wrapper: {e:?}"))?;
        module.clear_context(&mut ctx);
    }
    Ok(())
}

/// Define [`CbIds`]' trampolines and thunks.
fn define_callbacks<M: Module>(module: &mut M, cb: &CbIds) -> Result<(), String> {
    let fcfg = module.isa().frontend_config();
    let conv = module.isa().default_call_conv();
    let mut fbc = FunctionBuilderContext::new();
    let mut ctx = module.make_context();
    let finish = |module: &mut M, id: FuncId, ctx: &mut cranelift_codegen::Context| -> Result<(), String> {
        module.define_function(id, ctx).map_err(|e| format!("cranelift callback: {e:?}"))?;
        module.clear_context(ctx);
        Ok(())
    };
    let mut calls: Vec<_> = cb.calls.iter().collect();
    calls.sort_by_key(|(_, id)| id.as_u32());
    for (shape, &id) in calls {
        // saved = enter(ctx); r = addr(args..);
        // leave(ctx, saved); return r
        ctx.func.signature = cb_call_signature(module, shape);
        let enter = module.declare_func_in_func(cb.enter, &mut ctx.func);
        let leave = module.declare_func_in_func(cb.leave, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let blk = b.create_block();
        b.append_block_params_for_function_params(blk);
        b.switch_to_block(blk);
        let params = b.block_params(blk).to_vec();
        let (c, addr) = (params[0], params[1]);
        let call = b.ins().call(enter, &[c]);
        let saved = b.inst_results(call)[0];
        let mut csig = Signature::new(conv);
        csig.params.extend(shape.0.iter().copied());
        csig.returns.extend(shape.1.iter().map(|&t| AbiParam::new(t)));
        let csig = b.import_signature(csig);
        let call = b.ins().call_indirect(csig, addr, &params[2..]);
        let rets = b.inst_results(call).to_vec();
        b.ins().call(leave, &[c, saved]);
        b.ins().return_(&rets);
        b.seal_all_blocks();
        b.finalize(fcfg);
        finish(module, id, &mut ctx)?;
    }
    let mut thunks: Vec<_> = cb.thunks.iter().collect();
    thunks.sort_by_key(|(_, id)| id.as_u32());
    for (&(pc, aux), &id) in thunks {
        // words = [args as words]; w = callback(pc, aux, words, n); return w as C's
        let Some(sig) = callback_signature(module, aux) else { continue };
        ctx.func.signature = sig;
        let callback = module.declare_func_in_func(cb.callback, &mut ctx.func);
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        thunk_body(&mut b, callback, u64::from(pc), u64::from(aux), &[]);
        b.finalize(fcfg);
        finish(module, id, &mut ctx)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The runtime entry wrapper

fn build_entry(
    module: &mut impl Module,
    func: &mut cranelift_codegen::ir::Function,
    fbc: &mut FunctionBuilderContext,
    ids: &Ids,
    imp: FuncId,
    f: &MirFunc,
) {
    let callee = module.declare_func_in_func(imp, func);
    let mut b = FunctionBuilder::new(func, fbc);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let ctx = b.block_params(blk)[0];
    let argp = b.block_params(blk)[1];
    // The body sets the pinned register to its context; the runtime's
    // register is put back before this returns.
    let saved_pin = b.ins().get_pinned_reg(types::I64);
    // A body that returns more than two words is entered only by a direct
    // call: the runtime's entry has no place for its words 3.., so it
    // panics here rather than give the caller part of the result.
    if !f.ret_more_tys.is_empty() {
        let unwind = module.declare_func_in_func(ids.unwind, b.func);
        let code = b.ins().iconst(types::I64, TRAP_HELPER as i64);
        let site = b.ins().iconst(types::I64, NO_SITE as i64);
        b.ins().call(unwind, &[ctx, code, site]);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().return_(&[zero]);
        b.seal_all_blocks();
        b.finalize(module.isa().frontend_config());
        return;
    }
    b.ins().set_pinned_reg(ctx);
    let mut args = Vec::with_capacity(f.params.len());
    for (i, &p) in f.params.iter().enumerate() {
        let w = b.ins().load(types::I64, MemFlagsData::trusted(), argp, (i * 8) as i32);
        let v = param_word(&mut b, ty_of(f, p), w);
        args.push(v);
    }
    let call = b.ins().call(callee, &args);
    let results = b.inst_results(call).to_vec();
    b.ins().set_pinned_reg(saved_pin);
    let word = |b: &mut FunctionBuilder, x: cranelift_codegen::ir::Value| {
        if b.func.dfg.value_type(x) == types::F64 { b.ins().bitcast(types::I64, MemFlagsData::new(), x) } else { x }
    };
    let out = word(&mut b, results[0]);
    if let Some(&hi) = results.get(1) {
        let hi = word(&mut b, hi);
        b.ins().store(MemFlagsData::trusted(), hi, ctx, NATIVE_CTX_RET_HI);
    }
    b.ins().return_(&[out]);
    b.seal_all_blocks();
    b.finalize(module.isa().frontend_config());
}

// ---------------------------------------------------------------------------
// Body lowering

/// A generator's body while it lowers as a state machine ([`steps`]).
struct Steps<'a> {
    frame: &'a steps::Frame,
    /// Its record's words.
    words: Option<cranelift_codegen::ir::Value>,
    /// Where each `yield` lowered so far goes on: number 1 first.
    resumed: Vec<Block>,
}

/// A stopped frame at its exact wait or direct scalar call site.
#[derive(Clone, Copy)]
struct WaitRecord {
    base: cranelift_codegen::ir::Value,
    mask: cranelift_codegen::ir::Value,
    tag: u64,
    callee: Option<u32>,
}

struct Lower<'a> {
    x64: bool,
    b: FunctionBuilder<'a>,
    module_refs: HashMap<usize, FuncRef>,
    fmod: FuncRef,
    powf: FuncRef,
    ipow: FuncRef,
    index: FuncRef,
    len: FuncRef,
    store_index: FuncRef,
    set_field: FuncRef,
    view: FuncRef,
    lane_view: FuncRef,
    str_view: FuncRef,
    /// `coil_native_map_str_eq`: the map probe's string key compare.
    map_str_eq: FuncRef,
    value_call: FuncRef,
    value_call_pair: FuncRef,
    /// The code of each function value this body makes, by its allocation,
    /// and what `FN_DIRECT_OFFSET` says of it ([`value_codes`]).
    value_codes: HashMap<ValueId, (FuncRef, u16)>,
    /// The values no cycle can hold ([`Plan::calm_values`]), and whether the
    /// count change being made is of one: it marks nothing.
    calm: HashSet<ValueId>,
    calm_count: bool,
    value_sigs: HashMap<(usize, usize, bool), cranelift_codegen::ir::SigRef>,
    /// [`entry_signature`], for a call of a body's entry by address.
    entry_sig: cranelift_codegen::ir::SigRef,
    /// The platform's C calling convention, for a direct extern call.
    c_conv: CallConv,
    /// How that convention passes structs by value.
    c_abi: CAbi,
    /// Extern calls may be direct: no C callback can run coil code
    /// ([`Plan::ffi_callbacks`]).
    direct_externs: bool,
    /// This body calls an extern function through the runtime.
    runtime_ffi: bool,
    /// In a function of the runtime written in Coil ([`define_runtime`]):
    /// the runtime's functions it calls, by label, and the C functions it
    /// calls, by symbol; each with whether it returns a word.
    rt_calls: HashMap<compiler::native_mir::Label, (FuncRef, bool)>,
    c_calls: HashMap<String, (FuncRef, bool)>,
    /// The runtime's calls through a function pointer: each
    /// `coil_rt_call<N>` it declares, by symbol, the signature of the
    /// function its first argument names ([`RT_INDIRECT`]).
    rt_indirect: HashMap<String, cranelift_codegen::ir::SigRef>,
    /// The data a body of the runtime names, by the C function that gives
    /// its address ([`RT_GLOBAL`], [`RT_DATA`]).
    rt_data: HashMap<String, cranelift_codegen::ir::GlobalValue>,
    /// The source locations its instructions carry: a `SourceLoc` is an
    /// index into it ([`Lower::at`]).
    src_locs: Vec<common::DebugLoc>,
    src_keys: HashMap<common::DebugLoc, u32>,
    cow: FuncRef,
    cow_field: FuncRef,
    cow_index: FuncRef,
    rc: FuncRef,
    rc_last: FuncRef,
    rc_tree: FuncRef,
    /// [`Ids::quiet_index`] and [`Ids::quiet_store_index`].
    quiet_index: FuncRef,
    quiet_store_index: FuncRef,
    rc_reuse: FuncRef,
    rc_take: FuncRef,
    offer_slot: FuncRef,
    alloc: FuncRef,
    array_push: FuncRef,
    array_reserve: FuncRef,
    lane_index: FuncRef,
    lane_store: FuncRef,
    lane_push: FuncRef,
    lanes_to_words: FuncRef,
    lane_index_wide: FuncRef,
    lane_store_wide: FuncRef,
    lane_push_wide: FuncRef,
    probe: FuncRef,
    enum_tag: FuncRef,
    string: FuncRef,
    eq: FuncRef,
    /// `coil_native_str_eq`: `==` of two words of static type `string`.
    str_eq: FuncRef,
    stringify: FuncRef,
    free_early: FuncRef,
    unwind: FuncRef,
    print: FuncRef,
    host: FuncRef,
    /// [`Ids::host_families`] in this body.
    host_families: HashMap<u16, FuncRef>,
    /// Host natives this body calls that go straight to their routine in
    /// the runtime written in Coil ([`DIRECT_HOSTS`]): the routine, and
    /// what it takes before the words.
    host_direct: HashMap<u16, (FuncRef, Leading)>,
    ffi: FuncRef,
    vector: FuncRef,
    resume: FuncRef,
    coro_done: FuncRef,
    gen_yield: FuncRef,
    collect: FuncRef,
    still: Option<(FuncRef, cranelift_codegen::ir::GlobalValue)>,
    panic: FuncRef,
    ffi_arg: FuncRef,
    ffi_done: FuncRef,
    ffi_str: FuncRef,
    ffi_struct_in: FuncRef,
    ffi_struct_out: FuncRef,
    va_call: FuncRef,
    va_call_f: FuncRef,
    va_call_p: FuncRef,
    /// A callback argument's C pointer made at run time
    /// ([`coil_native_cb_fn`]).
    cb_fn: FuncRef,
    /// The body's direct extern calls run in a program whose C code may
    /// call back: through a [`CbIds::calls`] trampoline.
    cb: Option<CbRefs>,
    /// This body's index into the plan's bodies.
    body_index: Option<usize>,
    /// The stack slot each frame object this body made so far lives in
    /// ([`Plan::frame_allocs`]).
    frame_slots: HashMap<ValueId, cranelift_codegen::ir::StackSlot>,
    /// The body may run while an object is pinned ([`pin_reach`]): its
    /// inline share tests the pin.
    pins: bool,
    /// Lowering a cleanup pad: its homes are behind its second parameter.
    is_pad: bool,
    /// Inside a native lane loop whose every element access was checked in
    /// front of it ([`Lower::lanes_guard`]): loads read in place unchecked.
    lanes_checked: bool,
    /// In a native lane loop over bytes: each byte source's first byte
    /// (its loads read bytes at `base + index`, [`Self::lane`], [`Self::vlane`]).
    lane_bytes: HashMap<ValueId, cranelift_codegen::ir::Value>,
    /// A vector block's byte loads, widened once per block: `(array, off)`
    /// to its vectors.
    vec_bytes: HashMap<(ValueId, ValueId), Vec<cranelift_codegen::ir::Value>>,
    /// In a native lane loop over `float32` arrays in `f32` storage: each
    /// such array's first single (its loads and stores take singles at
    /// `base + 4 * index`, [`Self::lane`], [`Self::vlane`]).
    lane_singles: HashMap<ValueId, cranelift_codegen::ir::Value>,
    /// The arrays whose word view an op before this one may have dropped
    /// ([`views_dropped_in`]): only their element accesses take a dropped
    /// view again.
    maybe_dropped: HashSet<ValueId>,
    /// Arrays defined in the MIR block being lowered whose word view has not
    /// been taken since: their first `len` asks no view ([`Self::first_len`]).
    /// Only a saving: a value left out, or one with a view, reads the same.
    fresh_views: HashSet<ValueId>,
    /// The arrays each loop takes its views of on entry ([`loop_refills`]).
    loop_refills: LoopRefills,
    /// The blocks of the body's loops, and whether the block being lowered
    /// is one.
    loop_blocks: HashSet<BlockId>,
    /// The MIR block being lowered, each value's defining block, and the
    /// MIR dominator tree: a value whose definition does not dominate the
    /// block cannot be read there or after it without being defined again
    /// (#3253).
    mir_block: Option<BlockId>,
    def_blocks: HashMap<ValueId, BlockId>,
    mir_dom: Option<compiler::native_mir::Dominators>,
    in_loop: bool,
    /// The array of the element access being lowered when a loop's guard
    /// checked it in its view ([`GuardLoop`]): its view tests are true.
    guarded_now: Option<ValueId>,
    /// In a guarded loop's copy: the range checks its guard decided, and
    /// the arm each takes ([`GuardLoop::checks`]).
    known_arms: HashMap<BlockId, BlockId>,
    /// Where the homes live: this frame's slot (`[next, n, words...]` is
    /// not needed: they are copied out at a panic), or the pad's pointer.
    homes_slot: Option<cranelift_codegen::ir::StackSlot>,
    active_mask: u64,
    /// Where [`Self::anchor`] stores.
    anchor_slots: HashMap<ValueId, cranelift_codegen::ir::StackSlot>,
    /// The values the block being lowered has anchored.
    anchored: HashSet<ValueId>,
    /// Exact SSA lane pairs defined in this MIR block. Reuse the vector
    /// across adjacent operations, retaining scalar definitions for other uses.
    vectors: HashMap<(ValueId, ValueId), cranelift_codegen::ir::Value>,
    /// Two numeric loop phis updated together by a packed operation.
    vector_phis: HashMap<(ValueId, ValueId), Variable>,
    homes_ptr: Option<cranelift_codegen::ir::Value>,
    /// Lowering a generator as a state machine ([`steps`]).
    steps: Option<Steps<'a>>,
    /// The [`Self::push_call`] record of this frame.
    calls_slot: Option<cranelift_codegen::ir::StackSlot>,
    /// `gc::root` handles the body makes: kept alive until it returns
    /// ([`Self::keep_roots`]), where other words die at their last use.
    root_handles: Vec<ValueId>,
    /// Where [`Self::keep_roots`] stores them (made on first use).
    keep_slot: Option<cranelift_codegen::ir::StackSlot>,
    /// `int` steps a dominating compare keeps in range
    /// ([`in_range_steps`]) and, in a guarded loop's copy, the index math
    /// its guard bounds ([`GuardLoop::no_overflow`]): a plain add,
    /// subtract or multiply, with no overflow check.
    in_range: HashSet<ValueId>,
    defer: FuncRef,
    claim: FuncRef,
    /// This body's cleanup pad.
    pad_fn: Option<FuncRef>,
    /// The pad's declaration, for a body that has one.
    pad_ref: Option<FuncRef>,
    /// Panic sites of every body so far; this body's ops name theirs by
    /// index ([`Self::site`]).
    sites: &'a mut Vec<NativeSite>,
    /// This body's entry id, which its sites name (`None`: no sites).
    body_id: Option<u32>,
    /// The location of the op being lowered, and its site once a bail
    /// path named it.
    cur_loc: Option<common::DebugLoc>,
    cur_site: Option<i64>,
    /// Arrays this body indexes: the state, pointer and lengths of their
    /// elements in place ([`ViewVars`]), set where the array value is
    /// defined (see `coil_native_view`).
    views: HashMap<ValueId, ViewVars>,
    /// Strings this body reads `s[i]` of: `(known, pointer, length)` of
    /// their bytes, filled at the first read after the string value is
    /// defined or the views were dropped (`coil_native_str_view`;
    /// length 0 when the word is not a string object itself).
    str_views: HashMap<ValueId, (Variable, Variable, Variable)>,
    /// Parameters read as strings (`s[i]`, a slice): their views are filled
    /// once on entry and kept, since a string's bytes never move.
    fixed_strs: HashSet<ValueId>,
    /// Enums this body reads payload words of: `(pointer, length)` of
    /// their payload words, taken at the first tag test or payload read
    /// after the value is defined (length 0 until then), so the other
    /// reads of the same match skip the layout tests. An enum's payload
    /// is never written once made; a value the body also reads or writes
    /// as a class's fields is left out.
    payload_views: HashMap<ValueId, (Variable, Variable)>,
    /// The tag of each [`Self::payload_views`]
    /// scrutinee, taken at its first tag test after the value is defined
    /// ([`UNKNOWN_TAG`] until then): a match's later arm tests compare it
    /// without reading the object's layout again.
    tag_views: HashMap<ValueId, Variable>,
    /// Objects this body reads or writes fields of in two or more blocks:
    /// `(pointer, length)` of their slot words, taken at the first field
    /// access after the value is defined (length 0 until then), so the
    /// other accesses skip the kind and storage tests. An object's slot
    /// storage is fixed when it is made: field writes change the words,
    /// never where they are.
    product_views: HashMap<ValueId, (Variable, Variable)>,
    /// The `(pointer, length)` of the slot words of the objects whose fields
    /// the current block reached so far, for its later accesses of the
    /// same object ([`Self::product_views`] within one block, with no
    /// variable to carry along the edges).
    block_views: HashMap<ValueId, (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)>,
    /// The [`Self::product_views`] objects that are instances (the body
    /// stores a field of each), with the highest slot the body reaches of
    /// each: their views are only ever taken with more slots than that, so
    /// a read that found its slot proves every other slot is there too.
    fixed_views: HashMap<ValueId, u32>,
    /// The blocks lowered so far in which a read of a
    /// [`Self::fixed_views`] object found its slot (a read that does not
    /// leaves the function), and the objects one has in the block being
    /// lowered so far, or in a block that dominates it while the object
    /// cannot be defined again on the way: their slots need no test.
    fixed_reads: HashMap<ValueId, HashSet<BlockId>>,
    fixed_now: HashSet<ValueId>,
    /// Lane arrays this body reads or writes elements of in place:
    /// `(state, pointer, element count)` of their element words
    /// (`coil_native_lane_view`). `state` is 1 for a view
    /// in lanes, 2 for an array of one word per element (the lane helpers
    /// box and unbox), 0 not known: filled where the array value is
    /// defined, or at the next element op after the views were dropped.
    lane_views: HashMap<ValueId, (Variable, Variable, Variable)>,
    /// The words per element of each lane view's array (2 when not
    /// listed; a wide element's 3 or 4).
    lane_words: HashMap<ValueId, u8>,
    /// Array values this body stores into.
    stored: HashSet<ValueId>,
    /// Values this body reads or stores an element of (not only a
    /// length): arrays, whose view [`Self::fill_view`] takes with no
    /// test of the object's kind first.
    indexed: HashSet<ValueId>,
    /// Arrays this body reads `byte` elements of ([`MirFunc::byte_loads`]):
    /// their load views are taken in place ([`Lower::inline_view`]). Other
    /// arrays keep the helper, whose one call costs a large body less than
    /// the inline test's blocks.
    byte_read: HashSet<ValueId>,
    /// Viewed arrays whose word view is taken at their first access rather
    /// than where they are defined (all but the byte arrays read in place):
    /// a path that never indexes one makes no runtime call for it.
    lazy_views: HashSet<ValueId>,
    /// Views a widening store drops ([`byte_views`]).
    byte_views: HashSet<ValueId>,
    /// `float32` values ([`single_values`]): each holds a double that is
    /// exactly a single, kept in an `F32` variable too, so `float32`
    /// arithmetic runs on singles.
    singles: SingleValues,
    /// New objects the frame increments right after they are made
    /// ([`born_owned`]): an inline allocation writes them with the frame's
    /// count already in, and any other way makes them and then counts.
    born: HashSet<ValueId>,
    /// The `RcInc` dests [`Self::born`] stands for: they count nothing.
    born_incs: HashSet<ValueId>,
    /// Copy-on-write uniques whose source's owner moves to the result
    /// ([`cow_moves`]): the source's decrement and the result's increment
    /// after them count nothing, and only a copy counts at the op.
    cow_moved: HashSet<ValueId>,
    /// The `RcInc` / `RcDec` dests [`Self::cow_moved`] stands for.
    cow_counts: HashSet<ValueId>,
    /// `GcBarrier` dest -> the object it names ([`barrier_pairs`]).
    barriers: HashMap<ValueId, ValueId>,
    /// The words `coil_native_view` (three) and the lane and string views
    /// (two) write to.
    view_slot: cranelift_codegen::ir::StackSlot,
    by_label: &'a HashMap<Label, usize>,
    plan: &'a Plan,
    vars: Vec<Option<Variable>>,
    /// The debug label of each value that binds a named local
    /// ([`value_labels`]).
    labels: HashMap<ValueId, u32>,
    blocks: Vec<Block>,
    /// The context parameter. Once the body set the pinned register from
    /// it ([`Self::cx`]), uses read the register instead.
    ctx: cranelift_codegen::ir::Value,
    /// The pinned register holds `ctx`.
    pinned: bool,
    /// The word [`COW_COUNTS`], in a program that counts its copies.
    cow_word: Option<cranelift_codegen::ir::GlobalValue>,
    /// The body's record for a debugger, in a program with stops.
    stops: Option<stops::Frame>,
    /// A pad's caller's pinned register, put back before it returns (a
    /// body's callers are coil code, which keeps the register itself).
    saved_pin: Option<cranelift_codegen::ir::Value>,
    bail: Block,
    ret: Type,
    /// The second result's type of a two-word return.
    ret_hi: Option<Type>,
    /// The types of results 3.. of a wider return (`MirFunc::ret_more_tys`).
    ret_more: Vec<Type>,
    byte_shuffle: bool,
    wide_compare: bool,
}

/// What a [`DIRECT_HOSTS`] routine takes before the native's own words.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leading {
    Nothing,
    Ctx,
    /// The context and the result's layout (`how`).
    CtxHow,
}

/// Host natives native code calls straight at their routine in the
/// runtime written in Coil, with the words in registers, in place of the
/// dispatcher's chain of ids (#3722): `(native, routine, what it takes
/// before them)`. Each routine is the one `coil_rt::host` or
/// `coil_rt::host_map` runs for the native on the same words, and none
/// needs what the dispatcher does first: none is a stream native
/// (`unsent`) or one that may block (`note_host`).
const DIRECT_HOSTS: &[(&str, &str, Leading)] = &[
    ("vec_drain", "vec_drain", Leading::Ctx),
    ("vec_rotate_in", "vec_rotate_in", Leading::Ctx),
    ("vec_clear", "vec_clear", Leading::Ctx),
    ("vec_insert", "vec_insert", Leading::Ctx),
    ("vec_capacity", "vec_capacity", Leading::Ctx),
    ("vec_from_array", "vec_from_array", Leading::Ctx),
    ("vec_stamp", "vec_stamp", Leading::Ctx),
    ("vec_fill", "vec_fill", Leading::Ctx),
    ("vec_extend_range", "extend_range", Leading::Ctx),
    ("string_concat", "concat", Leading::Ctx),
    ("hash_string", "hash_string", Leading::Ctx),
    ("string_keep", "string_keep", Leading::Ctx),
    ("string_find_from", "string_find", Leading::Nothing),
    ("string_rfind", "string_rfind", Leading::Nothing),
    ("string_match_at", "string_match", Leading::Nothing),
    ("string_compare", "string_order", Leading::Nothing),
    ("string_slice_bytes", "string_slice", Leading::CtxHow),
    ("from_bytes", "from_bytes", Leading::CtxHow),
    ("to_bytes", "to_bytes", Leading::Ctx),
    ("ord", "host_ord", Leading::CtxHow),
    ("char", "host_char", Leading::CtxHow),
    ("vec_with_capacity", "vec_with_capacity", Leading::Ctx),
    ("vec_reserve", "vec_reserve", Leading::Nothing),
    ("map_table", "map_table", Leading::Ctx),
    ("map_find", "map_find", Leading::Ctx),
    ("map_upsert", "map_upsert", Leading::Ctx),
    ("map_probe", "map_probe", Leading::Nothing),
    ("map_add", "map_add", Leading::Nothing),
    ("map_live", "map_live", Leading::Nothing),
    ("map_len", "map_len", Leading::Nothing),
    ("map_remove", "map_remove", Leading::Nothing),
    ("map_compact", "map_compact", Leading::Nothing),
    ("map_clear", "map_clear", Leading::Nothing),
];

/// The [`DIRECT_HOSTS`] routines `body` calls, declared in `func`: those
/// the runtime written in Coil defines with one word per argument (and
/// the context) and a result.
fn direct_hosts(module: &mut impl Module, func: &mut cranelift_codegen::ir::Function, ids: &Ids, body: &MirFunc) -> HashMap<u16, (FuncRef, Leading)> {
    let mut out = HashMap::default();
    let rt = ids.rt_ids.borrow();
    if rt.is_empty() {
        return out;
    }
    for inst in body.blocks.iter().flat_map(|b| &b.insts) {
        let MirInst::HostInvoke { native_id, args, .. } = inst else {
            continue;
        };
        if out.contains_key(native_id) {
            continue;
        }
        let Some(&(name, routine, leading)) = DIRECT_HOSTS.iter().find(|(n, ..)| common::host_native_id(n) == Some(usize::from(*native_id))) else {
            continue;
        };
        debug_assert!(common::host_may_block(usize::from(*native_id)).is_none(), "{name} may block");
        let Some(&id) = rt.get(&format!("coil_rt::{routine}")) else {
            continue;
        };
        let sig = &module.declarations().get_function_decl(id).signature;
        if sig.params.len() != args.len() + leading as usize || sig.returns.len() != 1 {
            continue;
        }
        out.insert(*native_id, (module.declare_func_in_func(id, func), leading));
    }
    out
}

impl<'a> Lower<'a> {
    fn new(
        module: &mut impl Module,
        func: &'a mut cranelift_codegen::ir::Function,
        fbc: &'a mut FunctionBuilderContext,
        ids: &Ids,
        plan: &'a Plan,
        sites: &'a mut Vec<NativeSite>,
        body: &MirFunc,
    ) -> Self {
        let by_label = &plan.by_label;
        // Only what `body` calls: every body declaring every other is
        // quadratic in the program.
        let mut module_refs = HashMap::default();
        for inst in body.blocks.iter().flat_map(|b| &b.insts) {
            if let MirInst::Call { target, .. } | MirInst::CallIndirect { pair: Some((_, target)), .. } = inst
                && let Some(&i) = by_label.get(target)
                && let Some(&id) = ids.imp.get(&i)
            {
                module_refs.entry(i).or_insert_with(|| module.declare_func_in_func(id, func));
            }
        }
        let fmod = module.declare_func_in_func(ids.fmod, func);
        let powf = module.declare_func_in_func(ids.powf, func);
        let ipow = module.declare_func_in_func(ids.ipow, func);
        let index = module.declare_func_in_func(ids.index, func);
        let len = module.declare_func_in_func(ids.len, func);
        let store_index = module.declare_func_in_func(ids.store_index, func);
        let set_field = module.declare_func_in_func(ids.set_field, func);
        let view = module.declare_func_in_func(ids.view, func);
        let lane_view = module.declare_func_in_func(ids.lane_view, func);
        let str_view = module.declare_func_in_func(ids.str_view, func);
        let map_str_eq = module.declare_func_in_func(ids.map_str_eq, func);
        let value_call = module.declare_func_in_func(ids.value_call, func);
        let value_call_pair = module.declare_func_in_func(ids.value_call_pair, func);
        let entry_sig = func.import_signature(entry_signature(module));
        let value_codes = value_codes(module, func, ids, plan, body);
        let cow_word = plan.cow_sites.is_some().then(|| {
            let id = module.declare_data(COW_COUNTS, Linkage::Export, true, false).expect("declared the same each time");
            module.declare_data_in_func(id, func)
        });
        let cow = module.declare_func_in_func(ids.cow, func);
        let cow_field = module.declare_func_in_func(ids.cow_field, func);
        let cow_index = module.declare_func_in_func(ids.cow_index, func);
        let rc = module.declare_func_in_func(ids.rc, func);
        let rc_last = module.declare_func_in_func(ids.rc_last, func);
        let rc_tree = module.declare_func_in_func(ids.rc_tree, func);
        let quiet_index = module.declare_func_in_func(ids.quiet_index, func);
        let quiet_store_index = module.declare_func_in_func(ids.quiet_store_index, func);
        let rc_reuse = module.declare_func_in_func(ids.rc_reuse, func);
        let rc_take = module.declare_func_in_func(ids.rc_take, func);
        let offer_slot = module.declare_func_in_func(ids.offer_slot, func);
        let alloc = module.declare_func_in_func(ids.alloc, func);
        let array_push = module.declare_func_in_func(ids.array_push, func);
        let array_reserve = module.declare_func_in_func(ids.array_reserve, func);
        let lane_index = module.declare_func_in_func(ids.lane_index, func);
        let lane_store = module.declare_func_in_func(ids.lane_store, func);
        let lane_push = module.declare_func_in_func(ids.lane_push, func);
        let lanes_to_words = module.declare_func_in_func(ids.lanes_to_words, func);
        let lane_index_wide = module.declare_func_in_func(ids.lane_index_wide, func);
        let lane_store_wide = module.declare_func_in_func(ids.lane_store_wide, func);
        let lane_push_wide = module.declare_func_in_func(ids.lane_push_wide, func);
        let probe = module.declare_func_in_func(ids.probe, func);
        let enum_tag = module.declare_func_in_func(ids.enum_tag, func);
        let string = module.declare_func_in_func(ids.string, func);
        let eq = module.declare_func_in_func(ids.eq, func);
        let str_eq = module.declare_func_in_func(ids.str_eq, func);
        let stringify = module.declare_func_in_func(ids.stringify, func);
        let free_early = module.declare_func_in_func(ids.free_early, func);
        let unwind = module.declare_func_in_func(ids.unwind, func);
        let print = module.declare_func_in_func(ids.print, func);
        let host = module.declare_func_in_func(ids.host, func);
        let mut family_refs = HashMap::default();
        let host_families = ids
            .host_families
            .iter()
            .map(|(&native, &id)| (native, *family_refs.entry(id).or_insert_with(|| module.declare_func_in_func(id, func))))
            .collect();
        let host_direct = direct_hosts(module, func, ids, body);
        let ffi = module.declare_func_in_func(ids.ffi, func);
        let vector = module.declare_func_in_func(ids.vector, func);
        let resume = module.declare_func_in_func(ids.resume, func);
        let coro_done = module.declare_func_in_func(ids.coro_done, func);
        let gen_yield = module.declare_func_in_func(ids.gen_yield, func);
        let collect = module.declare_func_in_func(ids.collect, func);
        let still = ids.still.filter(|_| plan.stills).map(|(f, global)| (module.declare_func_in_func(f, func), module.declare_data_in_func(global, func)));
        let panic = module.declare_func_in_func(ids.panic, func);
        let ffi_arg = module.declare_func_in_func(ids.ffi_arg, func);
        let ffi_done = module.declare_func_in_func(ids.ffi_done, func);
        let ffi_str = module.declare_func_in_func(ids.ffi_str, func);
        let ffi_struct_in = module.declare_func_in_func(ids.ffi_struct_in, func);
        let ffi_struct_out = module.declare_func_in_func(ids.ffi_struct_out, func);
        let va_call = module.declare_func_in_func(ids.va_call, func);
        let va_call_f = module.declare_func_in_func(ids.va_call_f, func);
        let va_call_p = module.declare_func_in_func(ids.va_call_p, func);
        let cb_fn = module.declare_func_in_func(ids.cb_fn, func);
        let cb = ids.cb.as_ref().map(|cb| {
            // Only what the body's extern calls use.
            let pcs = code_ptr_pcs(body, plan);
            let abi = CAbi::of(module.isa());
            let (mut calls, mut thunks) = (HashMap::default(), HashMap::default());
            for inst in body.blocks.iter().flat_map(|b| &b.insts) {
                let MirInst::ExternCall { sig, args, .. } = inst else { continue };
                let Some(call) = direct_extern(sig, abi) else { continue };
                let shape = c_shape(&call, sig.params.len());
                if let Some(&id) = cb.calls.get(&shape) {
                    calls.entry(shape).or_insert_with(|| module.declare_func_in_func(id, func));
                }
                for (k, p) in call.params.iter().enumerate() {
                    if let CArg::Callback(aux) = *p
                        && let Some(key) = thunk_key(aux, args.get(3 + k).and_then(|a| pcs.get(a)).copied())
                        && let Some(&id) = cb.thunks.get(&key)
                    {
                        thunks.entry(key).or_insert_with(|| module.declare_func_in_func(id, func));
                    }
                }
            }
            CbRefs { calls, thunks, pcs }
        });
        let defer = module.declare_func_in_func(ids.defer, func);
        let claim = module.declare_func_in_func(ids.claim, func);
        // A view's four words, or a wide lane element's sixteen and its
        // shape's three.
        let view_slot = func.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            8 * (common::PACKED_KIND_WORDS as u32 + 3),
            3,
        ));
        // A runtime entry ([`define_runtime_entries`]) may return nothing.
        let ret = func.signature.returns.first().map_or(types::I64, |r| r.value_type);
        let ret_hi = func.signature.returns.get(1).map(|r| r.value_type);
        let ret_more: Vec<Type> = func.signature.returns.iter().skip(2).map(|r| r.value_type).collect();
        let mut b = FunctionBuilder::new(func, fbc);
        // Params: the `TRAP_*` code and the site.
        let bail = b.create_block();
        b.append_block_param(bail, types::I64);
        b.append_block_param(bail, types::I64);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        // A body's caller left the context in the pinned register; a pad
        // takes it as its first param instead (see `body`).
        let ctx = b.ins().get_pinned_reg(types::I64);
        Self {
            x64: module.isa().triple().architecture == target_lexicon::Architecture::X86_64,
            b,
            module_refs,
            fmod,
            powf,
            ipow,
            index,
            len,
            store_index,
            set_field,
            view,
            lane_view,
            str_view,
            map_str_eq,
            value_call,
            value_call_pair,
            value_codes,
            calm: plan.calm_values(body),
            calm_count: false,
            value_sigs: HashMap::default(),
            entry_sig,
            c_conv: module.isa().default_call_conv(),
            c_abi: CAbi::of(module.isa()),
            direct_externs: true,
            runtime_ffi: false,
            rt_calls: HashMap::default(),
            c_calls: HashMap::default(),
            rt_indirect: HashMap::default(),
            rt_data: HashMap::default(),
            cow,
            cow_field,
            cow_index,
            rc,
            rc_last,
            rc_tree,
            rc_reuse,
            quiet_index,
            quiet_store_index,
            rc_take,
            offer_slot,
            alloc,
            array_push,
            array_reserve,
            lane_index,
            lane_store,
            lane_push,
            lanes_to_words,
            lane_index_wide,
            lane_store_wide,
            lane_push_wide,
            probe,
            enum_tag,
            string,
            eq,
            str_eq,
            stringify,
            free_early,
            unwind,
            print,
            host,
            host_families,
            host_direct,
            ffi,
            vector,
        resume,
        coro_done,
        gen_yield,
            collect,
            still,
            panic,
            ffi_arg,
            ffi_done,
            ffi_str,
            ffi_struct_in,
            ffi_struct_out,
        va_call,
        va_call_f,
        va_call_p,
        cb_fn,
            body_index: None,
            frame_slots: HashMap::default(),
            pins: false,
            is_pad: false,
            lanes_checked: false,
            lane_bytes: HashMap::default(),
            vec_bytes: HashMap::default(),
            lane_singles: HashMap::default(),
            maybe_dropped: HashSet::default(),
            fresh_views: HashSet::default(),
            loop_refills: HashMap::default(),
            loop_blocks: HashSet::default(),
            mir_block: None,
            def_blocks: HashMap::default(),
            mir_dom: None,
            guarded_now: None,
            known_arms: HashMap::default(),
            in_loop: false,
            homes_slot: None,
            active_mask: 0,
            anchor_slots: HashMap::default(),
            anchored: HashSet::default(),
            vectors: HashMap::default(),
            vector_phis: HashMap::default(),
            homes_ptr: None,
            steps: None,
            root_handles: Vec::new(),
            keep_slot: None,
            in_range: HashSet::default(),
            calls_slot: None,
            defer,
            claim,
            pad_fn: None,
            pad_ref: None,
            sites,
            body_id: None,
            cur_loc: None,
            cur_site: None,
            src_locs: Vec::new(),
            src_keys: HashMap::default(),
            views: HashMap::default(),
            str_views: HashMap::default(),
            fixed_strs: HashSet::default(),
            payload_views: HashMap::default(),
            tag_views: HashMap::default(),
            product_views: HashMap::default(),
            block_views: HashMap::default(),
            fixed_views: HashMap::default(),
            fixed_reads: HashMap::default(),
            fixed_now: HashSet::default(),
            lane_views: HashMap::default(),
            lane_words: HashMap::default(),
            stored: HashSet::default(),
            indexed: HashSet::default(),
            byte_read: HashSet::default(),
            lazy_views: HashSet::default(),
            byte_views: HashSet::default(),
            singles: SingleValues::default(),
            born: HashSet::default(),
            born_incs: HashSet::default(),
            cow_moved: HashSet::default(),
            cow_counts: HashSet::default(),
            barriers: HashMap::default(),
            view_slot,
            by_label,
            plan,
            vars: Vec::new(),
            labels: HashMap::default(),
            blocks: Vec::new(),
            ctx,
            pinned: false,
            cow_word,
            stops: None,
            saved_pin: None,
            bail,
            ret,
            ret_hi,
            ret_more,
            byte_shuffle: ids.byte_shuffle,
            wide_compare: ids.wide_compare,
            cb,
        }
    }

    /// Whether the direct extern call passing `params` on `args` can run
    /// where a C callback may interrupt it: a trampoline for its shape and
    /// a thunk for each callback whose function is known here. (Its buffers are copies there:
    /// [`Self::direct_extern_call`].)
    fn cb_call_ok(&self, sig: &compiler::native_mir::MirExternSig, args: &[ValueId], call: &CCall) -> bool {
        let Some(cb) = &self.cb else { return true };
        cb.calls.contains_key(&c_shape(call, sig.params.len()))
            && call.params.iter().enumerate().all(|(k, p)| match *p {
                // A function not known here gets its C pointer at run time.
                CArg::Callback(aux) => thunk_key(aux, args.get(3 + k).and_then(|a| cb.pcs.get(a)).copied()).is_none_or(|key| cb.thunks.contains_key(&key)),
                _ => true,
            })
    }

    fn var(&mut self, f: &MirFunc, v: ValueId) -> Variable {
        if self.vars.len() <= v.index() {
            self.vars.resize(v.index() + 1, None);
        }
        if let Some(var) = self.vars[v.index()] {
            return var;
        }
        let var = self.b.declare_var(cl_ty(ty_of(f, v)));
        self.vars[v.index()] = Some(var);
        var
    }

    fn get(&mut self, f: &MirFunc, v: ValueId) -> cranelift_codegen::ir::Value {
        // A `float32` value's double is its single, promoted (exact) where
        // something reads it: a loop-carried φ then carries only the single,
        // not a double copy that nothing in the loop reads but that takes a
        // register, or a stack slot, every trip.
        if self.singles.vars.contains(&v)
            && let Some(var) = self.single_var(v)
        {
            let s = self.b.use_var(var);
            return self.b.ins().fpromote(types::F64, s);
        }
        let var = self.var(f, v);
        self.b.use_var(var)
    }

    fn set(&mut self, f: &MirFunc, v: ValueId, x: cranelift_codegen::ir::Value) {
        let var = self.var(f, v);
        let x = self.coerce(x, cl_ty(ty_of(f, v)));
        self.b.def_var(var, x);
        if let Some(stops) = &self.stops
            && let Some(words) = stops.binds.get(&v)
        {
            for &word in words {
                self.b.ins().stack_store(types::I64, x, stops.slot, word as i32 * 8);
            }
        }
        if let Some(&label) = self.labels.get(&v) {
            self.b.set_val_label(x, cranelift_codegen::ir::ValueLabel::from_u32(label));
        }
        if let Some(&(known, _, _)) = self.str_views.get(&v) {
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(known, zero);
        }
        // No view of what `v` was the last time round a loop (#3749). An op
        // that takes the view here does so next ([`Self::view_of`]).
        if let Some(&view) = self.views.get(&v) {
            let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(view.ok, unknown);
            for var in [view.ptr, view.words, view.bytes, view.singles] {
                self.b.def_var(var, zero);
            }
            self.fresh_views.insert(v);
        }
        if let Some(&(ok, ptr, len)) = self.lane_views.get(&v) {
            let zero = self.b.ins().iconst(types::I64, 0);
            for var in [ok, ptr, len] {
                self.b.def_var(var, zero);
            }
        }
        if let Some(&(_, len)) = self.payload_views.get(&v).or_else(|| self.product_views.get(&v)) {
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(len, zero);
        }
        if let Some(&tag) = self.tag_views.get(&v) {
            let unknown = self.b.ins().iconst(types::I64, UNKNOWN_TAG);
            self.b.def_var(tag, unknown);
        }
    }

    /// `x` as a `want` word with the same bits. MIR may move a word between
    /// an `f64` and an `i64` value unchanged (a callee's `float` result into
    /// a caller's `int`-typed value, as the runtime's untyped words allow).
    /// A lane shape's three masks as constants, for a lane helper.
    fn lane_shape(&mut self, shape: &compiler::native_mir::MirLaneShape) -> [cranelift_codegen::ir::Value; 3] {
        [shape.tag_mask, shape.payload_mask, shape.unit_mask].map(|m| self.b.ins().iconst(types::I64, m as i64))
    }

    /// A wide lane helper's `k` for an element of `k` words: a shape other
    /// than a flat tuple of numbers' is stored to the stack buffer at word
    /// `at` and flagged ([`WIDE_SHAPED`]).
    fn wide_shape_k(&mut self, k: usize, shape: &compiler::native_mir::MirLaneShape, at: usize) -> cranelift_codegen::ir::Value {
        if *shape == compiler::native_mir::MirLaneShape::default() {
            return self.b.ins().iconst(types::I64, k as i64);
        }
        let ws = self.lane_shape(shape);
        for (n, w) in ws.into_iter().enumerate() {
            self.b.ins().stack_store(types::I64, w, self.view_slot, 8 * (at + n) as i32);
        }
        self.b.ins().iconst(types::I64, (k as u64 | WIDE_SHAPED) as i64)
    }

    fn coerce(&mut self, x: cranelift_codegen::ir::Value, want: Type) -> cranelift_codegen::ir::Value {
        if self.b.func.dfg.value_type(x) == want {
            x
        } else {
            self.b.ins().bitcast(want, MemFlagsData::new(), x)
        }
    }

    /// Before a call in which a collection (and so a `drop`) or other code
    /// may run: the context's epoch, for [`Self::epoch_check`].
    fn epoch_mark(&mut self) -> Option<Epoch> {
        let cx = self.cx();
        Some(Epoch(self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_GC_EPOCH)))
    }

    /// After [`Self::epoch_mark`]'s call: when code ran meanwhile (the
    /// epoch moved), re-read every array view.
    fn epoch_check(&mut self, epoch: Option<Epoch>) {
        let Some(Epoch(epoch)) = epoch else {
            return;
        };
        let cx = self.cx();
        let now = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_GC_EPOCH);
        let moved = self.b.ins().icmp(IntCC::NotEqual, now, epoch);
        let cold = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(moved, cold, &[], go, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        self.drop_views();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// A safepoint: when a collection is due, collect.
    fn safepoint(&mut self) {
        let cx = self.cx();
        let due = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_GC_DUE);
        let cold = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(due, cold, &[], go, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        let cx = self.cx();
        let prev = (self.active_mask != 0).then(|| self.push_call());
        self.b.ins().call(self.collect, &[cx]);
        if let Some(prev) = prev { self.pop_call(prev); }
        // Its `drop`s may resize an array.
        self.drop_views();
        // A heap still over its cap after a full collection stops the call.
        self.bail_on_helper();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// At the header of a long loop with no safepoint: while a collector on
    /// another thread waits, stand still for it. Nothing runs here
    /// meanwhile, and only garbage goes.
    fn still_poll(&mut self) {
        let Some((still, global)) = self.still else { return };
        let at = self.b.ins().symbol_value(types::I64, global);
        let at = self.b.ins().iadd_imm_s(at, i64::from(RT_GLOBAL_STILL));
        let waits = self.b.ins().atomic_load(types::I64, MemFlagsData::trusted(), at);
        let cold = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(waits, cold, &[], go, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        let cx = self.cx();
        self.b.ins().call(still, &[cx]);
        if self.plan.born_traced {
            // The collector sees this frame's words: the arrays are among
            // them, not only their storage.
            self.drop_views();
        }
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// Before a return ([`Plan::drop_polls`]): when a `drop` is due (or a
    /// collection), run it here, with this call named for a backtrace.
    fn drop_poll(&mut self) {
        let cx = self.cx();
        let due = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_GC_DUE);
        let cold = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(due, cold, &[], go, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        let prev = self.push_call();
        let cx = self.cx();
        self.b.ins().call(self.collect, &[cx]);
        self.pop_call(prev);
        self.bail_on_helper();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// After an op that may let go of an object's last owner
    /// ([`Plan::drop_polls`]): when the `drop` it owes is due (or a
    /// collection), run it here, where that owner went. Its code may resize
    /// an array, so every view is taken again.
    fn release_poll(&mut self) {
        let cx = self.cx();
        let due = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_GC_DUE);
        let cold = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(due, cold, &[], go, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        let prev = self.push_call();
        let cx = self.cx();
        self.b.ins().call(self.collect, &[cx]);
        self.pop_call(prev);
        self.drop_views();
        self.bail_on_helper();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// After an op that may move an array's storage (a push, a host or runtime
    /// call), when other values may name the same array: every view reads
    /// through the helpers until its value is defined again.
    fn drop_views(&mut self) {
        let views: Vec<_> = self.str_views.iter().filter(|(s, _)| !self.fixed_strs.contains(s)).map(|(_, v)| v).chain(self.lane_views.values()).map(|v| v.0).collect();
        let zero = self.b.ins().iconst(types::I64, 0);
        for ok in views {
            self.b.def_var(ok, zero);
        }
        // A word view is taken again at its next element access
        // ([`Self::ensure_view`]), not read through the helpers from here on.
        let words: Vec<_> = self.views.values().copied().collect();
        if !words.is_empty() {
            let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
            let zero = self.b.ins().iconst(types::I64, 0);
            for v in words {
                self.def_view_state(v, unknown, zero, zero);
            }
        }
    }

    /// Branch to the bail block when `cond` is non-zero, stopping at the
    /// current op for reason `code` (a `TRAP_*`); continue in a new block.
    /// A `VecLoop` reduce with no stores as a native loop over its lanes,
    /// folding left to right as the runtime does. Blocks of [`VEC_BLOCK`]
    /// lanes compute their terms on vectors ([`Self::vlane`]). An int fold
    /// that comes out the same in any order (and / or / xor, a min or max,
    /// an add while no partial can overflow, [`REDUCE_ADD_TERM`]) keeps
    /// one accumulator per lane; any other folds the block's terms in lane
    /// order. A block with a lane that would trap, or an add term out of
    /// that range, and the last lanes, fold one lane at a time. Anything the
    /// runtime's lanes would trap on, or a load outside its array's view,
    /// leaves the loop and runs the whole op on the runtime's lane code from
    /// the start (a pure reduce: nothing it did shows), which gives the
    /// runtime's own result or trap. `false`: not such a reduce (nothing
    /// emitted).
    fn native_reduce(&mut self, f: &MirFunc, inst: &MirInst) -> Result<bool, String> {
        use common::{dense, simd};
        use compiler::native_mir::VecLoopKind;
        let MirInst::VecLoop { dest, pos, stop: stop_at, from, to, kind: VecLoopKind::Reduce { init, ty, fold, term, stores } } = inst else {
            return Ok(false);
        };
        let float = match *ty {
            dense::TY_I64 => false,
            dense::TY_F64 => true,
            _ => return Ok(false),
        };
        let fold_ok = match *fold {
            simd::REDUCE_ADD | simd::REDUCE_MUL => true,
            simd::REDUCE_ADD32 | simd::REDUCE_MUL32 => float,
            simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => !float,
            k => (simd::REDUCE_TAKE..simd::REDUCE_TAKE + 6).contains(&k),
        };
        if !fold_ok || pos.is_some_and(|p| value_used(f, p)) || !self.lanes_native(term, 0) {
            return Ok(false);
        }
        // Stores of numbers into word arrays, as `native_store` takes them.
        for (array, _, ty, value) in stores {
            if !matches!(*ty, dense::TY_I64 | dense::TY_F64) || !self.views.contains_key(array) || !self.lanes_native(value, 0) {
                return Ok(false);
            }
        }
        // Folds whose int result is the same in any order keep a vector
        // accumulator; a min or max needs an order only between ties,
        // which are one value on ints.
        let lanewise = !float
            && match *fold {
                simd::REDUCE_ADD | simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => true,
                k => (simd::REDUCE_TAKE + dense::CMP_LT..=simd::REDUCE_TAKE + dense::CMP_GE).contains(&k),
            };
        let add = lanewise && *fold == simd::REDUCE_ADD;
        // The fold's own cost per lane, one at a time and on vectors.
        let fold_cost = match *fold {
            simd::REDUCE_ADD if add && Self::lane_is_01(term) => (2.0, 0.5),
            simd::REDUCE_ADD | simd::REDUCE_MUL if !float => (2.0, if add { 1.5 } else { 3.0 }),
            simd::REDUCE_AND | simd::REDUCE_OR | simd::REDUCE_XOR => (1.0, 0.5),
            _ if lanewise => (2.0, 1.5),
            _ => (2.0, 3.0),
        };
        let fold_cost = (fold_cost.0 + stores.len() as f32, fold_cost.1 + stores.len() as f32 * 0.5);
        let vec = Self::vectors_pay(std::iter::once(term).chain(stores.iter().map(|s| &s.3)), fold_cost);
        let lane_ty = if float { types::F64 } else { types::I64 };
        let lo = self.get(f, *from);
        let lo = self.coerce(lo, types::I64);
        let hi = self.get(f, *to);
        let hi = self.coerce(hi, types::I64);
        let acc0 = self.get(f, *init);
        let acc0 = self.coerce(acc0, lane_ty);
        let slow = self.b.create_block();
        // exit(acc, stop): `stop` is the lane the runtime's lane code
        // stopped at (`VecLoop::stop`), or `hi`.
        let exit = self.b.create_block();
        self.b.append_block_param(exit, lane_ty);
        self.b.append_block_param(exit, types::I64);
        // A trap in lane `p` with the fold at `acc`: the runtime's lane
        // code from there, lane `p` untouched.
        let resume = self.b.create_block();
        self.b.append_block_param(resume, types::I64);
        self.b.append_block_param(resume, lane_ty);
        let mut refs = Vec::new();
        lane_refs(term, false, &mut refs);
        for (array, off, _, value) in stores {
            lane_refs(value, false, &mut refs);
            refs.push((*array, *off, true));
        }
        // Arrays of `float32` read in place as singles, where the word
        // guard fails ([`Self::singles_arrays`]).
        let singles = if stores.is_empty() { self.singles_arrays(std::iter::once(term), stores) } else { None };
        let layouts = singles.map(|s| singles_layouts(&s)).unwrap_or_default();
        let tries: Vec<Block> = layouts.iter().map(|_| self.b.create_block()).collect();
        self.lanes_guard(f, &refs, lo, hi, tries.first().copied().unwrap_or(slow));
        let shape = ReduceShape { fold: *fold, float, lanewise, add, vec, lane_ty };
        self.reduce_loop(f, term, stores, &shape, lo, hi, acc0, exit, resume);
        for (k, arrays) in layouts.iter().enumerate() {
            self.b.switch_to_block(tries[k]);
            self.singles_guard(f, &refs, arrays, lo, hi, tries.get(k + 1).copied().unwrap_or(slow));
            self.reduce_loop(f, term, stores, &shape, lo, hi, acc0, exit, resume);
            self.lane_singles.clear();
        }
        self.b.switch_to_block(resume);
        let (at, acc_at) = (self.b.block_params(resume)[0], self.b.block_params(resume)[1]);
        let acc_w = self.coerce(acc_at, types::I64);
        let (ran, frame) = self.vector_lanes_from(f, inst, Some(at), Some(acc_w));
        let w = self.b.ins().stack_load(types::I64, lane_ty, frame, 0);
        if !stores.is_empty() {
            self.drop_views();
        }
        self.b.ins().jump(exit, &[w.into(), ran.into()]);
        self.b.switch_to_block(slow);
        // An access the guard could not show in place: the whole op on the
        // runtime. The loop's result is its `dest` slot, as `VLoop` leaves it.
        self.b.ins().jump(resume, &[lo.into(), acc0.into()]);
        self.b.switch_to_block(exit);
        let (r, ran) = (self.b.block_params(exit)[0], self.b.block_params(exit)[1]);
        self.set(f, *dest, r);
        if let Some(p) = pos {
            let zero = self.b.ins().iconst(types::I64, 0);
            self.set(f, *p, zero);
        }
        if let Some(s) = stop_at {
            self.set(f, *s, ran);
        }
        Ok(true)
    }

    /// [`Self::native_reduce`]'s loop for one layout, after its guard: from
    /// `lo` with the fold at `acc0`, out to `exit(acc, stop)`, or on a trap
    /// to `resume(p, acc)`.
    #[allow(clippy::too_many_arguments)]
    fn reduce_loop(
        &mut self,
        f: &MirFunc,
        term: &compiler::native_mir::VecExpr,
        stores: &[(ValueId, ValueId, u8, compiler::native_mir::VecExpr)],
        shape: &ReduceShape,
        lo: cranelift_codegen::ir::Value,
        hi: cranelift_codegen::ir::Value,
        acc0: cranelift_codegen::ir::Value,
        exit: Block,
        resume: Block,
    ) {
        use common::{dense, simd};
        let ReduceShape { fold, float, lanewise, add, vec, lane_ty } = *shape;
        let fold = &fold;
        let vty = Self::vec_ty(lane_ty);
        // lp(p, acc, stop): one lane at a time up to `stop`; after(p, acc):
        // back to the blocks, or out at `hi`.
        let lp = self.b.create_block();
        for t in [types::I64, lane_ty, types::I64] {
            self.b.append_block_param(lp, t);
        }
        let body = self.b.create_block();
        let after = self.b.create_block();
        self.b.append_block_param(after, types::I64);
        self.b.append_block_param(after, lane_ty);
        // venter(p, acc) starts the blocks; vhead(p, acc[, lane
        // accumulators, left]). `nv` vectors per block.
        let venter = self.b.create_block();
        self.b.append_block_param(venter, types::I64);
        self.b.append_block_param(venter, lane_ty);
        let vhead = self.b.create_block();
        self.b.append_block_param(vhead, types::I64);
        self.b.append_block_param(vhead, lane_ty);
        let nv = (VEC_BLOCK / VEC_LANES) as usize;
        if lanewise {
            for _ in 0..nv {
                self.b.append_block_param(vhead, types::I64X2);
            }
        }
        if add {
            self.b.append_block_param(vhead, types::I64);
        }
        // vflush(p, acc, lane accumulators, stop): the lane accumulators
        // into `acc`, then one lane at a time up to `stop`.
        let vflush = self.b.create_block();
        if lanewise {
            self.b.append_block_param(vflush, types::I64);
            self.b.append_block_param(vflush, types::I64);
            for _ in 0..nv {
                self.b.append_block_param(vflush, types::I64X2);
            }
            self.b.append_block_param(vflush, types::I64);
        }
        let vbody = self.b.create_block();
        let limit = self.vec_block_limit(hi);
        self.b.ins().jump(venter, &[lo.into(), acc0.into()]);

        self.b.switch_to_block(venter);
        let (p, acc) = (self.b.block_params(venter)[0], self.b.block_params(venter)[1]);
        if !vec {
            self.b.ins().jump(lp, &[p.into(), acc.into(), hi.into()]);
        } else {
            let mut head_args: Vec<cranelift_codegen::ir::BlockArg> = vec![p.into(), acc.into()];
            if lanewise {
                let ident = match *fold {
                    simd::REDUCE_ADD | simd::REDUCE_OR | simd::REDUCE_XOR => self.vsplat_i(0),
                    simd::REDUCE_AND => self.vsplat_i(-1),
                    _ => self.b.ins().splat(types::I64X2, acc),
                };
                head_args.extend(std::iter::repeat_n(cranelift_codegen::ir::BlockArg::from(ident), nv));
            }
            if add {
                // The lane sums start only from an `acc` that leaves room for
                // `REDUCE_ADD_BLOCKS` blocks of terms below `2^52`.
                let left = self.b.ins().iconst(types::I64, REDUCE_ADD_BLOCKS);
                head_args.push(left.into());
                let room = self.b.ins().iadd_imm_s(acc, 1 << 61);
                let room = self.b.ins().ushr_imm_u(room, 62);
                let go = self.b.create_block();
                self.b.ins().brif(room, lp, &[p.into(), acc.into(), hi.into()], go, &[]);
                self.b.switch_to_block(go);
            }
            self.b.ins().jump(vhead, &head_args);

            self.b.switch_to_block(vhead);
            let hp: Vec<_> = self.b.block_params(vhead).to_vec();
            let (p, acc) = (hp[0], hp[1]);
            let fits = self.vec_block_fits(p, limit);
            // vflush's arguments: from `p` with `acc` and lane accumulators `a`, up to `stop`.
            let flush_args = |p, acc, a: &[cranelift_codegen::ir::Value], stop| {
                let mut v: Vec<cranelift_codegen::ir::BlockArg> = vec![cranelift_codegen::ir::BlockArg::from(p), acc];
                v.extend(a.iter().map(|&x| cranelift_codegen::ir::BlockArg::from(x)));
                v.push(stop);
                v
            };
            if lanewise {
                let args = flush_args(p, acc.into(), &hp[2..2 + nv], hi.into());
                self.b.ins().brif(fits, vbody, &[], vflush, &args);
            } else {
                self.b.ins().brif(fits, vbody, &[], lp, &[p.into(), acc.into(), hi.into()]);
            }

            self.b.switch_to_block(vbody);
            let mut bad = VecBad::default();
            self.vec_bytes.clear();
            let mut terms = Vec::new();
            for half in 0..VEC_BLOCK / VEC_LANES {
                let lp0 = self.b.ins().iadd_imm_s(p, half * VEC_LANES);
                let at = VecAt { p0: p, half: half as usize, p: lp0 };
                let t = self.vlane(f, term, at, &mut bad);
                terms.push(self.vcoerce(t, vty));
            }
            // The stores' values too; they are stored once nothing of the
            // block traps, so a block run again lane by lane reads what the
            // scalar loop does.
            let mut values = Vec::with_capacity(stores.len() * nv);
            for (_, _, ty, value) in stores {
                let want = if *ty == dense::TY_F64 { types::F64X2 } else { types::I64X2 };
                for half in 0..VEC_BLOCK / VEC_LANES {
                    let lp0 = self.b.ins().iadd_imm_s(p, half * VEC_LANES);
                    let at = VecAt { p0: p, half: half as usize, p: lp0 };
                    let x = self.vlane(f, value, at, &mut bad);
                    values.push(self.vcoerce(x, want));
                }
            }
            let stop = self.b.ins().iadd_imm_s(p, VEC_BLOCK);
            if lanewise {
                if add {
                    // A term outside `-2^52 .. 2^52` folds lane by lane.
                    // A 0 / 1 term is in range. Biased, a term in range is
                    // below `2^53`, so the bits above of all of them at once.
                    if !Self::lane_is_01(term) {
                        let bias = self.vsplat_i(1 << REDUCE_ADD_TERM);
                        let mut any = None;
                        for &t in &terms {
                            let u = self.b.ins().iadd(t, bias);
                            any = Some(match any {
                                None => u,
                                Some(a) => self.b.ins().bor(a, u),
                            });
                        }
                        let h = self.b.ins().ushr_imm_u(any.expect("a term per vector"), REDUCE_ADD_TERM + 1);
                        bad.nonzero(self, h);
                    }
                }
                if let Some(trap) = bad.any(self) {
                    let go = self.b.create_block();
                    let args = flush_args(p, acc.into(), &hp[2..2 + nv], stop.into());
                    self.b.ins().brif(trap, vflush, &args, go, &[]);
                    self.b.switch_to_block(go);
                }
                self.vec_stores(f, stores, p, &values);
                let mut lanes = Vec::new();
                for (k, &t) in terms.iter().enumerate() {
                    let a = hp[2 + k];
                    lanes.push(match *fold {
                        simd::REDUCE_ADD => self.b.ins().iadd(a, t),
                        simd::REDUCE_AND => self.b.ins().band(a, t),
                        simd::REDUCE_OR => self.b.ins().bor(a, t),
                        simd::REDUCE_XOR => self.b.ins().bxor(a, t),
                        k => {
                            let take = self.vlane_cmp(k - simd::REDUCE_TAKE, false, t, a);
                            self.b.ins().bitselect(take, t, a)
                        }
                    });
                }
                let mut next: Vec<cranelift_codegen::ir::BlockArg> = vec![stop.into(), acc.into()];
                next.extend(lanes.iter().map(|&x| cranelift_codegen::ir::BlockArg::from(x)));
                if add {
                    // Out of blocks: the lane sums into `acc`, which starts again.
                    let left = self.b.ins().iadd_imm_s(hp[2 + nv], -1);
                    next.push(left.into());
                    let go = self.b.create_block();
                    let args = flush_args(stop, acc.into(), &lanes, stop.into());
                    self.b.ins().brif(left, go, &[], vflush, &args);
                    self.b.switch_to_block(go);
                }
                self.b.ins().jump(vhead, &next);
                // vflush
                self.b.switch_to_block(vflush);
                let fp: Vec<_> = self.b.block_params(vflush).to_vec();
                let mut acc = fp[1];
                for &v in &fp[2..2 + nv] {
                    for k in 0..VEC_LANES as u8 {
                        let x = self.b.ins().extractlane(v, k);
                        acc = match *fold {
                            // In range: no partial overflows (see `REDUCE_ADD_BLOCKS`).
                            simd::REDUCE_ADD => self.b.ins().iadd(acc, x),
                            simd::REDUCE_AND => self.b.ins().band(acc, x),
                            simd::REDUCE_OR => self.b.ins().bor(acc, x),
                            simd::REDUCE_XOR => self.b.ins().bxor(acc, x),
                            k => {
                                let take = self.lane_cmp(k - simd::REDUCE_TAKE, false, x, acc);
                                self.b.ins().select(take, x, acc)
                            }
                        };
                    }
                }
                self.b.ins().jump(lp, &[fp[0].into(), acc.into(), fp[2 + nv].into()]);
            } else {
                // In lane order, each step as the scalar loop takes it.
                let mut next = acc;
                for &t in &terms {
                    for k in 0..VEC_LANES as u8 {
                        let x = self.b.ins().extractlane(t, k);
                        let (r, of) = self.fold_step(*fold, float, next, x);
                        if let Some(of) = of {
                            bad.scalar(self, of);
                        }
                        next = r;
                    }
                }
                if let Some(trap) = bad.any(self) {
                    let go = self.b.create_block();
                    self.b.ins().brif(trap, lp, &[p.into(), acc.into(), stop.into()], go, &[]);
                    self.b.switch_to_block(go);
                }
                self.vec_stores(f, stores, p, &values);
                self.b.ins().jump(vhead, &[stop.into(), next.into()]);
            }
        }

        self.b.switch_to_block(lp);
        let (p, acc, stop) = (self.b.block_params(lp)[0], self.b.block_params(lp)[1], self.b.block_params(lp)[2]);
        let done = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, p, stop);
        self.b.ins().brif(done, after, &[p.into(), acc.into()], body, &[]);
        self.b.switch_to_block(body);
        // Every value and the fold first: a trap leaves lane `p` untouched.
        let lslow = self.b.create_block();
        self.lanes_checked = true;
        let mut values = Vec::with_capacity(stores.len());
        for (_, _, _, value) in stores {
            let v = self.lane(f, value, p, lslow);
            values.push(self.coerce(v, types::I64));
        }
        let x = self.lane(f, term, p, lslow);
        self.lanes_checked = false;
        let x = self.coerce(x, lane_ty);
        let (next, of) = self.fold_step(*fold, float, acc, x);
        if let Some(of) = of {
            self.leave_if(of, lslow);
        }
        for ((array, off, _, _), w) in stores.iter().zip(values) {
            let o = self.get(f, *off);
            let o = self.coerce(o, types::I64);
            let i = self.b.ins().iadd(p, o);
            let at = self.element(*array, i);
            self.b.ins().store(MemFlagsData::trusted(), w, at, 0);
        }
        let p1 = self.b.ins().iadd_imm_s(p, 1);
        self.b.ins().jump(lp, &[p1.into(), next.into(), stop.into()]);
        self.b.switch_to_block(lslow);
        self.b.ins().jump(resume, &[p.into(), acc.into()]);
        self.b.switch_to_block(after);
        let (p, acc) = (self.b.block_params(after)[0], self.b.block_params(after)[1]);
        let end = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, p, hi);
        self.b.ins().brif(end, exit, &[acc.into(), hi.into()], venter, &[p.into(), acc.into()]);
    }

    /// A block's store values (four vectors per store, in `stores`' order)
    /// into their word arrays at lanes `p ..`.
    fn vec_stores(&mut self, f: &MirFunc, stores: &[(ValueId, ValueId, u8, compiler::native_mir::VecExpr)], p: cranelift_codegen::ir::Value, values: &[cranelift_codegen::ir::Value]) {
        let nv = (VEC_BLOCK / VEC_LANES) as usize;
        for ((array, off, _, _), w) in stores.iter().zip(values.chunks(nv)) {
            let o = self.get(f, *off);
            let o = self.coerce(o, types::I64);
            let i = self.b.ins().iadd(p, o);
            let at = self.element(*array, i);
            for (k, &v) in w.iter().enumerate() {
                self.b.ins().store(MemFlagsData::new().with_notrap(), v, at, (k as i64 * VEC_LANES * 8) as i32);
            }
        }
    }

    /// `acc ⊕ x` for fold `fold` (a `REDUCE_*`), and for an int add or
    /// multiply its overflow flag (an `i8`; the runtime traps there).
    fn fold_step(
        &mut self,
        fold: u8,
        float: bool,
        acc: cranelift_codegen::ir::Value,
        x: cranelift_codegen::ir::Value,
    ) -> (cranelift_codegen::ir::Value, Option<cranelift_codegen::ir::Value>) {
        use common::simd;
        match fold {
            simd::REDUCE_ADD if float => (self.b.ins().fadd(acc, x), None),
            simd::REDUCE_MUL if float => (self.b.ins().fmul(acc, x), None),
            simd::REDUCE_ADD32 | simd::REDUCE_MUL32 => {
                let r = if fold == simd::REDUCE_ADD32 { self.b.ins().fadd(acc, x) } else { self.b.ins().fmul(acc, x) };
                let r = self.b.ins().fdemote(types::F32, r);
                (self.b.ins().fpromote(types::F64, r), None)
            }
            simd::REDUCE_ADD => {
                let (r, of) = self.b.ins().sadd_overflow(acc, x);
                (r, Some(of))
            }
            simd::REDUCE_MUL => {
                let (r, of) = self.b.ins().smul_overflow(acc, x);
                (r, Some(of))
            }
            simd::REDUCE_AND => (self.b.ins().band(acc, x), None),
            simd::REDUCE_OR => (self.b.ins().bor(acc, x), None),
            simd::REDUCE_XOR => (self.b.ins().bxor(acc, x), None),
            k => {
                let take = self.lane_cmp(k - simd::REDUCE_TAKE, float, x, acc);
                (self.b.ins().select(take, x, acc), None)
            }
        }
    }

    /// A `VecLoop` of stores as a native loop. Blocks of [`VEC_BLOCK`] lanes
    /// run on vectors ([`Self::vlane`]): every value of the block is read
    /// and computed first, then all are stored. `vec_loop` takes only bodies
    /// whose reads come before their stores and no read below a store's
    /// offset, so a block in that order stores what the scalar loop does.
    /// A block with a lane that would trap, and the last lanes, run one
    /// lane at a time: every value of lane `p` is computed, then stored. A
    /// trap there, or an element outside its view, leaves with lane `p`
    /// untouched and runs the rest, from `p`, on the runtime's lane code.
    /// `false`: not such a loop (nothing emitted).
    fn native_store(&mut self, f: &MirFunc, inst: &MirInst) -> Result<bool, String> {
        use common::dense;
        use compiler::native_mir::VecLoopKind;
        let MirInst::VecLoop { dest, pos, stop, from, to, kind: VecLoopKind::Store { stores } } = inst else {
            return Ok(false);
        };
        // Lanes are numbers: a store of one over another changes no count.
        // Any other element is left to the runtime, which counts it.
        if !stores.iter().all(|s| matches!(s.2, dense::TY_I64 | dense::TY_F64)) {
            return Ok(false);
        }
        if stores.is_empty() || pos.is_some_and(|p| value_used(f, p)) {
            return Ok(false);
        }
        let words_ok = stores.iter().all(|(array, _, ty, value)| matches!(*ty, dense::TY_I64 | dense::TY_F64) && self.views.contains_key(array) && self.lanes_native(value, 0));
        // Bytes: each store goes into packed bytes, every source can be read
        // as bytes, every lane is an int.
        let mut reads = Vec::new();
        for (_, _, _, value) in stores {
            lane_refs(value, false, &mut reads);
        }
        let bytes_ok = stores.iter().all(|s| s.2 == dense::TY_I64 && self.lanes_native_bytes(&s.3, 0)) && reads.iter().all(|&(a, _, _)| self.str_views.contains_key(&a));
        // Singles: the `float32` arrays in `f32` storage, read and stored as
        // singles, every other array in words.
        let singles = if words_ok { self.singles_arrays(std::iter::empty(), stores) } else { None };
        if !words_ok && !bytes_ok {
            return Ok(false);
        }
        // Each store's value, and the store, per lane.
        let vec = Self::vectors_pay(stores.iter().map(|s| &s.3), (stores.len() as f32, stores.len() as f32 * 0.5));
        let whole = self.b.create_block();
        let exit = self.b.create_block();
        let try_bytes = self.b.create_block();
        let rt = self.b.create_block();
        self.b.append_block_param(rt, types::I64);
        let lo = self.get(f, *from);
        let lo = self.coerce(lo, types::I64);
        let hi = self.get(f, *to);
        let hi = self.coerce(hi, types::I64);
        if words_ok {
            let mut refs = Vec::new();
            for (array, off, _, value) in stores {
                lane_refs(value, false, &mut refs);
                refs.push((*array, *off, true));
            }
            let layouts = singles.as_ref().map(singles_layouts).unwrap_or_default();
            let tries: Vec<Block> = layouts.iter().map(|_| self.b.create_block()).collect();
            self.lanes_guard(f, &refs, lo, hi, tries.first().copied().unwrap_or(try_bytes));
            self.store_loop(f, stores, false, vec, lo, hi, rt, exit);
            for (k, arrays) in layouts.iter().enumerate() {
                self.b.switch_to_block(tries[k]);
                self.singles_guard(f, &refs, arrays, lo, hi, tries.get(k + 1).copied().unwrap_or(try_bytes));
                self.store_loop(f, stores, false, vec, lo, hi, rt, exit);
                self.lane_singles.clear();
            }
        } else {
            self.b.ins().jump(try_bytes, &[]);
        }
        self.b.switch_to_block(try_bytes);
        if bytes_ok {
            self.bytes_guard(f, &reads, lo, hi, whole);
            self.bytes_store_guard(f, stores, lo, hi, whole);
            self.store_loop(f, stores, true, vec, lo, hi, rt, exit);
            self.lane_bytes.clear();
        } else {
            self.b.ins().jump(whole, &[]);
        }
        // An access the guard could not show in place: the whole op there.
        self.b.switch_to_block(whole);
        self.b.ins().jump(rt, &[lo.into()]);
        // The runtime's lane code from lane `at` on: one call for every
        // way out of the native loop, as a copy of the op is long.
        // done(stop): where the lanes stopped (`VecLoop::stop`).
        let done = self.b.create_block();
        self.b.append_block_param(done, types::I64);
        self.b.switch_to_block(rt);
        let at = self.b.block_params(rt)[0];
        let (ran, _) = self.vector_lanes_at(f, inst, Some(at));
        self.drop_views();
        self.b.ins().jump(done, &[ran.into()]);
        self.b.switch_to_block(exit);
        self.b.ins().jump(done, &[hi.into()]);
        self.b.switch_to_block(done);
        let ran = self.b.block_params(done)[0];
        let zero = self.b.ins().iconst(types::I64, 0);
        self.set(f, *dest, zero);
        if let Some(p) = pos {
            self.set(f, *p, zero);
        }
        if let Some(s) = stop {
            self.set(f, *s, ran);
        }
        Ok(true)
    }

    /// In front of [`Self::native_store`]'s loop over bytes, after
    /// [`Self::bytes_guard`]: each store's array holds packed bytes, and
    /// every lane `lo .. hi` stores in them, or branch to `fail`. Their
    /// bytes go into [`Self::lane_bytes`].
    fn bytes_store_guard(&mut self, f: &MirFunc, stores: &[(ValueId, ValueId, u8, compiler::native_mir::VecExpr)], lo: cranelift_codegen::ir::Value, hi: cranelift_codegen::ir::Value, fail: Block) {
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        for (array, off, _, _) in stores {
            let a = self.get(f, *array);
            let a = self.coerce(a, types::I64);
            let (kind_b, tag_b, go) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
            self.b.ins().brif(a, kind_b, &[], fail, &[]);
            self.b.switch_to_block(kind_b);
            let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
            let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
            self.b.ins().brif(is, tag_b, &[], fail, &[]);
            self.b.switch_to_block(tag_b);
            let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
            let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
            let ptr = self.b.ins().load(types::I64, t, a, l.bytes_ptr_at as i32);
            let len = self.b.ins().load(types::I64, t, a, l.bytes_len_at as i32);
            let o = self.get(f, *off);
            let o = self.coerce(o, types::I64);
            let (first, of1) = self.b.ins().sadd_overflow(lo, o);
            let (last, of2) = self.b.ins().sadd_overflow(hi, o);
            let of = self.b.ins().bor(of1, of2);
            let fine = self.b.ins().icmp_imm_s(IntCC::Equal, of, 0);
            let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
            let le = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, last, len);
            let x = self.b.ins().band(is, fine);
            let y = self.b.ins().band(ge, le);
            let all = self.b.ins().band(x, y);
            self.b.ins().brif(all, go, &[], fail, &[]);
            self.b.switch_to_block(go);
            self.lane_bytes.insert(*array, ptr);
        }
    }

    /// [`Self::native_store`]'s loop for one layout, after its guard: word
    /// arrays through their views, or (`bytes`) packed bytes through
    /// [`Self::lane_bytes`]. Blocks on vectors when `vec`, else one lane at
    /// a time, to `exit`. A trap, and over bytes a value that is no byte,
    /// goes to `rt`, the runtime's lane code from its lane on.
    #[allow(clippy::too_many_arguments)]
    fn store_loop(
        &mut self,
        f: &MirFunc,
        stores: &[(ValueId, ValueId, u8, compiler::native_mir::VecExpr)],
        bytes: bool,
        vec: bool,
        lo: cranelift_codegen::ir::Value,
        hi: cranelift_codegen::ir::Value,
        rt: Block,
        exit: Block,
    ) {
        use common::dense;
        // vhead(p): a whole block left? vbody: the block on vectors.
        // lp(p, stop): one lane at a time up to `stop`; after(p): on to
        // the next block, or out at `hi`.
        let vhead = self.b.create_block();
        self.b.append_block_param(vhead, types::I64);
        let vbody = self.b.create_block();
        let lp = self.b.create_block();
        self.b.append_block_param(lp, types::I64);
        self.b.append_block_param(lp, types::I64);
        let body = self.b.create_block();
        let after = self.b.create_block();
        self.b.append_block_param(after, types::I64);
        let slow = self.b.create_block();
        let limit = self.vec_block_limit(hi);
        self.b.ins().jump(vhead, &[lo.into()]);

        self.b.switch_to_block(vhead);
        let p = self.b.block_params(vhead)[0];
        if !vec {
            self.b.ins().jump(lp, &[p.into(), hi.into()]);
        } else {
            let fits = self.vec_block_fits(p, limit);
            self.b.ins().brif(fits, vbody, &[], lp, &[p.into(), hi.into()]);
            self.b.switch_to_block(vbody);
            let mut bad = VecBad::default();
            self.vec_bytes.clear();
            let mut values = Vec::with_capacity(stores.len() * 4);
            for (_, _, ty, value) in stores {
                let want = if *ty == dense::TY_F64 { types::F64X2 } else { types::I64X2 };
                for half in 0..VEC_BLOCK / VEC_LANES {
                    let lp0 = self.b.ins().iadd_imm_s(p, half * VEC_LANES);
                    let at = VecAt { p0: p, half: half as usize, p: lp0 };
                    let x = self.vlane(f, value, at, &mut bad);
                    values.push(self.vcoerce(x, want));
                }
            }
            if bytes {
                // A value that is no byte stores one lane at a time.
                let mut any = values[0];
                for &v in &values[1..] {
                    any = self.b.ins().bor(any, v);
                }
                let h = self.b.ins().ushr_imm_u(any, 8);
                bad.nonzero(self, h);
            }
            // A value that is no single stores one lane at a time (where
            // the runtime moves the array to words).
            let quarters = VEC_BLOCK as usize / VEC_LANES as usize;
            for ((array, _, _, _), w) in stores.iter().zip(values.chunks(quarters)) {
                if self.lane_singles.contains_key(array) {
                    for &v in w {
                        let d = self.b.ins().fvdemote(v);
                        let back = self.b.ins().fvpromote_low(d);
                        let (back, v) = (self.vcoerce(back, types::I64X2), self.vcoerce(v, types::I64X2));
                        let x = self.b.ins().bxor(back, v);
                        bad.nonzero(self, x);
                    }
                }
            }
            let stop = self.b.ins().iadd_imm_s(p, VEC_BLOCK);
            if let Some(trap) = bad.any(self) {
                let go = self.b.create_block();
                self.b.ins().brif(trap, lp, &[p.into(), stop.into()], go, &[]);
                self.b.switch_to_block(go);
            }
            for ((array, off, _, _), w) in stores.iter().zip(values.chunks(quarters)) {
                let o = self.get(f, *off);
                let o = self.coerce(o, types::I64);
                let i = self.b.ins().iadd(p, o);
                if let Some(&base) = self.lane_singles.get(array) {
                    let i = self.b.ins().ishl_imm_u(i, 2);
                    let at = self.b.ins().iadd(base, i);
                    for (k, &v) in w.iter().enumerate() {
                        let d = self.b.ins().fvdemote(v);
                        let d = self.vcoerce(d, types::I64X2);
                        let pair = self.b.ins().extractlane(d, 0);
                        self.b.ins().store(MemFlagsData::new().with_notrap(), pair, at, (k as i64 * VEC_LANES * 4) as i32);
                    }
                } else if bytes {
                    let w = self.vec_pack_bytes(w);
                    let at = self.b.ins().iadd(self.lane_bytes[array], i);
                    self.b.ins().store(MemFlagsData::new().with_notrap(), w, at, 0);
                } else {
                    let at = self.element(*array, i);
                    for (k, &v) in w.iter().enumerate() {
                        self.b.ins().store(MemFlagsData::new().with_notrap(), v, at, (k as i64 * VEC_LANES * 8) as i32);
                    }
                }
            }
            self.b.ins().jump(vhead, &[stop.into()]);
        }

        self.b.switch_to_block(lp);
        let p = self.b.block_params(lp)[0];
        let stop = self.b.block_params(lp)[1];
        let done = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, p, stop);
        self.b.ins().brif(done, after, &[p.into()], body, &[]);
        self.b.switch_to_block(body);
        self.lanes_checked = true;
        let mut values = Vec::with_capacity(stores.len());
        for (_, _, _, value) in stores {
            let x = self.lane(f, value, p, slow);
            values.push(self.coerce(x, types::I64));
        }
        self.lanes_checked = false;
        if bytes {
            let mut any = values[0];
            for &v in &values[1..] {
                any = self.b.ins().bor(any, v);
            }
            let no_byte = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, any, 255);
            let go = self.b.create_block();
            self.b.ins().brif(no_byte, slow, &[], go, &[]);
            self.b.switch_to_block(go);
        }
        // Into singles: the single of each value, or (no single) the lane on
        // the runtime.
        let mut singles = Vec::with_capacity(stores.len());
        for ((array, _, _, _), &w) in stores.iter().zip(&values) {
            singles.push(if self.lane_singles.contains_key(array) {
                let x = self.coerce(w, types::F64);
                let d = self.b.ins().fdemote(types::F32, x);
                let back = self.b.ins().fpromote(types::F64, d);
                let back = self.coerce(back, types::I64);
                let no_single = self.b.ins().icmp(IntCC::NotEqual, back, w);
                let go = self.b.create_block();
                self.b.ins().brif(no_single, slow, &[], go, &[]);
                self.b.switch_to_block(go);
                Some(d)
            } else {
                None
            });
        }
        for (((array, off, _, _), w), single) in stores.iter().zip(values).zip(singles) {
            let o = self.get(f, *off);
            let o = self.coerce(o, types::I64);
            let i = self.b.ins().iadd(p, o);
            if let Some(d) = single {
                let i = self.b.ins().ishl_imm_u(i, 2);
                let at = self.b.ins().iadd(self.lane_singles[array], i);
                self.b.ins().store(MemFlagsData::trusted(), d, at, 0);
            } else if bytes {
                let at = self.b.ins().iadd(self.lane_bytes[array], i);
                self.b.ins().istore8(MemFlagsData::trusted(), w, at, 0);
            } else {
                let at = self.element(*array, i);
                self.b.ins().store(MemFlagsData::trusted(), w, at, 0);
            }
        }
        let p1 = self.b.ins().iadd_imm_s(p, 1);
        self.b.ins().jump(lp, &[p1.into(), stop.into()]);
        self.b.switch_to_block(after);
        let q = self.b.block_params(after)[0];
        let end = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, q, hi);
        self.b.ins().brif(end, exit, &[], vhead, &[q.into()]);
        // A trap in lane `p`: the runtime's lane code from `p` on.
        self.b.switch_to_block(slow);
        self.b.ins().jump(rt, &[p.into()]);
    }

    /// In front of a native vector loop up to `hi`: the bound below which
    /// a block may start, so that its lanes `p .. p + VEC_BLOCK` are all
    /// below `hi` ([`Self::vec_block_fits`]). Near `i64::MIN` no block fits.
    fn vec_block_limit(&mut self, hi: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let room = self.b.ins().iconst(types::I64, VEC_BLOCK - 1);
        let (limit, under) = self.b.ins().ssub_overflow(hi, room);
        let min = self.b.ins().iconst(types::I64, i64::MIN);
        self.b.ins().select(under, min, limit)
    }

    /// Whether a block starting at `p` fits below the loop's bound (an
    /// `i8`), given [`Self::vec_block_limit`]'s `limit`.
    fn vec_block_fits(&mut self, p: cranelift_codegen::ir::Value, limit: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        self.b.ins().icmp(IntCC::SignedLessThan, p, limit)
    }

    /// A `VecLoop` push (`out.push(value(p))` for each lane, in order) as a
    /// native loop. Two layouts run in place: `out` and every array the
    /// body reads hold words (`int` / `float` lanes), or `out` holds packed
    /// bytes and every source is a string or packed bytes (`int` lanes
    /// that are bytes: [`Self::lane_bytes`]). A block of [`VEC_BLOCK`] lanes
    /// computes its values on vectors, then appends them in one store when
    /// `out` has room for them (and, for bytes, each value is one). A block
    /// with a lane that would trap, a value that is no byte, a full `out`,
    /// and the last lanes push one lane at a time through the runtime's
    /// push, which grows `out`. A trap leaves the pushes before it and runs
    /// the rest, from that lane, on the runtime's lane code; any other
    /// layout runs the whole op there. `false`: not such a loop.
    fn native_push(&mut self, f: &MirFunc, inst: &MirInst) -> Result<bool, String> {
        use common::dense;
        use compiler::native_mir::VecLoopKind;
        let MirInst::VecLoop { dest, pos, stop, from, to, kind: VecLoopKind::Push { out, ty, value } } = inst else {
            return Ok(false);
        };
        if !matches!(*ty, dense::TY_I64 | dense::TY_F64) || pos.is_some_and(|p| value_used(f, p)) {
            return Ok(false);
        }
        // The same value each lane: MIR fills that in one host call
        // (`vec_fill`), and the loop it keeps runs only where the fill did
        // not apply. The runtime takes it there; native code for it would
        // only grow the function.
        if !lane_varies(value) {
            return Ok(false);
        }
        let mut reads = Vec::new();
        lane_refs(value, false, &mut reads);
        let words_ok = self.lanes_native(value, 0);
        // Bytes: every source can be read as bytes, every lane is an int.
        let bytes_ok = *ty == dense::TY_I64 && reads.iter().all(|&(a, _, _)| self.str_views.contains_key(&a)) && self.lanes_native_bytes(value, 0);
        if !words_ok && !bytes_ok {
            return Ok(false);
        }
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let lo = self.get(f, *from);
        let lo = self.coerce(lo, types::I64);
        let hi = self.get(f, *to);
        let hi = self.coerce(hi, types::I64);
        let a = self.get(f, *out);
        let a = self.coerce(a, types::I64);
        let whole = self.b.create_block();
        let exit = self.b.create_block();
        let rt = self.b.create_block();
        self.b.append_block_param(rt, types::I64);
        // `out`'s layout: words, packed bytes, or anything else (the runtime).
        let (kind_b, tag_b, words_b, bytes_b) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().brif(a, kind_b, &[], whole, &[]);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        self.b.ins().brif(is, tag_b, &[], whole, &[]);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is_words = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        let is_bytes = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
        let other = self.b.create_block();
        self.b.ins().brif(is_words, words_b, &[], other, &[]);
        self.b.switch_to_block(other);
        self.b.ins().brif(is_bytes, bytes_b, &[], whole, &[]);
        let vec = Self::vectors_pay([value], (4.0, 1.0));
        for bytes in [false, true] {
            self.b.switch_to_block(if bytes { bytes_b } else { words_b });
            if (bytes && !bytes_ok) || (!bytes && !words_ok) {
                self.b.ins().jump(whole, &[]);
                continue;
            }
            if bytes {
                self.bytes_guard(f, &reads, lo, hi, whole);
            } else {
                self.lanes_guard(f, &reads, lo, hi, whole);
            }
            self.push_loop(f, value, a, bytes, vec, lo, hi, rt, exit);
            self.lane_bytes.clear();
        }
        // An access the guard could not show in place: the whole op there.
        self.b.switch_to_block(whole);
        self.b.ins().jump(rt, &[lo.into()]);
        // The runtime's lane code from lane `at` on: one call for every
        // way out of the native loop, as a copy of the op is long.
        // done(stop): where the lanes stopped (`VecLoop::stop`).
        let done = self.b.create_block();
        self.b.append_block_param(done, types::I64);
        self.b.switch_to_block(rt);
        let at = self.b.block_params(rt)[0];
        let (ran, _) = self.vector_lanes_at(f, inst, Some(at));
        self.b.ins().jump(done, &[ran.into()]);
        self.b.switch_to_block(exit);
        self.b.ins().jump(done, &[hi.into()]);
        self.b.switch_to_block(done);
        let ran = self.b.block_params(done)[0];
        // A push keeps the array's identity; its storage may have moved.
        self.drop_views();
        self.set(f, *dest, a);
        if let Some(p) = pos {
            let zero = self.b.ins().iconst(types::I64, 0);
            self.set(f, *p, zero);
        }
        if let Some(s) = stop {
            self.set(f, *s, ran);
        }
        Ok(true)
    }

    /// [`Self::native_push`]'s loop for one layout of `out` (`a`), after its
    /// guard, to `exit` (or `rt`, the runtime's lane code from a lane on).
    /// With `vec`, blocks of [`VEC_BLOCK`] lanes append on
    /// vectors into room `out` already has, its length kept in a register
    /// and stored when the run ends; with too little room, `out` grows
    /// first ([`coil_native_array_reserve`]: to twice its
    /// length at most, so a loop that traps early does not take room for
    /// all its lanes). A block that would trap (for bytes, or hold a value
    /// that is no byte) and the last lanes push one lane at a time through
    /// the runtime's push.
    #[allow(clippy::too_many_arguments)]
    fn push_loop(
        &mut self,
        f: &MirFunc,
        value: &compiler::native_mir::VecExpr,
        a: cranelift_codegen::ir::Value,
        bytes: bool,
        vec: bool,
        lo: cranelift_codegen::ir::Value,
        hi: cranelift_codegen::ir::Value,
        rt: Block,
        exit: Block,
    ) {
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let float = !bytes && Self::lane_is_float(value);
        let vty = if float { types::F64X2 } else { types::I64X2 };
        let (len_at, cap_at, ptr_at) = if bytes { (l.bytes_len_at, l.bytes_cap_at, l.bytes_ptr_at) } else { (l.len_at, l.cap_at, l.ptr_at) };
        let lp = self.b.create_block();
        self.b.append_block_param(lp, types::I64);
        self.b.append_block_param(lp, types::I64);
        let body = self.b.create_block();
        let after = self.b.create_block();
        self.b.append_block_param(after, types::I64);
        let slow = self.b.create_block();
        // enter(p): a run of blocks from lane `p`, or the last lanes.
        let enter = self.b.create_block();
        self.b.append_block_param(enter, types::I64);
        if !vec {
            self.b.ins().jump(lp, &[lo.into(), hi.into()]);
        } else {
            self.b.ins().jump(enter, &[lo.into()]);
            self.b.switch_to_block(enter);
            let p = self.b.block_params(enter)[0];
            let (blocks, room_b, grow, run) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
            for _ in 0..2 {
                self.b.append_block_param(run, types::I64);
            }
            let (rbody, rbad, rdone) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
            for blk in [rbad, rdone] {
                self.b.append_block_param(blk, types::I64);
                self.b.append_block_param(blk, types::I64);
            }
            // A whole block left, and `out` still in this layout (a value
            // that is no byte, pushed one lane at a time, turns bytes into
            // words).
            let (rest, of) = self.b.ins().ssub_overflow(hi, p);
            let one = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, rest, VEC_BLOCK);
            let fine = self.b.ins().icmp_imm_s(IntCC::Equal, of, 0);
            let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
            let want = if bytes { l.bytes_tag } else { l.words_tag };
            let same = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(want));
            let go = self.b.ins().band(one, fine);
            let go = self.b.ins().band(go, same);
            self.b.ins().brif(go, blocks, &[], lp, &[p.into(), hi.into()]);
            self.b.switch_to_block(blocks);
            let len = self.b.ins().load(types::I64, t, a, len_at as i32);
            let cap = self.b.ins().load(types::I64, t, a, cap_at as i32);
            let room = self.b.ins().isub(cap, len);
            let has = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, room, VEC_BLOCK);
            self.b.ins().brif(has, room_b, &[], grow, &[]);
            // Room for `min(rest, max(len, 64))` more, then again from `p`.
            self.b.switch_to_block(grow);
            let floor = self.b.ins().iconst(types::I64, 64);
            let want_n = self.b.ins().smax(len, floor);
            let want_n = self.b.ins().smin(want_n, rest);
            let cx = self.cx();
            self.call_checked(self.array_reserve, &[cx, a, want_n]);
            self.b.ins().jump(enter, &[p.into()]);
            // A run while there is room: blocks start below `end - 7`.
            self.b.switch_to_block(room_b);
            let ptr = self.b.ins().load(types::I64, t, a, ptr_at as i32);
            let avail = self.b.ins().smin(room, rest);
            let end = self.b.ins().iadd(p, avail);
            let limit = self.b.ins().iadd_imm_s(end, -(VEC_BLOCK - 1));
            if !bytes {
                let one = self.b.ins().iconst(types::I8, 1);
                self.b.ins().store(t, one, a, l.refs_at as i32);
            }
            self.b.ins().jump(run, &[p.into(), len.into()]);
            self.b.switch_to_block(run);
            let (p, n) = (self.b.block_params(run)[0], self.b.block_params(run)[1]);
            let fits = self.vec_block_fits(p, limit);
            self.b.ins().brif(fits, rbody, &[], rdone, &[p.into(), n.into()]);
            self.b.switch_to_block(rbody);
            let (values, bad) = self.push_values(f, value, p, bytes, vty);
            if let Some(b) = bad.any(self) {
                let go = self.b.create_block();
                self.b.ins().brif(b, rbad, &[p.into(), n.into()], go, &[]);
                self.b.switch_to_block(go);
            }
            self.push_store(ptr, n, &values, bytes);
            let stop = self.b.ins().iadd_imm_s(p, VEC_BLOCK);
            let n2 = self.b.ins().iadd_imm_s(n, VEC_BLOCK);
            self.b.ins().jump(run, &[stop.into(), n2.into()]);
            // A block that would trap, or a value that is no byte: one lane
            // at a time, then on from the next block.
            self.b.switch_to_block(rbad);
            let (p, n) = (self.b.block_params(rbad)[0], self.b.block_params(rbad)[1]);
            self.b.ins().store(t, n, a, len_at as i32);
            let stop = self.b.ins().iadd_imm_s(p, VEC_BLOCK);
            self.b.ins().jump(lp, &[p.into(), stop.into()]);
            // Out of room or of whole blocks: on from `p`.
            self.b.switch_to_block(rdone);
            let (p, n) = (self.b.block_params(rdone)[0], self.b.block_params(rdone)[1]);
            self.b.ins().store(t, n, a, len_at as i32);
            self.b.ins().jump(enter, &[p.into()]);
        }
        // One lane at a time, through the runtime's push.
        self.b.switch_to_block(lp);
        let (p, stop) = (self.b.block_params(lp)[0], self.b.block_params(lp)[1]);
        let done = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, p, stop);
        self.b.ins().brif(done, after, &[p.into()], body, &[]);
        self.b.switch_to_block(body);
        self.lanes_checked = true;
        let x = self.lane(f, value, p, slow);
        self.lanes_checked = false;
        let x = self.coerce(x, types::I64);
        let cx = self.cx();
        self.call_checked(self.array_push, &[cx, a, x]);
        let p1 = self.b.ins().iadd_imm_s(p, 1);
        self.b.ins().jump(lp, &[p1.into(), stop.into()]);
        self.b.switch_to_block(after);
        let q = self.b.block_params(after)[0];
        let end = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, q, hi);
        if vec {
            self.b.ins().brif(end, exit, &[], enter, &[q.into()]);
        } else {
            self.b.ins().jump(exit, &[]);
            let _ = end;
        }
        // A trap in lane `p`: the runtime's lane code from `p` on.
        self.b.switch_to_block(slow);
        self.b.ins().jump(rt, &[p.into()]);
    }

    /// [`Self::push_loop`]'s values of the block from lane `p`, four
    /// vectors of `vty`, and what would trap (for bytes, also a value that
    /// is no byte: it goes through the runtime's push).
    fn push_values(&mut self, f: &MirFunc, value: &compiler::native_mir::VecExpr, p: cranelift_codegen::ir::Value, bytes: bool, vty: Type) -> (Vec<cranelift_codegen::ir::Value>, VecBad) {
        let mut bad = VecBad::default();
        self.vec_bytes.clear();
        let mut values = Vec::new();
        for half in 0..VEC_BLOCK / VEC_LANES {
            let lp0 = self.b.ins().iadd_imm_s(p, half * VEC_LANES);
            let at = VecAt { p0: p, half: half as usize, p: lp0 };
            let x = self.vlane(f, value, at, &mut bad);
            values.push(self.vcoerce(x, vty));
        }
        if bytes {
            let mut any = values[0];
            for &v in &values[1..] {
                any = self.b.ins().bor(any, v);
            }
            let h = self.b.ins().ushr_imm_u(any, 8);
            bad.nonzero(self, h);
        }
        (values, bad)
    }

    /// Append a block's values at element `len` of `out`'s storage `ptr`,
    /// which has room for them; the caller sets the length (and, for
    /// words, marks the array as a store does).
    fn push_store(&mut self, ptr: cranelift_codegen::ir::Value, len: cranelift_codegen::ir::Value, values: &[cranelift_codegen::ir::Value], bytes: bool) {
        if bytes {
            let w = self.vec_pack_bytes(values);
            let at = self.b.ins().iadd(ptr, len);
            self.b.ins().store(MemFlagsData::new().with_notrap(), w, at, 0);
        } else {
            let off = self.b.ins().ishl_imm_u(len, 3);
            let at = self.b.ins().iadd(ptr, off);
            for (k, &v) in values.iter().enumerate() {
                self.b.ins().store(MemFlagsData::new().with_notrap(), v, at, (k as i64 * VEC_LANES * 8) as i32);
            }
        }
    }

    /// The low byte of each lane of four `i64x2` (lanes in order) as one
    /// `i64`: eight bytes, the first lane lowest. Each vector moves its two
    /// bytes into place on its own (a `swizzle`, `pshufb` on x64; a
    /// two-operand `shuffle` may take AVX-512, which valgrind cannot run).
    fn vec_pack_bytes(&mut self, v: &[cranelift_codegen::ir::Value]) -> cranelift_codegen::ir::Value {
        let mut out = None;
        for (k, &x) in v.iter().enumerate() {
            let b = self.vcoerce(x, types::I8X16);
            // Bytes 0 and 8 to `2k` and `2k + 1`; an index past 15 is a 0.
            let mut lanes = [0x80u8; 16];
            lanes[2 * k] = 0;
            lanes[2 * k + 1] = 8;
            let c = self.b.func.dfg.constants.insert(cranelift_codegen::ir::ConstantData::from(lanes.to_vec()));
            let mask = self.b.ins().vconst(types::I8X16, c);
            let y = self.b.ins().swizzle(b, mask);
            out = Some(match out {
                None => y,
                Some(o) => self.b.ins().bor(o, y),
            });
        }
        let z = self.vcoerce(out.expect("four vectors"), types::I64X2);
        self.b.ins().extractlane(z, 0)
    }

    /// In front of a native lane loop over bytes: each source's bytes
    /// ([`Self::stream_bytes`], a string or packed bytes) into
    /// [`Self::lane_bytes`], and a check that every read of every lane
    /// `lo .. hi` is in them, or branch to `fail`.
    fn bytes_guard(&mut self, f: &MirFunc, reads: &[(ValueId, ValueId, bool)], lo: cranelift_codegen::ir::Value, hi: cranelift_codegen::ir::Value, fail: Block) {
        self.lane_bytes.clear();
        let mut all = self.b.ins().iconst(types::I8, 1);
        let mut seen = HashMap::default();
        for &(array, off, _) in reads {
            let (_, len) = match seen.get(&array) {
                Some(&x) => x,
                None => {
                    let (p, n, known) = self.stream_bytes(f, array);
                    let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, known, 0);
                    all = self.b.ins().band(all, ok);
                    self.lane_bytes.insert(array, p);
                    seen.insert(array, (p, n));
                    (p, n)
                }
            };
            let o = self.get(f, off);
            let o = self.coerce(o, types::I64);
            let (first, of1) = self.b.ins().sadd_overflow(lo, o);
            let (last, of2) = self.b.ins().sadd_overflow(hi, o);
            let of = self.b.ins().bor(of1, of2);
            let fine = self.b.ins().icmp_imm_s(IntCC::Equal, of, 0);
            let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
            let le = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, last, len);
            let x = self.b.ins().band(fine, ge);
            let x = self.b.ins().band(x, le);
            all = self.b.ins().band(all, x);
        }
        let go = self.b.create_block();
        self.b.ins().brif(all, go, &[], fail, &[]);
        self.b.switch_to_block(go);
    }

    /// Whether `e` lowers to native lane code over bytes: int lanes only,
    /// every load an int load (of a byte source), the kinds [`Self::lane`] knows.
    fn lanes_native_bytes(&self, e: &compiler::native_mir::VecExpr, depth: u32) -> bool {
        use common::dense;
        use compiler::native_mir::VecExpr;
        if depth > 32 || Self::lane_is_float(e) {
            return false;
        }
        match e {
            VecExpr::Splat { ty, .. } => *ty == dense::TY_I64,
            VecExpr::Index => true,
            VecExpr::Load { ty, .. } => *ty == dense::TY_I64,
            VecExpr::Bin { lhs, rhs, .. } => self.lanes_native_shape(e) && self.lanes_native_bytes(lhs, depth + 1) && self.lanes_native_bytes(rhs, depth + 1),
            VecExpr::Unary { src, .. } => self.lanes_native_shape(e) && self.lanes_native_bytes(src, depth + 1),
            VecExpr::Select { mask, then, els } => {
                self.lanes_native_bytes(mask, depth + 1) && self.lanes_native_bytes(then, depth + 1) && self.lanes_native_bytes(els, depth + 1)
            }
            VecExpr::Fma { .. } => false,
        }
    }

    /// Whether the lanes of `e` are floats.
    fn lane_is_float(e: &compiler::native_mir::VecExpr) -> bool {
        use common::{dense, simd};
        use compiler::native_mir::VecExpr;
        match e {
            VecExpr::Splat { ty, .. } | VecExpr::Load { ty, .. } | VecExpr::Fma { ty, .. } => *ty == dense::TY_F64,
            VecExpr::Index => false,
            VecExpr::Bin { kind, .. } => matches!(*kind, simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64),
            VecExpr::Unary { kind, .. } => matches!(*kind, simd::FNEG | simd::I2F | simd::ROUND32),
            VecExpr::Select { then, .. } => Self::lane_is_float(then),
        }
    }

    /// Whether [`Self::lane`] knows the op of `e` itself (a `Bin` or `Unary`
    /// kind), whatever its operands.
    fn lanes_native_shape(&self, e: &compiler::native_mir::VecExpr) -> bool {
        use common::simd;
        use compiler::native_mir::VecExpr;
        match e {
            VecExpr::Bin { kind, .. } => {
                matches!(
                    *kind,
                    simd::IADD64 | simd::ISUB64 | simd::IMUL64 | simd::IDIV64 | simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 | simd::IAND64 | simd::IOR64 | simd::IXOR64
                ) || (simd::ICMP..simd::ICMP + 6).contains(kind)
                    || (simd::FCMP..simd::FCMP + 6).contains(kind)
            }
            VecExpr::Unary { kind, .. } => matches!(*kind, simd::INEG | simd::FNEG | simd::I2F | simd::F2I | simd::ROUND32),
            _ => true,
        }
    }

    /// In front of a native lane loop over lanes `lo .. hi`: take each
    /// array's view and check that every access `(array, off, store)` of
    /// every lane is in it (a store's through a plain view), or branch to
    /// `fail`. The loop's body then reads and stores in place unchecked.
    fn lanes_guard(&mut self, f: &MirFunc, refs: &[(ValueId, ValueId, bool)], lo: cranelift_codegen::ir::Value, hi: cranelift_codegen::ir::Value, fail: Block) {
        let mut seen = HashSet::default();
        for &(array, _, _) in refs {
            if seen.insert(array) {
                self.ensure_view(f, array);
            }
        }
        let mut all = self.b.ins().iconst(types::I8, 1);
        for &(array, off, store) in refs {
            let ViewVars { ok, words, .. } = self.views[&array];
            let ok = self.b.use_var(ok);
            let len = self.b.use_var(words);
            let has = if store {
                self.b.ins().icmp_imm_s(IntCC::Equal, ok, VIEW_PLAIN as i64)
            } else {
                self.view_known(ok)
            };
            let o = self.get(f, off);
            let o = self.coerce(o, types::I64);
            let (first, of1) = self.b.ins().sadd_overflow(lo, o);
            let (last, of2) = self.b.ins().sadd_overflow(hi, o);
            let of = self.b.ins().bor(of1, of2);
            let fine = self.b.ins().icmp_imm_s(IntCC::Equal, of, 0);
            let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
            let le = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, last, len);
            let a = self.b.ins().band(has, fine);
            let b = self.b.ins().band(ge, le);
            let c = self.b.ins().band(a, b);
            all = self.b.ins().band(all, c);
        }
        let go = self.b.create_block();
        self.b.ins().brif(all, go, &[], fail, &[]);
        self.b.switch_to_block(go);
    }

    /// The arrays a lane op may take as singles when their storage is
    /// `f32` ([`VIEW_SINGLES`]): those it only loads and stores
    /// `float` lanes of. `None` when there are none.
    fn singles_arrays<'e>(
        &self,
        exprs: impl IntoIterator<Item = &'e compiler::native_mir::VecExpr>,
        stores: &[(ValueId, ValueId, u8, compiler::native_mir::VecExpr)],
    ) -> Option<HashSet<ValueId>> {
        use common::dense;
        let mut tys = Vec::new();
        for e in exprs {
            lane_load_tys(e, &mut tys);
        }
        for (array, _, ty, value) in stores {
            lane_load_tys(value, &mut tys);
            tys.push((*array, *ty));
        }
        let (mut float, mut int) = (HashSet::default(), HashSet::default());
        for (a, t) in tys {
            if t == dense::TY_F64 {
                float.insert(a);
            } else {
                int.insert(a);
            }
        }
        let s: HashSet<ValueId> = float.difference(&int).copied().collect();
        (!s.is_empty()).then_some(s)
    }

    /// [`Self::lanes_guard`] for a loop that takes `singles` as singles:
    /// each of those in its singles view, every other array in its word
    /// view, every access `(array, off, store)` of every lane `lo .. hi`
    /// in it, or branch to `fail`. Their singles go into
    /// [`Self::lane_singles`].
    #[allow(clippy::too_many_arguments)]
    fn singles_guard(
        &mut self,
        f: &MirFunc,
        refs: &[(ValueId, ValueId, bool)],
        singles: &HashSet<ValueId>,
        lo: cranelift_codegen::ir::Value,
        hi: cranelift_codegen::ir::Value,
        fail: Block,
    ) {
        let mut seen = HashSet::default();
        for &(array, _, _) in refs {
            if seen.insert(array) {
                self.ensure_view(f, array);
            }
        }
        let mut all = self.b.ins().iconst(types::I8, 1);
        for &(array, off, store) in refs {
            let v = self.views[&array];
            let ok = self.b.use_var(v.ok);
            let len = self.b.use_var(if singles.contains(&array) { v.singles } else { v.words });
            let has = if singles.contains(&array) {
                self.b.ins().icmp_imm_s(IntCC::Equal, ok, VIEW_SINGLES as i64)
            } else if store {
                self.b.ins().icmp_imm_s(IntCC::Equal, ok, VIEW_PLAIN as i64)
            } else {
                self.view_known(ok)
            };
            let o = self.get(f, off);
            let o = self.coerce(o, types::I64);
            let (first, of1) = self.b.ins().sadd_overflow(lo, o);
            let (last, of2) = self.b.ins().sadd_overflow(hi, o);
            let of = self.b.ins().bor(of1, of2);
            let fine = self.b.ins().icmp_imm_s(IntCC::Equal, of, 0);
            let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
            let le = self.b.ins().icmp(IntCC::SignedLessThanOrEqual, last, len);
            let a = self.b.ins().band(has, fine);
            let b = self.b.ins().band(ge, le);
            let c = self.b.ins().band(a, b);
            all = self.b.ins().band(all, c);
        }
        let go = self.b.create_block();
        self.b.ins().brif(all, go, &[], fail, &[]);
        self.b.switch_to_block(go);
        self.lane_singles.clear();
        let mut arrays: Vec<_> = seen.into_iter().filter(|a| singles.contains(a)).collect();
        arrays.sort_unstable();
        for array in arrays {
            let ptr = self.views[&array].ptr;
            let p = self.b.use_var(ptr);
            self.lane_singles.insert(array, p);
        }
    }

    /// Whether every node of `e` lowers to native lane code: word loads of
    /// arrays with a view, and the kinds [`Self::lane`] knows.
    fn lanes_native(&self, e: &compiler::native_mir::VecExpr, depth: u32) -> bool {
        use compiler::native_mir::VecExpr;
        use common::{dense, simd};
        if depth > 32 {
            return false;
        }
        match e {
            VecExpr::Splat { ty, .. } => matches!(*ty, dense::TY_I64 | dense::TY_F64),
            VecExpr::Index => true,
            VecExpr::Load { array, ty, .. } => matches!(*ty, dense::TY_I64 | dense::TY_F64) && self.views.contains_key(array),
            VecExpr::Bin { kind, lhs, rhs } => {
                let known = matches!(
                    *kind,
                    simd::IADD64 | simd::ISUB64 | simd::IMUL64 | simd::IDIV64 | simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 | simd::IAND64 | simd::IOR64 | simd::IXOR64
                ) || (simd::ICMP..simd::ICMP + 6).contains(kind)
                    || (simd::FCMP..simd::FCMP + 6).contains(kind);
                known && self.lanes_native(lhs, depth + 1) && self.lanes_native(rhs, depth + 1)
            }
            VecExpr::Unary { kind, src } => matches!(*kind, simd::INEG | simd::FNEG | simd::I2F | simd::F2I | simd::ROUND32) && self.lanes_native(src, depth + 1),
            VecExpr::Select { mask, then, els } => {
                self.lanes_native(mask, depth + 1) && self.lanes_native(then, depth + 1) && self.lanes_native(els, depth + 1)
            }
            VecExpr::Fma { ty, a, b, c } => {
                matches!(*ty, dense::TY_I64 | dense::TY_F64) && self.lanes_native(a, depth + 1) && self.lanes_native(b, depth + 1) && self.lanes_native(c, depth + 1)
            }
        }
    }

    /// Lane `p` of `e` (an `i64` or `f64` value); a trap or a load outside
    /// its view jumps to `slow`.
    fn lane(&mut self, f: &MirFunc, e: &compiler::native_mir::VecExpr, p: cranelift_codegen::ir::Value, slow: Block) -> cranelift_codegen::ir::Value {
        use compiler::native_mir::VecExpr;
        use common::{dense, simd};
        let int = |me: &mut Self, v| me.coerce(v, types::I64);
        let flt = |me: &mut Self, v| me.coerce(v, types::F64);
        match e {
            VecExpr::Splat { v, ty } => {
                let x = self.get(f, *v);
                self.coerce(x, if *ty == dense::TY_F64 { types::F64 } else { types::I64 })
            }
            VecExpr::Index => p,
            VecExpr::Load { array, off, .. } if self.lanes_checked && self.lane_singles.contains_key(array) => {
                let o = self.get(f, *off);
                let o = int(self, o);
                let i = self.b.ins().iadd(p, o);
                let i = self.b.ins().ishl_imm_u(i, 2);
                let addr = self.b.ins().iadd(self.lane_singles[array], i);
                let x = self.b.ins().load(types::F32, MemFlagsData::trusted(), addr, 0);
                self.b.ins().fpromote(types::F64, x)
            }
            VecExpr::Load { array, off, .. } if self.lanes_checked && self.lane_bytes.contains_key(array) => {
                let o = self.get(f, *off);
                let o = int(self, o);
                let i = self.b.ins().iadd(p, o);
                let addr = self.b.ins().iadd(self.lane_bytes[array], i);
                self.b.ins().uload8(types::I64, MemFlagsData::new().with_notrap(), addr, 0)
            }
            VecExpr::Load { array, off, ty } if self.lanes_checked => {
                let o = self.get(f, *off);
                let o = int(self, o);
                let i = self.b.ins().iadd(p, o);
                let at = self.element(*array, i);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                if *ty == dense::TY_F64 { flt(self, w) } else { w }
            }
            VecExpr::Load { array, off, ty } => {
                let o = self.get(f, *off);
                let o = int(self, o);
                let (i, of) = self.b.ins().sadd_overflow(p, o);
                self.leave_if(of, slow);
                let (fast, out, _join) = self.in_view(f, *array, i, false);
                self.b.switch_to_block(out);
                self.b.ins().jump(slow, &[]);
                self.b.switch_to_block(fast);
                let at = self.element(*array, i);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                if *ty == dense::TY_F64 { flt(self, w) } else { w }
            }
            VecExpr::Bin { kind, lhs, rhs } => {
                let a = self.lane(f, lhs, p, slow);
                let c = self.lane(f, rhs, p, slow);
                match *kind {
                    simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 => {
                        let (a, c) = (flt(self, a), flt(self, c));
                        match *kind {
                            simd::FADD64 => self.b.ins().fadd(a, c),
                            simd::FSUB64 => self.b.ins().fsub(a, c),
                            simd::FMUL64 => self.b.ins().fmul(a, c),
                            _ => self.b.ins().fdiv(a, c),
                        }
                    }
                    k if (simd::FCMP..simd::FCMP + 6).contains(&k) => {
                        let (a, c) = (flt(self, a), flt(self, c));
                        let t = self.lane_cmp(k - simd::FCMP, true, a, c);
                        self.b.ins().uextend(types::I64, t)
                    }
                    k => {
                        let (a, c) = (int(self, a), int(self, c));
                        match k {
                            simd::IADD64 => {
                                let (r, of) = self.b.ins().sadd_overflow(a, c);
                                self.leave_if(of, slow);
                                r
                            }
                            simd::ISUB64 => {
                                let (r, of) = self.b.ins().ssub_overflow(a, c);
                                self.leave_if(of, slow);
                                r
                            }
                            simd::IMUL64 => {
                                let (r, of) = self.b.ins().smul_overflow(a, c);
                                self.leave_if(of, slow);
                                r
                            }
                            simd::IDIV64 => {
                                let z = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                                self.leave_if(z, slow);
                                let m = self.b.ins().icmp_imm_s(IntCC::Equal, a, i64::MIN);
                                let n = self.b.ins().icmp_imm_s(IntCC::Equal, c, -1);
                                let both = self.b.ins().band(m, n);
                                self.leave_if(both, slow);
                                self.b.ins().sdiv(a, c)
                            }
                            simd::IAND64 => self.b.ins().band(a, c),
                            simd::IOR64 => self.b.ins().bor(a, c),
                            simd::IXOR64 => self.b.ins().bxor(a, c),
                            k => {
                                let t = self.lane_cmp(k - simd::ICMP, false, a, c);
                                self.b.ins().uextend(types::I64, t)
                            }
                        }
                    }
                }
            }
            // A single read from packed storage is already rounded.
            VecExpr::Unary { kind: simd::ROUND32, src } if self.lanes_checked && matches!(src.as_ref(), VecExpr::Load { array, .. } if self.lane_singles.contains_key(array)) => {
                self.lane(f, src, p, slow)
            }
            VecExpr::Unary { kind, src } => {
                let a = self.lane(f, src, p, slow);
                match *kind {
                    simd::INEG => {
                        let a = int(self, a);
                        let m = self.b.ins().icmp_imm_s(IntCC::Equal, a, i64::MIN);
                        self.leave_if(m, slow);
                        self.b.ins().ineg(a)
                    }
                    simd::FNEG => {
                        let a = flt(self, a);
                        self.b.ins().fneg(a)
                    }
                    simd::I2F => {
                        let a = int(self, a);
                        self.b.ins().fcvt_from_sint(types::F64, a)
                    }
                    simd::ROUND32 => {
                        let a = flt(self, a);
                        let s = self.b.ins().fdemote(types::F32, a);
                        self.b.ins().fpromote(types::F64, s)
                    }
                    _ => {
                        let a = flt(self, a);
                        self.b.ins().fcvt_to_sint_sat(types::I64, a)
                    }
                }
            }
            VecExpr::Select { mask, then, els } => {
                let m = self.lane(f, mask, p, slow);
                let m = int(self, m);
                let t = self.lane(f, then, p, slow);
                let e = self.lane(f, els, p, slow);
                let e = self.coerce(e, self.b.func.dfg.value_type(t));
                let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, m, 0);
                self.b.ins().select(c, t, e)
            }
            VecExpr::Fma { ty, a, b, c } => {
                let x = self.lane(f, a, p, slow);
                let y = self.lane(f, b, p, slow);
                let z = self.lane(f, c, p, slow);
                if *ty == dense::TY_F64 {
                    let (x, y, z) = (flt(self, x), flt(self, y), flt(self, z));
                    let m = self.b.ins().fmul(x, y);
                    self.b.ins().fadd(m, z)
                } else {
                    let (x, y, z) = (int(self, x), int(self, y), int(self, z));
                    let (m, of) = self.b.ins().smul_overflow(x, y);
                    self.leave_if(of, slow);
                    let (r, of) = self.b.ins().sadd_overflow(m, z);
                    self.leave_if(of, slow);
                    r
                }
            }
        }
    }

    /// `a pred b` on lanes (`dense::CMP_*`), signed for ints and IEEE for
    /// floats (a NaN compares unequal and unordered), as the runtime's lanes.
    fn lane_cmp(&mut self, pred: u8, float: bool, a: cranelift_codegen::ir::Value, b: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        use common::dense;
        if float {
            let cc = match pred {
                dense::CMP_LT => FloatCC::LessThan,
                dense::CMP_LE => FloatCC::LessThanOrEqual,
                dense::CMP_GT => FloatCC::GreaterThan,
                dense::CMP_GE => FloatCC::GreaterThanOrEqual,
                dense::CMP_EQ => FloatCC::Equal,
                _ => FloatCC::NotEqual,
            };
            self.b.ins().fcmp(cc, a, b)
        } else {
            let cc = match pred {
                dense::CMP_LT => IntCC::SignedLessThan,
                dense::CMP_LE => IntCC::SignedLessThanOrEqual,
                dense::CMP_GT => IntCC::SignedGreaterThan,
                dense::CMP_GE => IntCC::SignedGreaterThanOrEqual,
                dense::CMP_EQ => IntCC::Equal,
                _ => IntCC::NotEqual,
            };
            self.b.ins().icmp(cc, a, b)
        }
    }

    /// Whether every lane of `e` is `0` or `1` (a compare, or bit logic of
    /// such lanes), so a product with it is a mask and cannot overflow.
    fn lane_is_01(e: &compiler::native_mir::VecExpr) -> bool {
        use common::simd;
        use compiler::native_mir::VecExpr;
        match e {
            VecExpr::Bin { kind, lhs, rhs } => {
                (simd::ICMP..simd::ICMP + 6).contains(kind)
                    || (simd::FCMP..simd::FCMP + 6).contains(kind)
                    || (matches!(*kind, simd::IAND64 | simd::IOR64 | simd::IXOR64) && Self::lane_is_01(lhs) && Self::lane_is_01(rhs))
            }
            _ => false,
        }
    }

    /// Rough machine instructions per lane of `e`: run one lane at a time
    /// ([`Self::lane`]) and on vectors ([`Self::vlane`]). An op with no
    /// vector form runs per lane inside the vector and pays for taking its
    /// lanes out and back in; an int add checks overflow by bit logic
    /// instead of a flag. Invariants cost nothing in the loop.
    fn lane_cost(e: &compiler::native_mir::VecExpr) -> (f32, f32) {
        use common::simd;
        use compiler::native_mir::VecExpr;
        // Taking two lanes out of a vector and one back.
        const PER_LANE: f32 = 3.0;
        let (s, v) = match e {
            VecExpr::Splat { .. } => (0.0, 0.0),
            VecExpr::Index => (0.0, 1.0),
            VecExpr::Load { .. } => (1.0, 0.5),
            VecExpr::Bin { kind, lhs, rhs } => {
                let (a, b) = (Self::lane_cost(lhs), Self::lane_cost(rhs));
                let own = match *kind {
                    simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::IAND64 | simd::IOR64 | simd::IXOR64 => (1.0, 0.5),
                    simd::FDIV64 => (4.0, 2.0),
                    simd::IADD64 | simd::ISUB64 => (2.0, 2.5),
                    simd::IMUL64 if Self::lane_is_01(lhs) || Self::lane_is_01(rhs) => (2.0, 1.0),
                    simd::IMUL64 => (2.0, 2.0 + PER_LANE),
                    simd::IDIV64 => (8.0, 8.0 + PER_LANE),
                    _ => (2.0, 1.0),
                };
                (a.0 + b.0 + own.0, a.1 + b.1 + own.1)
            }
            VecExpr::Unary { kind, src } => {
                let a = Self::lane_cost(src);
                let own = match *kind {
                    simd::INEG => (2.0, 1.5),
                    simd::FNEG => (1.0, 0.5),
                    simd::I2F => (1.0, 1.5),
                    simd::ROUND32 => (2.0, 1.0),
                    _ => (4.0, 4.0 + PER_LANE),
                };
                (a.0 + own.0, a.1 + own.1)
            }
            VecExpr::Select { mask, then, els } => {
                let (m, t, x) = (Self::lane_cost(mask), Self::lane_cost(then), Self::lane_cost(els));
                (m.0 + t.0 + x.0 + 2.0, m.1 + t.1 + x.1 + 2.0)
            }
            VecExpr::Fma { ty, a, b, c } => {
                let (x, y, z) = (Self::lane_cost(a), Self::lane_cost(b), Self::lane_cost(c));
                let own = if *ty == common::dense::TY_F64 { (2.0, 1.0) } else { (4.0, 4.5 + PER_LANE) };
                (x.0 + y.0 + z.0 + own.0, x.1 + y.1 + z.1 + own.1)
            }
        };
        (s, v)
    }

    /// Whether a native lane loop computing `values` (and folding with
    /// `fold`: its own cost per lane, one lane at a time and on vectors)
    /// is cheaper on vectors: their loop's own work is shared by a block's
    /// [`VEC_BLOCK`] lanes, a scalar loop pays it per lane.
    fn vectors_pay<'e>(values: impl IntoIterator<Item = &'e compiler::native_mir::VecExpr>, fold: (f32, f32)) -> bool {
        // Compare, branch and step of the index, per iteration.
        const LOOP: f32 = 4.0;
        let (mut s, mut v) = (LOOP + fold.0, LOOP / VEC_BLOCK as f32 + fold.1);
        for e in values {
            let (a, b) = Self::lane_cost(e);
            s += a;
            v += b;
        }
        v < s
    }

    /// The vector type a lane value of scalar type `ty` takes: two lanes
    /// of 64 bits ([`VEC_LANES`]).
    fn vec_ty(ty: Type) -> Type {
        if ty == types::F64 { types::F64X2 } else { types::I64X2 }
    }

    /// `x` as vector type `want` (the same bits, lane by lane).
    fn vcoerce(&mut self, x: cranelift_codegen::ir::Value, want: Type) -> cranelift_codegen::ir::Value {
        if self.b.func.dfg.value_type(x) == want {
            x
        } else {
            let flags = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
            self.b.ins().bitcast(want, flags, x)
        }
    }

    /// An `i64x2` of `x` in both lanes.
    fn vsplat_i(&mut self, x: i64) -> cranelift_codegen::ir::Value {
        let c = self.b.ins().iconst(types::I64, x);
        self.b.ins().splat(types::I64X2, c)
    }

    /// `op` on each lane of vectors `a` and `c` as scalars of type
    /// `lane` (`c` is ignored by a unary `op`), and the vector of its
    /// results (of type `out`). `op` may flag its lane (an `i8`, non-zero:
    /// it would trap), which goes into `bad`.
    #[allow(clippy::type_complexity)]
    fn per_lane(
        &mut self,
        a: cranelift_codegen::ir::Value,
        c: cranelift_codegen::ir::Value,
        lane: Type,
        out: Type,
        bad: &mut VecBad,
        op: &dyn Fn(
            &mut Self,
            cranelift_codegen::ir::Value,
            cranelift_codegen::ir::Value,
        ) -> (cranelift_codegen::ir::Value, Option<cranelift_codegen::ir::Value>),
    ) -> cranelift_codegen::ir::Value {
        let vin = Self::vec_ty(lane);
        let a = self.vcoerce(a, vin);
        let c = self.vcoerce(c, vin);
        let mut v = None;
        for k in 0..VEC_LANES as u8 {
            let x = self.b.ins().extractlane(a, k);
            let y = self.b.ins().extractlane(c, k);
            let (r, flag) = op(self, x, y);
            if let Some(flag) = flag {
                bad.scalar(self, flag);
            }
            let r = self.coerce(r, out);
            v = Some(match v {
                None => self.b.ins().scalar_to_vector(Self::vec_ty(out), r),
                Some(v) => self.b.ins().insertlane(v, r, k),
            });
        }
        v.expect("two lanes")
    }

    /// Lanes `p`, `p + 1` of `e` as one vector (`i64x2` or `f64x2`), every
    /// load in place (after [`Self::lanes_guard`]). A lane that would trap
    /// is not taken: it is flagged in `bad`, and the vector holds some value
    /// there (a division by zero divides by `1`), so the caller runs those
    /// lanes again with [`Self::lane`], which traps as the scalar loop does.
    fn vlane(&mut self, f: &MirFunc, e: &compiler::native_mir::VecExpr, at: VecAt, bad: &mut VecBad) -> cranelift_codegen::ir::Value {
        use common::{dense, simd};
        use compiler::native_mir::VecExpr;
        let iv = |me: &mut Self, v| me.vcoerce(v, types::I64X2);
        let fv = |me: &mut Self, v| me.vcoerce(v, types::F64X2);
        match e {
            VecExpr::Splat { v, ty } => {
                let x = self.get(f, *v);
                let lane = if *ty == dense::TY_F64 { types::F64 } else { types::I64 };
                let x = self.coerce(x, lane);
                self.b.ins().splat(Self::vec_ty(lane), x)
            }
            VecExpr::Index => {
                let p = at.p;
                let v = self.b.ins().scalar_to_vector(types::I64X2, p);
                let p1 = self.b.ins().iadd_imm_s(p, 1);
                self.b.ins().insertlane(v, p1, 1)
            }
            VecExpr::Load { array, off, .. } if self.lane_singles.contains_key(array) => {
                // Two singles (8 bytes), widened.
                let o = self.get(f, *off);
                let o = self.coerce(o, types::I64);
                let i = self.b.ins().iadd(at.p, o);
                let i = self.b.ins().ishl_imm_u(i, 2);
                let addr = self.b.ins().iadd(self.lane_singles[array], i);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), addr, 0);
                let v = self.b.ins().scalar_to_vector(types::I64X2, w);
                let v = self.vcoerce(v, types::F32X4);
                self.b.ins().fvpromote_low(v)
            }
            VecExpr::Load { array, off, .. } if self.lane_bytes.contains_key(array) => {
                // The block's bytes from `array`, read once and widened.
                if let Some(v) = self.vec_bytes.get(&(*array, *off)) {
                    return v[at.half];
                }
                let base = self.lane_bytes[array];
                let o = self.get(f, *off);
                let o = self.coerce(o, types::I64);
                let i = self.b.ins().iadd(at.p0, o);
                let addr = self.b.ins().iadd(base, i);
                let h = self.b.ins().uload8x8(MemFlagsData::new().with_notrap(), addr, 0);
                let lo = self.b.ins().uwiden_low(h);
                let hi = self.b.ins().uwiden_high(h);
                let mut v = Vec::with_capacity(4);
                for w in [lo, hi] {
                    v.push(self.b.ins().uwiden_low(w));
                    v.push(self.b.ins().uwiden_high(w));
                }
                let x = v[at.half];
                self.vec_bytes.insert((*array, *off), v);
                x
            }
            VecExpr::Load { array, off, ty } => {
                let o = self.get(f, *off);
                let o = self.coerce(o, types::I64);
                let i = self.b.ins().iadd(at.p, o);
                let addr = self.element(*array, i);
                let vt = if *ty == dense::TY_F64 { types::F64X2 } else { types::I64X2 };
                self.b.ins().load(vt, MemFlagsData::new().with_notrap(), addr, 0)
            }
            VecExpr::Bin { kind, lhs, rhs } => {
                // A product with a 0 / 1 lane is that lane as a mask.
                if *kind == simd::IMUL64 && (Self::lane_is_01(lhs) || Self::lane_is_01(rhs)) {
                    let (m, x) = if Self::lane_is_01(lhs) { (lhs, rhs) } else { (rhs, lhs) };
                    let m = self.vlane(f, m, at, bad);
                    let x = self.vlane(f, x, at, bad);
                    let (m, x) = (iv(self, m), iv(self, x));
                    let full = self.b.ins().ineg(m);
                    return self.b.ins().band(x, full);
                }
                let a = self.vlane(f, lhs, at, bad);
                let c = self.vlane(f, rhs, at, bad);
                match *kind {
                    simd::FADD64 | simd::FSUB64 | simd::FMUL64 | simd::FDIV64 => {
                        let (a, c) = (fv(self, a), fv(self, c));
                        match *kind {
                            simd::FADD64 => self.b.ins().fadd(a, c),
                            simd::FSUB64 => self.b.ins().fsub(a, c),
                            simd::FMUL64 => self.b.ins().fmul(a, c),
                            _ => self.b.ins().fdiv(a, c),
                        }
                    }
                    k if (simd::FCMP..simd::FCMP + 6).contains(&k) => {
                        let (a, c) = (fv(self, a), fv(self, c));
                        let m = self.vlane_cmp(k - simd::FCMP, true, a, c);
                        self.b.ins().ushr_imm_u(m, 63)
                    }
                    k => {
                        let (a, c) = (iv(self, a), iv(self, c));
                        match k {
                            // Signed overflow: the result's sign differs
                            // from both operands' (an add) or from the
                            // minuend's when the operands' differ (a subtract).
                            simd::IADD64 => {
                                let r = self.b.ins().iadd(a, c);
                                let x = self.b.ins().bxor(a, r);
                                let y = self.b.ins().bxor(c, r);
                                let of = self.b.ins().band(x, y);
                                bad.vector(self, of);
                                r
                            }
                            simd::ISUB64 => {
                                let r = self.b.ins().isub(a, c);
                                let x = self.b.ins().bxor(a, c);
                                let y = self.b.ins().bxor(a, r);
                                let of = self.b.ins().band(x, y);
                                bad.vector(self, of);
                                r
                            }
                            simd::IMUL64 => self.per_lane(a, c, types::I64, types::I64, bad, &|me, x, y| {
                                let (r, of) = me.b.ins().smul_overflow(x, y);
                                (r, Some(of))
                            }),
                            simd::IDIV64 => self.per_lane(a, c, types::I64, types::I64, bad, &|me, x, y| {
                                let z = me.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
                                let m = me.b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                                let n = me.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                                let mn = me.b.ins().band(m, n);
                                let trap = me.b.ins().bor(z, mn);
                                let one = me.b.ins().iconst(types::I64, 1);
                                let y = me.b.ins().select(trap, one, y);
                                (me.b.ins().sdiv(x, y), Some(trap))
                            }),
                            simd::IAND64 => self.b.ins().band(a, c),
                            simd::IOR64 => self.b.ins().bor(a, c),
                            simd::IXOR64 => self.b.ins().bxor(a, c),
                            k => {
                                let m = self.vlane_cmp(k - simd::ICMP, false, a, c);
                                self.b.ins().ushr_imm_u(m, 63)
                            }
                        }
                    }
                }
            }
            // A single read from packed storage is already rounded.
            VecExpr::Unary { kind: simd::ROUND32, src } if matches!(src.as_ref(), VecExpr::Load { array, .. } if self.lane_singles.contains_key(array)) => {
                self.vlane(f, src, at, bad)
            }
            VecExpr::Unary { kind, src } => {
                let a = self.vlane(f, src, at, bad);
                match *kind {
                    simd::INEG => {
                        let a = iv(self, a);
                        let min = self.vsplat_i(i64::MIN);
                        let of = self.b.ins().icmp(IntCC::Equal, a, min);
                        bad.vector(self, of);
                        self.b.ins().ineg(a)
                    }
                    simd::FNEG => {
                        let a = fv(self, a);
                        self.b.ins().fneg(a)
                    }
                    simd::I2F => {
                        let a = iv(self, a);
                        self.b.ins().fcvt_from_sint(types::F64X2, a)
                    }
                    simd::ROUND32 => {
                        let a = fv(self, a);
                        let s = self.b.ins().fvdemote(a);
                        self.b.ins().fvpromote_low(s)
                    }
                    _ => self.per_lane(a, a, types::F64, types::I64, bad, &|me, x, _| (me.b.ins().fcvt_to_sint_sat(types::I64, x), None)),
                }
            }
            VecExpr::Select { mask, then, els } => {
                let m = self.vlane(f, mask, at, bad);
                let m = iv(self, m);
                let t = self.vlane(f, then, at, bad);
                let e = self.vlane(f, els, at, bad);
                let ty = self.b.func.dfg.value_type(t);
                let zero = self.vsplat_i(0);
                let full = self.b.ins().icmp(IntCC::NotEqual, m, zero);
                let (t, e) = (iv(self, t), iv(self, e));
                let r = self.b.ins().bitselect(full, t, e);
                self.vcoerce(r, ty)
            }
            VecExpr::Fma { ty, a, b, c } => {
                let x = self.vlane(f, a, at, bad);
                let y = self.vlane(f, b, at, bad);
                let z = self.vlane(f, c, at, bad);
                if *ty == dense::TY_F64 {
                    let (x, y, z) = (fv(self, x), fv(self, y), fv(self, z));
                    let m = self.b.ins().fmul(x, y);
                    self.b.ins().fadd(m, z)
                } else {
                    let m = self.per_lane(x, y, types::I64, types::I64, bad, &|me, x, y| {
                        let (r, of) = me.b.ins().smul_overflow(x, y);
                        (r, Some(of))
                    });
                    let z = iv(self, z);
                    let r = self.b.ins().iadd(m, z);
                    let u = self.b.ins().bxor(m, r);
                    let w = self.b.ins().bxor(z, r);
                    let of = self.b.ins().band(u, w);
                    bad.vector(self, of);
                    r
                }
            }
        }
    }

    /// [`Self::lane_cmp`] on vectors: all-ones lanes where `a pred b`.
    fn vlane_cmp(&mut self, pred: u8, float: bool, a: cranelift_codegen::ir::Value, b: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        use common::dense;
        if float {
            let cc = match pred {
                dense::CMP_LT => FloatCC::LessThan,
                dense::CMP_LE => FloatCC::LessThanOrEqual,
                dense::CMP_GT => FloatCC::GreaterThan,
                dense::CMP_GE => FloatCC::GreaterThanOrEqual,
                dense::CMP_EQ => FloatCC::Equal,
                _ => FloatCC::NotEqual,
            };
            let m = self.b.ins().fcmp(cc, a, b);
            self.vcoerce(m, types::I64X2)
        } else {
            let cc = match pred {
                dense::CMP_LT => IntCC::SignedLessThan,
                dense::CMP_LE => IntCC::SignedLessThanOrEqual,
                dense::CMP_GT => IntCC::SignedGreaterThan,
                dense::CMP_GE => IntCC::SignedGreaterThanOrEqual,
                dense::CMP_EQ => IntCC::Equal,
                _ => IntCC::NotEqual,
            };
            self.b.ins().icmp(cc, a, b)
        }
    }

    /// Go to `slow` when `cond`, else on.
    fn leave_if(&mut self, cond: cranelift_codegen::ir::Value, slow: Block) {
        let next = self.b.create_block();
        self.b.ins().brif(cond, slow, &[], next, &[]);
        self.b.switch_to_block(next);
    }

    /// A `ByteScan` / `VecLoop` through the runtime's lane code (the
    /// interpreter's `VScan` / `VLoop` kernels, which need no machine): the
    /// helper's result word and the frame the slots came back in.
    fn vector_lanes(&mut self, f: &MirFunc, inst: &MirInst) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::StackSlot) {
        self.vector_lanes_at(f, inst, None)
    }

    /// [`Self::vector_lanes`] from lane `at` instead of the op's `from`.
    fn vector_lanes_at(&mut self, f: &MirFunc, inst: &MirInst, at: Option<cranelift_codegen::ir::Value>) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::StackSlot) {
        self.vector_lanes_from(f, inst, at, None)
    }

    /// [`Self::vector_lanes_at`] with slot 0 starting at `acc` (a word)
    /// instead of the op's start value: a reduce resumed with the fold so
    /// far.
    fn vector_lanes_from(
        &mut self,
        f: &MirFunc,
        inst: &MirInst,
        at: Option<cranelift_codegen::ir::Value>,
        acc: Option<cranelift_codegen::ir::Value>,
    ) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::StackSlot) {
        let op = compiler::native_mir::vector_op(inst).expect("a vector op checked at planning");
        let n = op.inputs.len() + 2;
        let frame = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            (n * 8) as u32,
            3,
        ));
        let zero = self.b.ins().iconst(types::I64, 0);
        let start = match (acc, op.start) {
            (Some(a), _) => a,
            (None, Some(v)) => {
                let x = self.get(f, v);
                self.coerce(x, types::I64)
            }
            (None, None) => zero,
        };
        self.b.ins().stack_store(types::I64, start, frame, 0);
        self.b.ins().stack_store(types::I64, zero, frame, 8);
        for (i, v) in op.inputs.iter().enumerate() {
            let x = self.get(f, *v);
            let x = self.coerce(x, types::I64);
            self.b.ins().stack_store(types::I64, x, frame, ((i + 2) * 8) as i32);
        }
        let code = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            (op.body.len().max(1) * 8) as u32,
            3,
        ));
        for (i, w) in op.body.iter().enumerate() {
            let x = self.b.ins().iconst(types::I64, *w as i64);
            self.b.ins().stack_store(types::I64, x, code, (i * 8) as i32);
        }
        let (lo, hi) = match inst {
            MirInst::ByteScan { from, bound, .. } => (*from, *bound),
            MirInst::VecLoop { from, to, .. } => (*from, *to),
            _ => unreachable!(),
        };
        let lo = match at {
            Some(at) => at,
            None => {
                let lo = self.get(f, lo);
                self.coerce(lo, types::I64)
            }
        };
        let hi = self.get(f, hi);
        let hi = self.coerce(hi, types::I64);
        let kind = self.b.ins().iconst(types::I64, op.kind as i64);
        let flags = self.b.ins().iconst(types::I64, i64::from(op.flags));
        let body = self.b.ins().stack_addr(types::I64, code, 0);
        let nbody = self.b.ins().iconst(types::I64, op.body.len() as i64);
        let slots = self.b.ins().stack_addr(types::I64, frame, 0);
        let nslots = self.b.ins().iconst(types::I64, n as i64);
        let cx = self.cx();
        let call = self.call_checked(self.vector, &[cx, kind, flags, body, nbody, slots, nslots, lo, hi]);
        let w = self.b.inst_results(call)[0];
        (w, frame)
    }

    /// Call runtime helper `func`, then leave through the bail block when
    /// it set the context's bail flag (it panicked or refused).
    fn call_checked(&mut self, func: cranelift_codegen::ir::FuncRef, args: &[cranelift_codegen::ir::Value]) -> cranelift_codegen::ir::Inst {
        let call = self.b.ins().call(func, args);
        self.bail_on_helper();
        call
    }

    /// Name this generator frame's counted homes to the yield that comes
    /// next ([`NativeCtx::gen_homes`]), so the cycle
    /// collector sees what the frame owns while it is suspended.
    fn note_gen_frame(&mut self, f: &MirFunc) {
        let Some(mask) = f.counted_homes() else { return };
        let homes = match self.homes_addr() {
            Some(at) => at,
            None if mask == 0 => self.b.ins().iconst(types::I64, GEN_FRAME_EMPTY as i64),
            None => return,
        };
        let mask = self.b.ins().iconst(types::I64, mask as i64);
        if let Some(words) = self.steps.as_ref().and_then(|s| s.words) {
            // Said once, in its record: its homes stay where they are.
            self.b.ins().store(MemFlagsData::trusted(), homes, words, gen_record::HOMES);
            self.b.ins().store(MemFlagsData::trusted(), mask, words, gen_record::MASK);
            return;
        }
        let cx = self.cx();
        self.b.ins().store(MemFlagsData::trusted(), homes, cx, NATIVE_CTX_GEN_HOMES);
        let cx = self.cx();
        self.b.ins().store(MemFlagsData::trusted(), mask, cx, NATIVE_CTX_GEN_MASK);
    }

    /// Run generator `h` until its next yield or its body's return: the
    /// word that gives. `send`: the word it gets, and whether there is one.
    /// A state machine that waits at a yield is called from here; what else
    /// a handle may be is the runtime's.
    fn resume(&mut self, h: cranelift_codegen::ir::Value, send: Option<(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)>) -> cranelift_codegen::ir::Value {
        let t = MemFlagsData::trusted();
        let zero = self.b.ins().iconst(types::I64, 0);
        let (sent, has) = send.unwrap_or((zero, zero));
        let [some, waits, fast, slow, over, on, join] = std::array::from_fn(|_| self.b.create_block());
        for b in [slow, over] {
            self.b.set_cold_block(b);
        }
        self.b.append_block_param(join, types::I64);
        let prev = self.push_call();
        self.b.ins().brif(h, some, &[], slow, &[]);
        self.b.switch_to_block(some);
        let phase = self.b.ins().uload32(t, h, CORO_PHASE_OFFSET);
        let suspended = self.b.ins().icmp_imm_s(IntCC::Equal, phase, coro_phase::SUSPENDED);
        self.b.ins().brif(suspended, waits, &[], slow, &[]);
        self.b.switch_to_block(waits);
        let record = self.b.ins().load(types::I64, t, h, CORO_RECORD_OFFSET);
        let code = self.b.ins().load(types::I64, t, record, gen_record::CODE);
        self.b.ins().brif(code, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        let phase = |this: &mut Self, p: i64| {
            let p = this.b.ins().iconst(types::I64, p);
            this.b.ins().istore32(t, p, h, CORO_PHASE_OFFSET);
        };
        phase(self, coro_phase::RUNNING);
        let words = self.b.ins().iadd_imm_s(record, i64::from(gen_record::WORDS));
        let missing = match send {
            Some(_) => self.b.ins().bxor_imm_u(has, 1),
            None => self.b.ins().iconst(types::I64, 1),
        };
        self.b.ins().store(t, sent, words, gen_record::SEND);
        self.b.ins().store(t, missing, words, gen_record::MISSING);
        let cx = self.cx();
        let call = self.b.ins().call_indirect(self.entry_sig, code, &[cx, words]);
        let w = self.b.inst_results(call)[0];
        let at = self.b.ins().load(types::I64, t, words, gen_record::AT);
        self.b.ins().brif(at, on, &[], over, &[]);
        self.b.switch_to_block(on);
        phase(self, coro_phase::SUSPENDED);
        self.b.ins().jump(join, &[w.into()]);
        // Its body returned, or unwound. The record goes with the object.
        self.b.switch_to_block(over);
        phase(self, coro_phase::DONE);
        let done = self.b.ins().iconst(types::I64, CORO_DONE);
        self.b.ins().istore8(t, done, h, CORO_STATE_OFFSET);
        self.b.ins().jump(join, &[w.into()]);
        self.b.switch_to_block(slow);
        let cx = self.cx();
        let call = self.b.ins().call(self.resume, &[cx, h, sent, has]);
        let w = self.b.inst_results(call)[0];
        self.b.ins().jump(join, &[w.into()]);
        self.b.switch_to_block(join);
        let w = self.b.block_params(join)[0];
        self.pop_call(prev);
        self.bail_on_helper();
        self.drop_views();
        w
    }

    /// Give word `v` at the `yield` with dest `at`: the word the next resume
    /// sends, and 1 when it sent none. A close unwinds from here: the
    /// context's bail flag is set.
    fn gen_yield(&mut self, f: &MirFunc, at: ValueId, v: cranelift_codegen::ir::Value) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let t = MemFlagsData::trusted();
        if self.steps.is_some() {
            return self.steps_yield(f, at, v);
        }
        self.note_gen_frame(f);
        let roots = self.epoch_mark();
        let prev = self.push_call();
        let cx = self.cx();
        let call = self.b.ins().call(self.gen_yield, &[cx, v]);
        self.pop_call(prev);
        let sent = self.b.inst_results(call)[0];
        let cx = self.cx();
        let missing = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_RET_HI);
        self.epoch_check(roots);
        (sent, missing)
    }

    /// The first run of a state machine: its parameters, and its homes,
    /// which start zeroed.
    fn steps_start(&mut self, f: &MirFunc) {
        let t = MemFlagsData::trusted();
        let words = self.steps.as_ref().and_then(|s| s.words).expect("a state machine's record");
        for (i, &p) in f.params.iter().enumerate() {
            let w = self.b.ins().load(types::I64, t, words, (i * 8) as i32);
            let x = param_word(&mut self.b, ty_of(f, p), w);
            self.set(f, p, x);
            self.view_of(f, p);
        }
        if let Some(homes) = self.homes_ptr {
            let zero = self.b.ins().iconst(types::I64, 0);
            for i in 0..f.homes.len() {
                self.b.ins().store(t, zero, homes, (i * 8) as i32);
            }
        }
        self.note_gen_frame(f);
    }

    /// The entry of a state machine: on from the `yield` its record waits
    /// at. The record says 0 meanwhile, as it does once the body is done.
    fn steps_dispatch(&mut self, start: Block) {
        let t = MemFlagsData::trusted();
        let s = self.steps.as_ref().expect("a state machine");
        let (words, resumed) = (s.words.expect("its record"), s.resumed.clone());
        let at = self.b.ins().load(types::I64, t, words, gen_record::AT);
        let zero = self.b.ins().iconst(types::I64, 0);
        self.b.ins().store(t, zero, words, gen_record::AT);
        if let [only] = resumed[..] {
            self.b.ins().brif(at, only, &[], start, &[]);
            return;
        }
        let mut switch = cranelift_frontend::Switch::new();
        for (k, &to) in resumed.iter().enumerate() {
            switch.set_entry(k as u128 + 1, to);
        }
        switch.emit(&mut self.b, at, start);
    }

    /// [`Self::gen_yield`] of a state machine: keep what lives, return the
    /// word, and go on in a block the entry goes to.
    fn steps_yield(&mut self, f: &MirFunc, at: ValueId, v: cranelift_codegen::ir::Value) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let t = MemFlagsData::trusted();
        let s = self.steps.as_ref().expect("a state machine");
        let (frame, words, number) = (s.frame, s.words.expect("its record"), s.resumed.len() as i64 + 1);
        let live: Vec<(ValueId, i32)> = frame.live[&at].iter().filter_map(|v| Some((*v, *frame.at.get(v)?))).collect();
        for &(x, to) in live.iter().filter(|(_, to)| *to >= frame.homes) {
            let w = self.get(f, x);
            self.b.ins().store(t, w, words, to);
        }
        let number = self.b.ins().iconst(types::I64, number);
        self.b.ins().store(t, number, words, gen_record::AT);
        let out = self.coerce(v, self.ret);
        self.leave();
        self.b.ins().return_(&[out]);
        let on = self.b.create_block();
        self.steps.as_mut().expect("a state machine").resumed.push(on);
        self.b.switch_to_block(on);
        // What the MIR block took so far was the last run's.
        self.block_views.clear();
        self.vectors.clear();
        for c in frame.live[&at].iter().filter_map(|v| frame.consts.get(v)) {
            self.inst(f, c).expect("a constant");
        }
        for (x, from) in live {
            let ty = if from >= frame.homes { cl_ty(ty_of(f, x)) } else { types::I64 };
            let mut w = self.b.ins().load(ty, t, words, from);
            if from < frame.homes {
                w = param_word(&mut self.b, ty_of(f, x), w);
            }
            self.set(f, x, w);
            if let Some(var) = self.single_var(x) {
                let s = self.b.ins().fdemote(types::F32, w);
                self.b.def_var(var, s);
            }
        }
        let sent = self.b.ins().load(types::I64, t, words, gen_record::SEND);
        let missing = self.b.ins().load(types::I64, t, words, gen_record::MISSING);
        (sent, missing)
    }

    /// The runtime context: the pinned register once the body set it.
    fn cx(&mut self) -> cranelift_codegen::ir::Value {
        if self.pinned { self.b.ins().get_pinned_reg(types::I64) } else { self.ctx }
    }

    /// Put a pad's caller's pinned register back before a return.
    fn restore_pin(&mut self) {
        if let Some(old) = self.saved_pin {
            self.b.ins().set_pinned_reg(old);
        }
    }

    /// Right before the frame ends, in a return or a tail call: tell the
    /// debugger, and give the caller its pinned register back.
    fn leave(&mut self) {
        if self.stops.is_some() {
            let event = self.b.ins().iconst(types::I64, stops::EVENT_LEAVE as i64);
            self.debug_event(event);
        }
        self.restore_pin();
    }

    /// After a `yield from`'s own yield: when the yield came back with a
    /// close ([`TRAP_CLOSE`]), close the delegate `h` first, so its
    /// `defer`s run before this frame's, innermost first, as the MIR
    /// interpreter's parked frames unwind (#3489). The close then goes on
    /// from this frame. A panic in a delegate's `defer` leaves as one.
    fn close_delegate(&mut self, f: &MirFunc, h: ValueId) {
        let t = MemFlagsData::trusted();
        let cx = self.cx();
        let bail = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_BAIL);
        let trap = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_TRAP);
        let bailing = self.b.ins().icmp_imm_s(IntCC::NotEqual, bail, 0);
        let closing = self.b.ins().icmp_imm_s(IntCC::Equal, trap, TRAP_CLOSE as i64);
        let both = self.b.ins().band(bailing, closing);
        let (close, next) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(both, close, &[], next, &[]);
        self.b.set_cold_block(close);
        self.b.switch_to_block(close);
        let zero = self.b.ins().iconst(types::I64, 0);
        let cx = self.cx();
        self.b.ins().store(t, zero, cx, NATIVE_CTX_BAIL);
        self.b.ins().store(t, zero, cx, NATIVE_CTX_TRAP);
        self.host_call_with_wait(f, common::CORO_CLOSE_ID, 0, &[h], None);
        let cx = self.cx();
        let bail = self.b.ins().iconst(types::I64, BAIL_PANIC as i64);
        let trap = self.b.ins().iconst(types::I64, TRAP_CLOSE as i64);
        self.b.ins().store(t, bail, cx, NATIVE_CTX_BAIL);
        self.b.ins().store(t, trap, cx, NATIVE_CTX_TRAP);
        self.b.ins().jump(next, &[]);
        self.b.switch_to_block(next);
    }

    /// Leave through the bail block when the last helper set the
    /// context's bail flag.
    fn bail_on_helper(&mut self) {
        let cx = self.cx();
        let flag = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_BAIL);
        self.bail_if(flag, TRAP_HELPER);
    }

    /// The code and site go in a cold block of their own: passed on the
    /// branch, register allocation sets them up before the test on the hot
    /// path.
    fn bail_if(&mut self, cond: cranelift_codegen::ir::Value, code: u64) {
        let (next, cold) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(cond, cold, &[], next, &[]);
        self.b.set_cold_block(cold);
        self.b.switch_to_block(cold);
        let args = self.bail_args(code);
        self.b.ins().jump(self.bail, &args);
        self.b.switch_to_block(next);
    }

    fn bail_args(&mut self, code: u64) -> [cranelift_codegen::ir::BlockArg; 2] {
        let site = self.site();
        let code = self.b.ins().iconst(types::I64, code as i64);
        let site = self.b.ins().iconst(types::I64, site);
        [code.into(), site.into()]
    }

    /// With [`COW_COUNTS`]: count a share, or the copy that made `now` of
    /// the word `was` (none when they are the same).
    fn count_cow(&mut self, copy: Option<(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)>) {
        let Some(word) = self.cow_word else { return };
        let site = self.site();
        if site == NO_SITE as i64 {
            return;
        }
        let one = match copy {
            Some((was, now)) => {
                let copied = self.b.ins().icmp(IntCC::NotEqual, was, now);
                self.b.ins().uextend(types::I64, copied)
            }
            None => self.b.ins().iconst(types::I64, 1),
        };
        let flags = MemFlagsData::trusted();
        let at = self.b.ins().symbol_value(types::I64, word);
        let table = self.b.ins().load(types::I64, flags, at, 0);
        let cell = self.b.ins().iadd_imm_s(table, copy.map_or(0, |_| 8 * (site + 1)));
        self.b.ins().atomic_rmw(types::I64, flags, AtomicRmwOp::Add, cell, one);
    }

    /// With stops, before op `at` of block `blk`: note it in the frame's
    /// record and let the debugger stop there.
    fn stop_at(&mut self, blk: BlockId, at: usize) {
        let Some(stops) = &self.stops else { return };
        let (slot, op) = (stops.slot, stops.blocks[blk.index()] as usize + at);
        let op = self.b.ins().iconst(types::I64, op as i64);
        self.b.ins().stack_store(types::I64, op, slot, 0);
        let event = self.b.ins().iconst(types::I64, stops::EVENT_OP as i64);
        self.debug_event(event);
    }

    /// Call the debugger's hook with `event`.
    fn debug_event(&mut self, event: cranelift_codegen::ir::Value) {
        let Some(stops) = &self.stops else { return };
        let (hook, sig, slot) = (stops.hook, stops.sig, stops.slot);
        let at = self.b.ins().symbol_value(types::I64, hook);
        let hook = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
        let frame = self.b.ins().stack_addr(types::I64, slot, 0);
        let cx = self.cx();
        self.b.ins().call_indirect(sig, hook, &[cx, frame, event]);
    }

    /// The current op's site: its index into `sites`, or [`NO_SITE`] when
    /// its location is unknown.
    fn site(&mut self) -> i64 {
        if let Some(s) = self.cur_site {
            return s;
        }
        let s = match (self.body_id, self.cur_loc) {
            // Without a location the site still names its function, as a
            // runtime frame without one does.
            (Some(body_id), loc) => {
                let loc = loc.unwrap_or(common::DebugLoc::unknown());
                self.sites.push(NativeSite { body_id, loc });
                (self.sites.len() - 1) as i64
            }
            _ => NO_SITE as i64,
        };
        self.cur_site = Some(s);
        s
    }

    /// Lower the next op at `loc` (`None`: no site).
    fn at(&mut self, loc: Option<common::DebugLoc>) {
        self.cur_loc = loc;
        self.cur_site = None;
        self.src_at(loc.unwrap_or(common::DebugLoc::unknown()));
    }

    /// The source location of the code lowered next, for DWARF
    /// ([`dwarf::write`]): a `SourceLoc` indexing [`Self::src_locs`].
    fn src_at(&mut self, loc: common::DebugLoc) {
        let src = match Some(loc).filter(|l| l.is_known()) {
            Some(l) => {
                let next = self.src_locs.len() as u32;
                let k = *self.src_keys.entry(l).or_insert(next);
                if k == next {
                    self.src_locs.push(l);
                }
                cranelift_codegen::ir::SourceLoc::new(k)
            }
            None => cranelift_codegen::ir::SourceLoc::default(),
        };
        self.b.set_srcloc(src);
    }

    fn body(&mut self, f: &MirFunc) -> Result<(), String> {
        self.barriers = barrier_pairs(f).into_iter().collect();
        self.root_handles = root_handles(f);
        self.in_range = in_range_steps(f).into_iter().collect();
        self.byte_read = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                MirInst::Index { dest, array, .. } if f.byte_loads.contains(dest) => Some(*array),
                _ => None,
            })
            .collect();
        (self.born, self.born_incs) = born_owned(f);
        (self.cow_moved, self.cow_counts) = cow_moves(f);
        self.payload_views.clear();
        self.tag_views.clear();
        for s in payload_scrutinees(f) {
            let vars = (self.b.declare_var(types::I64), self.b.declare_var(types::I64));
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(vars.0, zero);
            self.b.def_var(vars.1, zero);
            self.payload_views.insert(s, vars);
            let tag = self.b.declare_var(types::I64);
            let unknown = self.b.ins().iconst(types::I64, UNKNOWN_TAG);
            self.b.def_var(tag, unknown);
            self.tag_views.insert(s, tag);
        }
        self.product_views.clear();
        for o in field_objects(f) {
            let vars = (self.b.declare_var(types::I64), self.b.declare_var(types::I64));
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(vars.0, zero);
            self.b.def_var(vars.1, zero);
            self.product_views.insert(o, vars);
        }
        self.fixed_views = instance_views(f, &self.product_views);
        if let Some(s) = &self.steps {
            // A `yield` drops every view, so one it keeps is tested again.
            self.fixed_views.retain(|v, _| !s.frame.live.values().any(|l| l.contains(v)));
        }
        self.fixed_reads.clear();
        for blk in &f.blocks {
            for inst in &blk.insts {
                let read: Vec<ValueId> = match inst {
                    MirInst::HostInvoke { native_id, args, .. } if *native_id == common::STRING_BYTE_AT_ID && args.len() == 2 => {
                        if f.params.contains(&args[0]) {
                            self.fixed_strs.insert(args[0]);
                        }
                        vec![args[0]]
                    }
                    MirInst::HostInvoke { dest_hi: None, native_id, layout, args, .. } if slice_in_place_fits(*native_id, *layout, args) => {
                        if f.params.contains(&args[0]) {
                            self.fixed_strs.insert(args[0]);
                        }
                        vec![args[0]]
                    }
                    MirInst::ByteScan { streams, .. } => streams.iter().map(|&(s, _)| s).collect(),
                    _ => Vec::new(),
                };
                for s in read {
                    if self.str_views.contains_key(&s) {
                        continue;
                    }
                    let vars = (self.b.declare_var(types::I64), self.b.declare_var(types::I64), self.b.declare_var(types::I64));
                    let zero = self.b.ins().iconst(types::I64, 0);
                    for v in [vars.0, vars.1, vars.2] {
                        self.b.def_var(v, zero);
                    }
                    self.str_views.insert(s, vars);
                }
                let lane = match inst {
                    MirInst::LaneIndex { array, dest_more, .. } => Some((*array, 2 + dest_more.len())),
                    MirInst::LaneStore { array, more, .. } => {
                        self.stored.insert(*array);
                        Some((*array, 2 + more.len()))
                    }
                    _ => None,
                };
                if let Some((array, _)) = lane {
                    self.indexed.insert(array);
                }
                if let Some((array, k)) = lane
                    && !self.lane_views.contains_key(&array)
                {
                    if k != 2 {
                        self.lane_words.insert(array, k as u8);
                    }
                    let vars = (self.b.declare_var(types::I64), self.b.declare_var(types::I64), self.b.declare_var(types::I64));
                    let zero = self.b.ins().iconst(types::I64, 0);
                    for v in [vars.0, vars.1, vars.2] {
                        self.b.def_var(v, zero);
                    }
                    self.lane_views.insert(array, vars);
                }
                // A word `VecLoop`'s arrays: its native loop reads and
                // stores in place (`native_reduce`, `native_store`).
                if let MirInst::VecLoop { kind, .. } = inst {
                    let mut arrays = Vec::new();
                    vec_loop_arrays(kind, &mut arrays);
                    // A push's or a store's sources as bytes too
                    // (`native_push`, `native_store`). Only those it reads:
                    // each view is one more variable every op that may move
                    // storage sets again.
                    if let compiler::native_mir::VecLoopKind::Push { .. } | compiler::native_mir::VecLoopKind::Store { .. } = kind {
                        for &(array, store) in &arrays {
                            if !store && !self.str_views.contains_key(&array) {
                                let vars = (self.b.declare_var(types::I64), self.b.declare_var(types::I64), self.b.declare_var(types::I64));
                                let zero = self.b.ins().iconst(types::I64, 0);
                                for v in [vars.0, vars.1, vars.2] {
                                    self.b.def_var(v, zero);
                                }
                                self.str_views.insert(array, vars);
                            }
                        }
                    }
                    for (array, store) in arrays {
                        self.indexed.insert(array);
                        if store {
                            self.stored.insert(array);
                        }
                        if !self.views.contains_key(&array) {
                            let vars = self.declare_view();
                            self.views.insert(array, vars);
                        }
                    }
                }
                let array = match inst {
                    MirInst::Call { target, args, dest, dest_hi, dest_more } if dest_more.is_empty() => {
                        let Some(&access) = self.plan.pair_access.get(target) else { continue };
                        if !access.accepts(f, args, *dest, *dest_hi) { continue; }
                        let array = args[0];
                        self.indexed.insert(array);
                        if access.store {
                            self.stored.insert(array);
                        }
                        array
                    }
                    MirInst::ArrayLen { array, .. } => *array,
                    MirInst::Index { array, .. } | MirInst::CowIndex { array, .. } => {
                        self.indexed.insert(*array);
                        *array
                    }
                    MirInst::StoreIndex { array, .. } => {
                        self.stored.insert(*array);
                        self.indexed.insert(*array);
                        *array
                    }
                    _ => continue,
                };
                if !self.views.contains_key(&array) {
                    let vars = self.declare_view();
                    self.views.insert(array, vars);
                }
            }
        }
        let preds = f.preds();
        let gc = self.body_index.is_some_and(|i| self.plan.may_gc.contains(&i));
        let LoopFacts { blocks, gc_headers: headers, indexed: in_loop, refills } = loop_facts(f, &preds, gc, !self.views.is_empty());
        self.loop_blocks = blocks;
        self.lazy_views = self
            .views
            .keys()
            .copied()
            .filter(|v| !in_loop.contains(v) && !(self.byte_read.contains(v) && !self.stored.contains(v)))
            .collect();
        let entry = self.b.current_block().expect("entry block");
        let own_ctx = self.is_pad || self.steps.is_some();
        let params: Vec<_> = self.b.block_params(entry)[usize::from(own_ctx)..].to_vec();
        // The context lives in the pinned register for the whole body, so it
        // is never spilled and reloaded around calls.
        if own_ctx {
            self.ctx = self.b.block_params(entry)[0];
            self.saved_pin = Some(self.b.ins().get_pinned_reg(types::I64));
            self.b.ins().set_pinned_reg(self.ctx);
        }
        self.pinned = true;
        if self.is_pad {
            self.homes_ptr = params.first().copied();
        } else {
            if let Some(stops) = &self.stops {
                let (slot, words) = (stops.slot, stops.words);
                let first = self.b.ins().iconst(types::I64, i64::from(stops.blocks[f.entry.index()]));
                self.b.ins().stack_store(types::I64, first, slot, 0);
                let unbound = self.b.ins().iconst(types::I64, stops::NOT_BOUND as i64);
                for k in 1..=words {
                    self.b.ins().stack_store(types::I64, unbound, slot, k as i32 * 8);
                }
            }
            if let Some(s) = &mut self.steps {
                s.words = Some(params[0]);
                if !f.homes.is_empty() {
                    let at = s.frame.homes;
                    self.homes_ptr = Some(self.b.ins().iadd_imm_s(params[0], i64::from(at)));
                    if self.plan.active_records {
                        self.active_mask = exact_counted_homes(f);
                    }
                }
            } else {
                for (&p, &x) in f.params.iter().zip(&params) {
                    self.set(f, p, x);
                    self.view_of(f, p);
                }
            }
            if !f.homes.is_empty() && self.steps.is_none() {
                // Homes start zeroed (every `defer` disarmed), as frame
                // words past the registers do.
                let slot = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                    cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                    (f.homes.len() * 8) as u32,
                    3,
                ));
                let zero = self.b.ins().iconst(types::I64, 0);
                for i in 0..f.homes.len() {
                    self.b.ins().stack_store(types::I64, zero, slot, (i * 8) as i32);
                }
                self.homes_slot = Some(slot);
                if self.plan.active_records {
                    self.active_mask = exact_counted_homes(f);
                }
            }
            self.pad_fn = self.pad_ref;
        }
        // MIR block ids are dense and follow layout order.
        self.blocks = f.blocks.iter().map(|_| self.b.create_block()).collect();
        // Trap before the stack runs out. No site of its own: the caller's
        // call names the frame.
        let sp = self.b.ins().get_stack_pointer(types::I64);
        let cx = self.cx();
        let limit = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_STACK_LIMIT);
        let low = self.b.ins().icmp(IntCC::UnsignedLessThan, sp, limit);
        self.at(None);
        self.bail_if(low, TRAP_STACK);
        // Live sets by block position: into the block past its phis, and
        // at each op (what lives after it and what it reads, which the
        // call it makes may move).
        if gc {
            self.safepoint();
        }
        // A loop that may run forever with no call in it polls the stack
        // limit at its header as an entry does, so a cancelled
        // speculative job stops there too (#2442).
        let spins = if self.body_index.is_some_and(|i| self.plan.speculative.contains(&i)) {
            compiler::native_mir::spin_headers(f).into_iter().collect()
        } else {
            HashSet::default()
        };
        let stills: HashSet<BlockId> = match self.still {
            Some(_) => compiler::native_mir::long_headers(f).into_iter().filter(|h| !headers.contains(h)).collect(),
            None => HashSet::default(),
        };
        if self.steps.is_some() {
            // Its parameters are not at hand yet.
            self.fixed_strs.clear();
        }
        let mut fixed: Vec<ValueId> = self.fixed_strs.iter().copied().collect();
        fixed.sort_unstable();
        for s in fixed {
            self.str_bytes(f, s);
        }
        let first = self.blocks[f.entry.index()];
        // A state machine goes on where its record says, once every place
        // is known (below).
        let begin = match self.steps {
            None => {
                self.b.ins().jump(first, &[]);
                None
            }
            Some(_) => {
                let from = self.b.current_block().expect("the prologue");
                let start = self.b.create_block();
                self.b.switch_to_block(start);
                self.steps_start(f);
                self.b.ins().jump(first, &[]);
                Some((from, start))
            }
        };
        let viewed: HashSet<ValueId> = self.views.keys().copied().collect();
        self.byte_views = byte_views(f, &viewed, &self.byte_read);
        // With stops each value is a word of its own, at its own op.
        let plain = self.stops.is_some();
        if !plain {
            self.singles = single_values(f);
            self.declare_vector_phis(f, &preds);
            if let Some(s) = &self.steps {
                // A pair a `yield` keeps goes in words.
                let kept: HashSet<ValueId> = s.frame.live.values().flatten().copied().collect();
                self.vector_phis.retain(|(lo, hi), _| !kept.contains(lo) && !kept.contains(hi));
            }
        }
        self.loop_refills = loop_refills(f, refills, &viewed, &self.lazy_views);
        self.def_blocks = f.blocks.iter().flat_map(|b| b.insts.iter().map(move |i| (i.dest(), b.id))).collect();
        self.mir_dom = Some(compiler::native_mir::Dominators::new(f, &preds));
        let dropped_in = views_dropped_in(f, &viewed, &self.lazy_views, &self.loop_refills);

        // Loops checked once on the way in ([`GuardLoop`]): an edge into
        // the header goes to a block that runs the check and picks the
        // loop or its copy with no per-access checks.
        let guards = if !plain { guard_loops(f, &preds, &viewed, &self.singles, Some(self)) } else { Vec::new() };
        let dispatch: Vec<Block> = guards.iter().map(|_| self.b.create_block()).collect();
        let slow_headers: Vec<Block> = guards.iter().map(|g| self.blocks[g.header.index()]).collect();
        let cx_blocks = BlockCx { bound_array: None, preds: &preds, headers: &headers, spins: &spins, stills: &stills, dropped_in: &dropped_in, viewed: &viewed };
        for blk in &f.blocks {
            for (k, g) in guards.iter().enumerate() {
                let to = if g.body.contains(&blk.id) { slow_headers[k] } else { dispatch[k] };
                self.blocks[g.header.index()] = to;
            }
            self.lower_block(f, blk, &cx_blocks, None)?;
        }
        for (k, g) in guards.iter().enumerate() {
            self.b.switch_to_block(dispatch[k]);
            self.at(None);
            let dropped = dropped_in.get(&g.header).cloned().unwrap_or_default();
            let ok = self.guard_check(f, g, &dropped);
            let saved = self.blocks.clone();
            for (j, other) in guards.iter().enumerate() {
                if j != k {
                    self.blocks[other.header.index()] = dispatch[j];
                }
            }
            for &b in &g.body {
                self.blocks[b.index()] = self.b.create_block();
            }
            self.b.ins().brif(ok, self.blocks[g.header.index()], &[], slow_headers[k], &[]);
            self.known_arms = g.checks.clone();
            let in_range = self.in_range.clone();
            self.in_range.extend(g.no_overflow.iter().copied());
            let no_polls = HashSet::default();
            let fast_cx = BlockCx { bound_array: g.bound_array, headers: if g.packed { &no_polls } else { &headers }, ..cx_blocks };
            for blk in f.blocks.iter().filter(|b| g.body.contains(&b.id)) {
                self.lower_block(f, blk, &fast_cx, Some(&g.covered))?;
            }
            self.in_range = in_range;
            self.known_arms.clear();
            self.blocks = saved;
        }

        if let Some((from, start)) = begin {
            self.b.switch_to_block(from);
            self.steps_dispatch(start);
        }

        // Bail or panic (`coil_native_unwind` decides), return a dummy word.
        self.b.switch_to_block(self.bail);
        let p = self.b.block_params(self.bail).to_vec();
        if self.stops.is_some() {
            let event = self.b.ins().iadd_imm_s(p[0], 1);
            self.debug_event(event);
        }
        let cx = self.cx();
        self.b.ins().call(self.unwind, &[cx, p[0], p[1]]);
        // After a panic, this frame's armed `defer`s run once the
        // runtime reported it: hand it the pad and the homes.
        if let Some(pad) = self.pad_fn
            && let Some(at) = self.homes_addr()
        {
            let fp = self.b.ins().func_addr(types::I64, pad);
            let n = self.b.ins().iconst(types::I64, f.homes.len() as i64);
            let cx = self.cx();
            self.b.ins().call(self.defer, &[cx, fp, at, n]);
        }
        let mut zeros = Vec::new();
        for t in std::iter::once(self.ret).chain(self.ret_hi).chain(self.ret_more.clone()) {
            zeros.push(if t == types::F64 { self.b.ins().f64const(0.0) } else { self.b.ins().iconst(types::I64, 0) });
        }
        self.leave();
        self.b.ins().return_(&zeros);
        self.b.seal_all_blocks();
        Ok(())
    }

    /// The check in front of guarded loop `g` ([`GuardLoop`]), where its
    /// counter holds its first value: every access of every trip is in
    /// its array's view. The trip count is capped so `c * iv + k` cannot
    /// overflow; an empty loop takes the loop as it is.
    /// A view the loop's entry may have dropped (`dropped`) is taken
    /// again here; any other stays as its definition took it, so the guard
    /// adds no definition of its variables (one would make them φs of
    /// every loop around this one).
    fn guard_check(&mut self, f: &MirFunc, g: &GuardLoop, dropped: &HashSet<ValueId>) -> cranelift_codegen::ir::Value {
        let s = self.get(f, g.iv);
        let s = self.coerce(s, types::I64);
        let n = if let Some(array) = g.bound_array {
            self.ensure_view(f, array);
            self.view_len(self.views[&array])
        } else {
            self.get(f, g.bound)
        };
        let n = self.coerce(n, types::I64);
        let s_ok = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, s, 0);
        let runs = self.b.ins().icmp(IntCC::SignedGreaterThan, n, s);
        let n_ok = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, n, GUARD_MAX);
        let mut all = self.b.ins().band(s_ok, runs);
        all = self.b.ins().band(all, n_ok);
        // Each value from outside an index reads is within `±GUARD_MAX`,
        // so no index math overflows (`affine_walk`).
        let mut term = HashMap::default();
        for &t in &g.terms {
            let x = self.get(f, t);
            let x = self.coerce(x, types::I64);
            let lo = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, x, -GUARD_MAX);
            let hi = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, x, GUARD_MAX);
            all = self.b.ins().band(all, lo);
            all = self.b.ins().band(all, hi);
            term.insert(t, x);
        }
        let last_iv = self.b.ins().iadd_imm_s(n, -1);
        let index_at = |this: &mut Self, a: &Affine, iv| {
            let x = this.b.ins().imul_imm_s(iv, a.c);
            let mut x = this.b.ins().iadd_imm_s(x, a.k);
            for (t, m) in &a.terms {
                let y = this.b.ins().imul_imm_s(term[t], *m);
                x = this.b.ins().iadd(x, y);
            }
            x
        };
        for (a, x) in &g.bounds {
            let x = self.get(f, *x);
            let x = self.coerce(x, types::I64);
            let first = index_at(self, a, s);
            let last = index_at(self, a, last_iv);
            let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
            let lt = self.b.ins().icmp(IntCC::SignedLessThan, last, x);
            all = self.b.ins().band(all, ge);
            all = self.b.ins().band(all, lt);
        }
        for (array, view, cks) in &g.arrays {
            if g.packed || dropped.contains(array) {
                self.ensure_view(f, *array);
            }
            let vars = self.views[array];
            let len = match view {
                GuardView::Bytes => self.b.use_var(vars.bytes),
                GuardView::Singles => self.b.use_var(vars.singles),
                GuardView::Words { .. } => self.b.use_var(vars.words),
            };
            for a in cks {
                let first = index_at(self, a, s);
                let last = index_at(self, a, last_iv);
                let ge = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, first, 0);
                let lt = self.b.ins().icmp(IntCC::SignedLessThan, last, len);
                all = self.b.ins().band(all, ge);
                all = self.b.ins().band(all, lt);
            }
        }
        all
    }

    /// Lower MIR block `blk` into its Cranelift block. In a guarded
    /// loop's copy, `covered` are the accesses its guard checked
    /// ([`GuardLoop`]).
    fn lower_block(&mut self, f: &MirFunc, blk: &compiler::native_mir::MirBlock, cx: &BlockCx<'_>, covered: Option<&HashSet<(ValueId, ValueId)>>) -> Result<(), String> {
        let (headers, spins, dropped_in, viewed) = (cx.headers, cx.spins, cx.dropped_in, cx.viewed);
        let cl = self.blocks[blk.id.index()];
        self.b.switch_to_block(cl);
        self.in_loop = self.loop_blocks.contains(&blk.id);
        self.mir_block = Some(blk.id);
        self.block_views.clear();
        self.fixed_now = self.fixed_proven(f, blk.id);
        self.maybe_dropped = dropped_in.get(&blk.id).cloned().unwrap_or_default();
        self.fresh_views.clear();
        if spins.contains(&blk.id) {
            let sp = self.b.ins().get_stack_pointer(types::I64);
            // An atomic load: another thread writes the limit, and a
            // plain one with no store in the loop is the entry's
            // load again to Cranelift's alias analysis.
            let cx = self.cx();
            let at = self.b.ins().iadd_imm_s(cx, i64::from(NATIVE_CTX_STACK_LIMIT));
            let limit = self.b.ins().atomic_load(types::I64, MemFlagsData::trusted(), at);
            let low = self.b.ins().icmp(IntCC::UnsignedLessThan, sp, limit);
            self.at(None);
            self.bail_if(low, TRAP_STACK);
        }
        if headers.contains(&blk.id) {
            self.at(None);
            self.safepoint();
        } else if cx.stills.contains(&blk.id) {
            self.still_poll();
        }
        // A `MatchPayload` of a payload the block's `JumpIfMatch` binds
        // belongs to the taken edge, where the terminator binds it: run here, it would read the payload
        // of whatever variant the word holds.
        let edge_bound: &[ValueId] = match &blk.term {
            Some(Terminator::JumpIfMatch { payloads, .. }) => payloads,
            _ => &[],
        };
        let tail = self.body_index.is_some_and(|i| self.plan.tail_sites.get(&i).is_some_and(|b| b.contains(&blk.id)));
        let plain = self.stops.is_some();
        let segments = if !plain { rmw_segments(f, blk, &self.singles, viewed) } else { HashMap::default() };
        self.anchored.clear();
        self.vectors.clear();
        let mut ii = 0;
        let polls = self.body_index.is_some_and(|i| self.plan.drop_polls.contains(&i));
        // A `may_release` op's poll, owed until the count bookkeeping after
        // it is done ([`MirInst::defers_release_poll`]).
        let mut owed = false;
        let memory_join = if plain { None } else { self.pair_memory(f) };
        if !plain && self.packed_sum(f) {
            ii = blk.insts.len();
        } else if !plain
            && let Some(op) = pair_op(f)
            && self.supports_pair(op)
            && let Some(Terminator::Return { lo: Some(lo), hi: Some(hi), .. }) = &blk.term
        {
            self.at(Some(f.op_loc(*lo)));
            self.emit_pair_op(f, op, &f.params, *lo, *hi)?;
            ii = blk.insts.len();
        }
        while ii < blk.insts.len() {
            let inst = &blk.insts[ii];
            if owed && !inst.defers_release_poll() {
                self.release_poll();
                owed = false;
            }
            self.stop_at(blk.id, ii);
            // An element update checks its element once: in view, both
            // the read and the store run unchecked; otherwise both as
            // they are.
            if let Some(&(jj, array, view)) = segments.get(&ii)
                && let MirInst::Index { index, .. } = inst
                && !covered.is_some_and(|c| c.contains(&(array, *index)))
                && !(tail && jj + 1 == blk.insts.len())
            {
                self.at(Some(f.op_loc(inst.dest())));
                let i = self.get(f, *index);
                let i = self.coerce(i, types::I64);
                let c = match view {
                    GuardView::Bytes => unreachable!("byte loads never start an update segment"),
                    GuardView::Singles => self.singles_has(array, i),
                    GuardView::Words { .. } => self.view_has(array, i, true),
                };
                // Math the copies share with the rest of the function is
                // computed here, once, in front of the test.
                let shared = segment_shared_math(f, blk, ii, jj, *index);
                self.anchor(f, &shared);
                let (fast, slow, cont) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(c, fast, &[], slow, &[]);
                self.b.set_cold_block(slow);
                let (views, dropped) = (self.block_views.clone(), self.maybe_dropped.clone());
                for (to, unchecked) in [(fast, Some((array, *index))), (slow, None)] {
                    self.b.switch_to_block(to);
                    self.block_views = views.clone();
                    self.maybe_dropped = dropped.clone();
                    for inst in &blk.insts[ii..=jj] {
                        self.lower_inst(f, inst, covered, unchecked, viewed, edge_bound)?;
                    }
                    self.b.ins().jump(cont, &[]);
                }
                self.b.switch_to_block(cont);
                // What either copy found stays in its copy.
                self.block_views = views;
                owed |= polls && blk.insts[ii..=jj].iter().any(MirInst::may_release);
                ii = jj + 1;
                continue;
            }
            if tail && ii + 1 == blk.insts.len() {
                if !(matches!(inst, MirInst::MatchPayload { dest, .. } if edge_bound.contains(dest))) {
                    self.at(Some(f.op_loc(inst.dest())));
                    self.tail_call(f, inst)?;
                }
                ii += 1;
                continue;
            }
            if let MirInst::ArrayLen { dest, array } = inst
                && cx.bound_array == Some(*array)
            {
                let n = self.view_len(self.views[array]);
                self.set(f, *dest, n);
                ii += 1;
                continue;
            }
            self.lower_inst(f, inst, covered, None, viewed, edge_bound)?;
            owed |= polls && inst.may_release();
            // A successful resume validated and rooted this handle. Snapshot
            // its tag before another call can advance it. The payload already
            // arrived in the return register.
            if let MirInst::ResumeCoro { handle, .. } = inst
                && let Some(MirInst::DoneCoro { dest, handle: queried }) = blk.insts.get(ii + 1)
                && handle == queried
            {
                let h = self.get(f, *handle);
                let state = self.b.ins().load(types::I8, MemFlagsData::trusted(), h, CORO_STATE_OFFSET);
                let done = self.b.ins().icmp_imm_s(IntCC::Equal, state, CORO_DONE);
                let word = self.b.ins().uextend(types::I64, done);
                self.set(f, *dest, word);
                ii += 1;
            }
            ii += 1;
        }
        if owed {
            self.release_poll();
        }
        if let Some(join) = memory_join {
            self.b.ins().jump(join, &[]);
            self.b.switch_to_block(join);
        }
        self.at(None);
        self.stop_at(blk.id, blk.insts.len());
        // A terminator has no site of its own, but its code is its line.
        self.src_at(f.term_loc(blk.id));
        if !tail {
            match self.known_arms.get(&blk.id) {
                Some(&dest) => self.term(f, cx.preds, blk.id, &Terminator::Jump { dest })?,
                None => self.term(f, cx.preds, blk.id, blk.term.as_ref().ok_or("no terminator")?)?,
            }
        }
        Ok(())
    }

    /// Lower one op of a block. `covered` are the accesses a loop guard
    /// checked, `unchecked` the one an element update's check covers
    /// (both run with no check of their own).
    fn lower_inst(
        &mut self,
        f: &MirFunc,
        inst: &MirInst,
        covered: Option<&HashSet<(ValueId, ValueId)>>,
        unchecked: Option<(ValueId, ValueId)>,
        viewed: &HashSet<ValueId>,
        edge_bound: &[ValueId],
    ) -> Result<(), String> {
        if let MirInst::MatchPayload { dest, .. } = inst
            && edge_bound.contains(dest)
        {
            return Ok(());
        }
        self.at(Some(f.op_loc(inst.dest())));
        if let Some(covered) = covered
            && let MirInst::Call { target, args, dest, dest_hi, dest_more } = inst
            && let Some(&op) = self.plan.pair_access.get(target)
            && dest_more.is_empty() && op.accepts(f, args, *dest, *dest_hi)
            && covered.contains(&(args[0], args[1]))
        {
            if let Some(v) = self.vector_access(f, op, args, *dest) {
                self.set_pair(f, *dest, dest_hi.unwrap(), v);
            }
            return Ok(());
        }
        self.guarded_now = match inst {
            MirInst::Index { array, index, .. } | MirInst::StoreIndex { array, index, .. }
                if covered.is_some_and(|c| c.contains(&(*array, *index))) || unchecked == Some((*array, *index)) =>
            {
                Some(*array)
            }
            _ => None,
        };
        let r = self.inst(f, inst);
        self.guarded_now = None;
        r?;
        drop_transfer(inst, viewed, &self.lazy_views, &mut self.maybe_dropped);
        Ok(())
    }

    fn inst(&mut self, f: &MirFunc, inst: &MirInst) -> Result<(), String> {
        match inst {
            MirInst::Const { dest, c } => {
                let x = match *c {
                    MirConst::I64(v) => self.b.ins().iconst(types::I64, v),
                    MirConst::F64(bits) => self.b.ins().f64const(f64::from_bits(bits)),
                    MirConst::Bool(v) => self.b.ins().iconst(types::I64, i64::from(v)),
                };
                self.set(f, *dest, x);
            }
            MirInst::Bin { dest, op, ty, lhs, rhs } => {
                let a = self.get(f, *lhs);
                let c = self.get(f, *rhs);
                let x = match op {
                    MirBinOp::Add if *ty == MirTy::I64 && self.in_range.contains(dest) => self.b.ins().iadd(a, c),
                    MirBinOp::Sub if *ty == MirTy::I64 && self.in_range.contains(dest) => self.b.ins().isub(a, c),
                    MirBinOp::Mul if *ty == MirTy::I64 && self.in_range.contains(dest) => self.b.ins().imul(a, c),
                    _ if *ty == MirTy::F64 => self.fbin(*op, a, c)?,
                    _ => self.ibin(*op, a, c)?,
                };
                self.set(f, *dest, x);
            }
            MirInst::Cmp { dest, op, ty, lhs, rhs } => {
                let a = self.get(f, *lhs);
                let c = self.get(f, *rhs);
                let t = if *ty == MirTy::F64 {
                    let cc = match op {
                        MirCmpOp::Lt => FloatCC::LessThan,
                        MirCmpOp::Le => FloatCC::LessThanOrEqual,
                        MirCmpOp::Gt => FloatCC::GreaterThan,
                        MirCmpOp::Ge => FloatCC::GreaterThanOrEqual,
                        MirCmpOp::Eq => FloatCC::Equal,
                        // `!=` is true when unordered.
                        MirCmpOp::Ne => FloatCC::NotEqual,
                        MirCmpOp::ULt | MirCmpOp::ULe | MirCmpOp::UGt | MirCmpOp::UGe => return Err("unsigned float compare".into()),
                    };
                    self.b.ins().fcmp(cc, a, c)
                } else {
                    self.b.ins().icmp(int_cc(*op), a, c)
                };
                let x = self.b.ins().uextend(types::I64, t);
                self.set(f, *dest, x);
            }
            // A conditional move: both words are computed already.
            MirInst::Select { dest, cond, then, els, .. } => {
                let c = self.get(f, *cond);
                let t = self.get(f, *then);
                let e = self.get(f, *els);
                let e = self.coerce(e, self.b.func.dfg.value_type(t));
                let x = self.b.ins().select(c, t, e);
                self.set(f, *dest, x);
            }
            MirInst::Unary { dest, op, src } => {
                let a = self.get(f, *src);
                let x = match (op, ty_of(f, *src)) {
                    (MirUnaryOp::Neg, MirTy::F64) => self.b.ins().fneg(a),
                    (MirUnaryOp::Neg, _) => {
                        let min = self.b.ins().icmp_imm_s(IntCC::Equal, a, i64::MIN);
                        self.bail_if(min, TRAP_OVERFLOW);
                        self.b.ins().ineg(a)
                    }
                    (MirUnaryOp::Not, MirTy::F64) => return Err("float not".into()),
                    (MirUnaryOp::Not, _) => {
                        let z = self.b.ins().icmp_imm_s(IntCC::Equal, a, 0);
                        self.b.ins().uextend(types::I64, z)
                    }
                };
                self.set(f, *dest, x);
            }
            MirInst::Cast { dest, kind, to, src } => {
                let a = self.get(f, *src);
                let from = ty_of(f, *src);
                let x = match kind {
                    MirCastKind::IntToFloat => self.b.ins().fcvt_from_sint(types::F64, a),
                    // Rust `as`: saturating, NaN is 0, as the runtime.
                    MirCastKind::FloatToInt => self.b.ins().fcvt_to_sint_sat(types::I64, a),
                    MirCastKind::RoundF32 => {
                        let single = self.round_single(f, *src, a)?;
                        if let Some(var) = self.single_var(*dest) {
                            self.b.def_var(var, single);
                        }
                        self.b.ins().fpromote(types::F64, single)
                    }
                    MirCastKind::Word => {
                        let (ft, tt) = (cl_ty(from), cl_ty(*to));
                        if ft == tt { a } else { self.b.ins().bitcast(tt, MemFlagsData::new(), a) }
                    }
                };
                self.set(f, *dest, x);
            }
            // Its word view came along each edge ([`Self::edge_phis`]).
            MirInst::Phi { dest, .. } => self.lane_view_of(f, *dest),
            MirInst::CodePtr { dest, target } => {
                let pc = *self.plan.pcs.get(target).ok_or("code pointer of a body with no body id")?;
                let x = self.b.ins().iconst(types::I64, i64::from(pc));
                self.set(f, *dest, x);
            }
            MirInst::HomeLoad { dest, home } => {
                let (base, off) = self.home_at(*home)?;
                let x = self.b.ins().load(types::I64, MemFlagsData::trusted(), base, off);
                self.set_word(f, *dest, x);
                self.view_of(f, *dest);
            }
            MirInst::HomeStore { dest, home, value } => {
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let (base, off) = self.home_at(*home)?;
                self.b.ins().store(MemFlagsData::trusted(), v, base, off);
                if numeric(ty_of(f, *dest)) {
                    let zero = self.b.ins().iconst(types::I64, 0);
                    self.set(f, *dest, zero);
                }
            }
            MirInst::KeepAlive { dest, value } => {
                self.keep_word(f, *value);
                if numeric(ty_of(f, *dest)) {
                    let zero = self.b.ins().iconst(types::I64, 0);
                    self.set(f, *dest, zero);
                }
            }
            MirInst::Probe { dest, id } => {
                let id = self.b.ins().iconst(types::I64, i64::from(*id));
                let cx = self.cx();
                self.b.ins().call(self.probe, &[cx, id]);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.set(f, *dest, zero);
            }
            MirInst::Call { dest, dest_hi, dest_more, target, args } => {
                // A `drop` called as a method: claim its finalizer first, and skip the call when it ran.
                let drop_pc = self
                    .by_label
                    .get(target)
                    .filter(|c| args.len() == 1 && self.plan.drops.contains(c))
                    .and_then(|_| self.plan.pcs.get(target).copied());
                let Some(pc) = drop_pc else {
                    return self.call(f, *dest, *dest_hi, dest_more, *target, args);
                };
                let pcv = self.b.ins().iconst(types::I64, i64::from(pc));
                let w = self.get(f, args[0]);
                let w = self.coerce(w, types::I64);
                let cx = self.cx();
                let c = self.b.ins().call(self.claim, &[cx, pcv, w]);
                let run = self.b.inst_results(c)[0];
                let (go, skip, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(run, go, &[], skip, &[]);
                self.b.switch_to_block(skip);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.set(f, *dest, zero);
                for h in dest_hi.iter().chain(dest_more) {
                    self.set(f, *h, zero);
                }
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(go);
                self.call(f, *dest, *dest_hi, dest_more, *target, args)?;
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                self.view_of(f, *dest);
            }
            MirInst::CallIndirect { dest, callee, args, dicts, pair } => {
                let c = self.get(f, *callee);
                let c = self.coerce(c, types::I64);
                let n = args.len();
                let words: Vec<_> = args
                    .iter()
                    .map(|&a| {
                        let x = self.get(f, a);
                        self.coerce(x, types::I64)
                    })
                    .collect();
                let prev = self.push_call();
                let join = self.b.create_block();
                self.b.append_block_param(join, types::I64);
                // A two-word result: the twin's words join `both`; a one-word
                // result reaches `join` and goes through `unpair`.
                let both = pair.map(|_| {
                    let both = self.b.create_block();
                    self.b.append_block_param(both, types::I64);
                    self.b.append_block_param(both, types::I64);
                    both
                });
                let slow = self.b.create_block();
                let t = MemFlagsData::trusted();
                if ty_of(f, *callee) != MirTy::I64 {
                    // A function value: its own code takes these words, or
                    // the call is one of the others (`define_value_call`).
                    let given_dicts = *dicts as usize;
                    let values = n - given_dicts;
                    if let Some(want) = direct_word(values, pair.is_some(), given_dicts != 0) {
                        let direct = self.b.create_block();
                        let has = self.b.ins().uload16(types::I64, t, c, FN_DIRECT_OFFSET);
                        let takes = self.b.ins().icmp_imm_u(IntCC::Equal, has, i64::from(want));
                        self.b.ins().brif(takes, direct, &[], slow, &[]);
                        self.b.switch_to_block(direct);
                        let code = self.b.ins().load(types::I64, t, c, FN_CODE_OFFSET);
                        let sig = self.value_sig(values, given_dicts, pair.is_some());
                        let given: Vec<_> = if given_dicts == 0 {
                            words.iter().copied().chain([c]).collect()
                        } else {
                            [c, words[n - 1]].into_iter().chain(words.iter().copied()).collect()
                        };
                        let call = self.b.ins().call_indirect(sig, code, &given);
                        let results = self.b.inst_results(call).to_vec();
                        match (both, &results[..]) {
                            (Some(both), &[lo, hi]) => self.b.ins().jump(both, &[lo.into(), hi.into()]),
                            _ => self.b.ins().jump(join, &[results[0].into()]),
                        };
                        self.b.set_cold_block(slow);
                    } else {
                        self.b.ins().jump(slow, &[]);
                    }
                    self.b.switch_to_block(slow);
                    let p = self.words_slot(f, args);
                    self.call_slow(c, p, n, *dicts, join, both);
                } else {
                    // A code offset, from a dictionary: a body that takes no
                    // more than the words given is entered on them as they
                    // are (`NATIVE_CTX_FAST`). A trait's method is also given
                    // its dictionary, which most bodies do not take: words
                    // past a body's own are not read.
                    let p = self.words_slot(f, args);
                    if pair.is_none() && *dicts == 0 {
                        let (table, direct) = (self.b.create_block(), self.b.create_block());
                        let cx = self.cx();
                        let len = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_FAST_LEN);
                        let within = self.b.ins().icmp(IntCC::UnsignedLessThan, c, len);
                        self.b.ins().brif(within, table, &[], slow, &[]);
                        self.b.switch_to_block(table);
                        let cx = self.cx();
                        let base = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_FAST);
                        let at = self.b.ins().ishl_imm_u(c, 3);
                        let at = self.b.ins().iadd(base, at);
                        let word = self.b.ins().load(types::I64, t, at, 0);
                        let arity = self.b.ins().ushr_imm_u(word, i64::from(FAST_ARITY_SHIFT));
                        let fits = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, arity, n as i64);
                        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, word, 0);
                        let ok = self.b.ins().band(fits, some);
                        self.b.ins().brif(ok, direct, &[], slow, &[]);
                        self.b.switch_to_block(direct);
                        let entry = self.b.ins().band_imm_u(word, ((1u64 << FAST_ARITY_SHIFT) - 1) as i64);
                        let cx = self.cx();
                        let call = self.b.ins().call_indirect(self.entry_sig, entry, &[cx, p]);
                        let w = self.b.inst_results(call)[0];
                        self.b.ins().jump(join, &[w.into()]);
                        self.b.set_cold_block(slow);
                    } else {
                        self.b.ins().jump(slow, &[]);
                    }
                    self.b.switch_to_block(slow);
                    self.call_slow(c, p, n, *dicts, join, both);
                }
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                let pair_words = match (pair, both) {
                    (Some((_, unpair)), Some(both)) => {
                        // `unpair` reads the two words from the one.
                        self.b.set_cold_block(join);
                        self.bail_on_helper();
                        let callee = *self.by_label.get(unpair).ok_or("unknown unpair body")?;
                        let fref = *self.module_refs.get(&callee).ok_or("unpair body not compiled")?;
                        let sig = self.b.func.dfg.ext_funcs[fref].signature;
                        let params: Vec<Type> = self.b.func.dfg.signatures[sig].params.iter().map(|p| p.value_type).collect();
                        let mut vals = Vec::with_capacity(params.len());
                        for (i, &want) in params.iter().enumerate() {
                            let x = if i == 0 { w } else { self.b.ins().iconst(types::I64, 0) };
                            vals.push(self.coerce(x, want));
                        }
                        let call = self.b.ins().call(fref, &vals);
                        let results = self.b.inst_results(call).to_vec();
                        let (lo, hi) = (results[0], *results.get(1).ok_or("unpair body returns one word")?);
                        let (lo, hi) = (self.coerce(lo, types::I64), self.coerce(hi, types::I64));
                        self.b.ins().jump(both, &[lo.into(), hi.into()]);
                        self.b.switch_to_block(both);
                        let ps = self.b.block_params(both);
                        Some((ps[0], ps[1]))
                    }
                    _ => None,
                };
                self.pop_call(prev);
                self.bail_on_helper();
                self.drop_views();
                match (pair_words, pair) {
                    (Some((lo, hi)), Some((h, _))) => {
                        self.set(f, *dest, lo);
                        self.set(f, *h, hi);
                    }
                    _ => self.set_word(f, *dest, w),
                }
                self.view_of(f, *dest);
            }
            MirInst::ResumeCoro { dest, handle, send } => {
                let h = self.get(f, *handle);
                let h = self.coerce(h, types::I64);
                let send = send.map(|s| {
                    let v = self.get(f, s);
                    let v = self.coerce(v, types::I64);
                    (v, self.b.ins().iconst(types::I64, 1))
                });
                let w = self.resume(h, send);
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::ByteScan { .. } | MirInst::VecLoop { .. } => {
                // A pure reduce compiles to a native loop; the rest runs the
                // runtime's `VScan` / `VLoop` kernels (`coil_native_vector`).
                if self.native_reduce(f, inst)? || self.native_store(f, inst)? || self.native_push(f, inst)? {
                    return Ok(());
                }
                if let (MirInst::ByteScan { dest, .. }, Some(w)) = (inst, self.scan_in_place(f, inst)) {
                    self.set(f, *dest, w);
                    return Ok(());
                }
                let (w, frame) = self.vector_lanes(f, inst);
                match inst {
                    MirInst::ByteScan { dest, .. } => self.set(f, *dest, w),
                    MirInst::VecLoop { dest, pos, stop, .. } => {
                        // A push may have moved the array's storage.
                        self.drop_views();
                        let d = self.b.ins().stack_load(types::I64, types::I64, frame, 0);
                        self.set(f, *dest, d);
                        if let Some(p) = pos {
                            let x = self.b.ins().stack_load(types::I64, types::I64, frame, 8);
                            self.set(f, *p, x);
                        }
                        if let Some(s) = stop {
                            self.set(f, *s, w);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            MirInst::Ffi { dest, op, operand, args } => {
                let o = self.b.ins().iconst(types::I64, i64::from(op.code()));
                let x = self.b.ins().iconst(types::I64, i64::from(*operand));
                let p = self.words_slot(f, args);
                let n = self.b.ins().iconst(types::I64, args.len() as i64);
                let roots = self.epoch_mark();
                let prev = self.push_call();
                let cx = self.cx();
                let call = self.b.ins().call(self.ffi, &[cx, o, x, p, n]);
                let w = self.b.inst_results(call)[0];
                self.pop_call(prev);
                self.epoch_check(roots);
                self.bail_on_helper();
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::ExternCall { dest, sig, args } => {
                let w = match direct_extern(sig, self.c_abi).filter(|call| self.direct_externs && self.cb_call_ok(sig, args, call)) {
                    Some(call) => self.direct_extern_call(f, *dest, sig, args, &call),
                    None => self.runtime_extern_call(f, *dest, sig, args),
                };
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::Yield { dest, value, from: true, receive, .. } => {
                // `yield from h`: resume `h` (sending what this generator's
                // resumer sent) and yield what it yields until it is done.
                let (lp, more, exit) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.append_block_param(lp, types::I64);
                self.b.append_block_param(lp, types::I64);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().jump(lp, &[zero.into(), zero.into()]);
                self.b.switch_to_block(lp);
                let send = self.b.block_params(lp)[0];
                let has = self.b.block_params(lp)[1];
                let h = self.get(f, *value);
                let h = self.coerce(h, types::I64);
                let w = self.resume(h, Some((send, has)));
                let h = self.get(f, *value);
                let h = self.coerce(h, types::I64);
                let cx = self.cx();
                let call = self.b.ins().call(self.coro_done, &[cx, h]);
                let done = self.b.inst_results(call)[0];
                self.b.ins().brif(done, exit, &[], more, &[]);
                self.b.switch_to_block(more);
                let (sent, missing) = self.gen_yield(f, *dest, w);
                let has = self.b.ins().bxor_imm_u(missing, 1);
                // A close unwinds from the yield (`coil_native_yield`),
                // the delegate suspended above this frame first.
                self.close_delegate(f, *value);
                self.bail_on_helper();
                self.drop_views();
                self.b.ins().jump(lp, &[sent.into(), has.into()]);
                self.b.switch_to_block(exit);
                self.set_word(f, *dest, if *receive { w } else { zero });
            }
            MirInst::Yield { dest, value, missing, .. } => {
                // The fiber suspends here; the resumer forwards the frame's
                // words while it is away (they are this call's roots).
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let (w, hi) = self.gen_yield(f, *dest, v);
                if let Some(flag) = missing {
                    self.set(f, *flag, hi);
                }
                // A close unwinds from the yield (`coil_native_yield`).
                self.bail_on_helper();
                self.drop_views();
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::DoneCoro { dest, handle } => {
                let h = self.get(f, *handle);
                let h = self.coerce(h, types::I64);
                let cx = self.cx();
                let call = self.b.ins().call(self.coro_done, &[cx, h]);
                let w = self.b.inst_results(call)[0];
                self.set_word(f, *dest, w);
            }
            // The yield area of the context (`NativeCtx::yield_more`).
            MirInst::YieldWord { dest, idx, value } => {
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let cx = self.cx();
                let at = NATIVE_CTX_YIELD_MORE + 8 * (i32::from(*idx) - 1);
                self.b.ins().store(MemFlagsData::trusted(), v, cx, at);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.set_word(f, *dest, zero);
            }
            MirInst::ResumeWord { dest, idx } => {
                let cx = self.cx();
                let at = NATIVE_CTX_YIELD_MORE + 8 * (i32::from(*idx) - 1);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, at);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().store(MemFlagsData::trusted(), zero, cx, at);
                self.set_word(f, *dest, w);
            }
            // The loop guard checked both the representation and the
            // complete index range. Emit just the load in the fast copy.
            MirInst::Index { dest, array, index, .. } if self.guarded_now == Some(*array) && f.byte_loads.contains(dest) => {
                let i = self.get(f, *index);
                let p = self.b.use_var(self.views[array].ptr);
                let at = self.b.ins().iadd(p, i);
                let w = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), at, 0);
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::Index { dest, array, index, .. } if self.singles.loads.contains_key(dest) => {
                self.single_index(f, *dest, *array, *index);
            }
            MirInst::Index { dest, array, index, .. } => {
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let (fast, slow, join) = self.in_view(f, *array, i, true);
                self.b.switch_to_block(fast);
                let at = self.element(*array, i);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(slow);
                // A `byte` element of a byte array, in its byte view.
                if f.byte_loads.contains(dest) {
                    let (bfast, helper) = self.in_byte_view(*array, i);
                    self.b.switch_to_block(bfast);
                    let ptr = self.views[array].ptr;
                    let p = self.b.use_var(ptr);
                    let at = self.b.ins().iadd(p, i);
                    let w = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), at, 0);
                    self.b.ins().jump(join, &[w.into()]);
                    self.b.switch_to_block(helper);
                }
                // A number element of an `f32` array, in its singles view.
                if ty_of(f, *dest) == MirTy::F64 {
                    let (sfast, helper) = self.in_singles_view(*array, i);
                    self.b.switch_to_block(sfast);
                    let at = self.b.block_params(sfast)[0];
                    let s = self.b.ins().load(types::F32, MemFlagsData::trusted(), at, 0);
                    let d = self.b.ins().fpromote(types::F64, s);
                    let w = self.b.ins().bitcast(types::I64, MemFlagsData::new(), d);
                    self.b.ins().jump(join, &[w.into()]);
                    self.b.switch_to_block(helper);
                }
                let w = self.index_helper(a, i);
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::ArrayLen { dest, array }
                if self.fresh_views.contains(array)
                    && ty_of(f, *array) == MirTy::HeapRef
                    && !self.stored.contains(array)
                    && !self.lane_views.contains_key(array) =>
            {
                self.first_len(f, *dest, *array);
            }
            MirInst::ArrayLen { dest, array } => {
                let a = self.get(f, *array);
                let view = self.views[array];
                let ok_var = view.ok;
                let ok = self.b.use_var(ok_var);
                let ok = self.view_has_len(ok);
                let mut ok = self.b.ins().uextend(types::I64, ok);
                let mut n = self.view_len(view);
                // A lane array's element count, from its lane view.
                if let Some(&(lane_ok, _, lane_len)) = self.lane_views.get(array) {
                    let lane_ok = self.b.use_var(lane_ok);
                    let lane_ok = self.b.ins().icmp_imm_s(IntCC::Equal, lane_ok, 1);
                    let lane_ok = self.b.ins().uextend(types::I64, lane_ok);
                    let lane_len = self.b.use_var(lane_len);
                    n = self.b.ins().select(ok, n, lane_len);
                    ok = self.b.ins().bor(ok, lane_ok);
                }
                let fast = self.b.create_block();
                let slow = self.b.create_block();
                let join = self.b.create_block();
                self.b.append_block_param(join, types::I64);
                self.b.ins().brif(ok, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                self.b.ins().jump(join, &[n.into()]);
                // A word view dropped since it was taken: take it again.
                self.b.switch_to_block(slow);
                let (refill, helper) = (self.b.create_block(), self.b.create_block());
                if !self.maybe_dropped.contains(array) {
                    self.b.ins().jump(helper, &[]);
                    self.b.switch_to_block(refill);
                    self.b.ins().jump(helper, &[]);
                } else {
                let state = self.b.use_var(ok_var);
                let unknown = self.b.ins().icmp_imm_s(IntCC::Equal, state, VIEW_UNKNOWN);
                self.b.ins().brif(unknown, refill, &[], helper, &[]);
                self.b.set_cold_block(refill);
                self.b.switch_to_block(refill);
                self.fill_view(f, *array, false);
                let state = self.b.use_var(ok_var);
                let known = self.view_has_len(state);
                let n = self.view_len(view);
                self.b.ins().brif(known, join, &[n.into()], helper, &[]);
                }
                self.b.switch_to_block(helper);
                // A string's length in place (no view holds one).
                let sl = STRING_SLOTS;
                if ty_of(f, *array) == MirTy::HeapRef {
                    let a = self.coerce(a, types::I64);
                    let (kind_b, str_b, call_b) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                    self.b.ins().brif(a, kind_b, &[], call_b, &[]);
                    self.b.switch_to_block(kind_b);
                    let kd = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), a, sl.kind_at as i32);
                    let is = self.b.ins().icmp_imm_s(IntCC::Equal, kd, i64::from(sl.kind));
                    self.b.ins().brif(is, str_b, &[], call_b, &[]);
                    self.b.switch_to_block(str_b);
                    let n = self.inline_str_len(a);
                    self.b.ins().jump(join, &[n.into()]);
                    self.b.switch_to_block(call_b);
                }
                let call = self.b.ins().call(self.len, &[a]);
                let w = self.b.inst_results(call)[0];
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                self.set(f, *dest, w);
            }
            MirInst::ProductLoad { dest, object, slot } => {
                let o = self.get(f, *object);
                let o = self.coerce(o, types::I64);
                let (fast, slow) = self.field_slot(*object, o, *slot, false);
                self.b.switch_to_block(slow);
                let args = self.bail_args(TRAP_HELPER);
                self.b.ins().jump(self.bail, &args);
                self.b.switch_to_block(fast);
                // Past here the object's view is taken, with all its slots.
                if self.fixed_views.contains_key(object)
                    && let Some(b) = self.mir_block
                {
                    self.fixed_now.insert(*object);
                    self.fixed_reads.entry(*object).or_default().insert(b);
                }
                let at = self.b.block_params(fast)[0];
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::StoreIndex { dest, array, index, value, .. }
                if (self.singles.vars.contains(value) || self.singles.consts.contains_key(value))
                    && ty_of(f, *value) == MirTy::F64 =>
            {
                self.single_store_index(f, *dest, *array, *index, *value);
            }
            MirInst::StoreIndex { dest, array, index, value, scalar, owned, .. } => {
                // A store goes in place in a plain view
                // when it can count the store itself: the new word gains an
                // owner and the old one loses one. A word that may or may
                // not be an object stays in place only when neither the new
                // nor the old one can be; the helper counts the rest.
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let vt = ty_of(f, *value);
                // A number element's old and new words are numbers.
                let number = !counted_inline(vt) && (*scalar || matches!(vt, MirTy::F64 | MirTy::Bool));
                if number {
                    // Stored here, before the view branch: into the element
                    // in view, into scratch otherwise (the paths below then
                    // store it). Cranelift computes a pure value where it is
                    // first used, and again in each later block that use's
                    // block does not dominate: stored in the in-view arm, the
                    // arithmetic of `v` ran again for the next store and the
                    // loop's back edge (see `single_store_index`).
                    let c = self.view_has(*array, i, true);
                    let at = self.element(*array, i);
                    let scratch = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
                    let at = self.b.ins().select(c, at, scratch);
                    self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                }
                let (fast, slow, join) = self.in_view_as(f, *array, i, false, true);
                self.b.switch_to_block(fast);
                let at = self.element(*array, i);
                if number {
                    // In view: stored above, unless the view was taken again
                    // on the way here.
                    if self.maybe_dropped.contains(array) {
                        self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                    }
                    self.b.ins().jump(join, &[]);
                } else if counted_inline(vt) {
                    let old = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                    self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                    let plan = field_transfer(*value, *owned);
                    if plan.discharge {
                        // The distinct frame register can alias the stored
                        // value at runtime. Preserve the fused handoff.
                        self.owned_moves_in(f, v, *value, *owned);
                    } else if plan.acquire {
                        self.emit_hook(RETAIN, v);
                    } else {
                        self.mark_moved(v, *value);
                    }
                    if plan.retire {
                        self.emit_hook(RELEASE, old);
                    }
                    self.b.ins().jump(join, &[]);
                } else {
                    let (obj, plain) = self.maybe_object(v);
                    self.b.switch_to_block(obj);
                    self.b.ins().jump(slow, &[]);
                    self.b.switch_to_block(plain);
                    let old = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                    let (obj, plain) = self.maybe_object(old);
                    self.b.switch_to_block(obj);
                    self.b.ins().jump(slow, &[]);
                    self.b.switch_to_block(plain);
                    self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                    self.b.ins().jump(join, &[]);
                }
                self.b.switch_to_block(slow);
                // A byte into a byte array, in its byte view (a byte holds
                // no object). Anything else takes the helper, which may
                // move a byte array's storage to words.
                let helper = if vt == MirTy::F64 {
                    // A double that is exactly a single, into an `f32` array
                    // in its singles view.
                    let (sin, helper) = self.in_singles_view(*array, i);
                    self.b.switch_to_block(sin);
                    let at = self.b.block_params(sin)[0];
                    let sstore = self.b.create_block();
                    let s = if self.singles.vars.contains(value) || self.singles.consts.contains_key(value) {
                        // A `float32` value: a single already.
                        let s = self.single_of(f, *value);
                        self.b.ins().jump(sstore, &[]);
                        s
                    } else {
                        let d = self.b.ins().bitcast(types::F64, MemFlagsData::new(), v);
                        let s = self.b.ins().fdemote(types::F32, d);
                        let back = self.b.ins().fpromote(types::F64, s);
                        let back = self.b.ins().bitcast(types::I64, MemFlagsData::new(), back);
                        let fits = self.b.ins().icmp(IntCC::Equal, back, v);
                        self.b.ins().brif(fits, sstore, &[], helper, &[]);
                        s
                    };
                    self.b.switch_to_block(sstore);
                    self.b.ins().store(MemFlagsData::trusted(), s, at, 0);
                    self.b.ins().jump(join, &[]);
                    helper
                } else if vt == MirTy::I64 {
                    let (bin, helper) = self.in_byte_view(*array, i);
                    self.b.switch_to_block(bin);
                    let bstore = self.b.create_block();
                    let small = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, v, 255);
                    self.b.ins().brif(small, bstore, &[], helper, &[]);
                    self.b.switch_to_block(bstore);
                    let ptr = self.views[array].ptr;
                    let p = self.b.use_var(ptr);
                    let at = self.b.ins().iadd(p, i);
                    self.b.ins().istore8(MemFlagsData::trusted(), v, at, 0);
                    self.b.ins().jump(join, &[]);
                    helper
                } else {
                    slow
                };
                self.b.switch_to_block(helper);
                self.store_helper(a, i, v);
                // The helper counted the word: the frame's owner goes.
                if counted_inline(vt) {
                    self.owned_released(f, *owned);
                }
                // Only a word that is not a byte moves byte storage.
                if store_may_widen(f, *value) {
                    let wide = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, v, 255);
                    let (moved, kept) = (self.b.create_block(), self.b.create_block());
                    self.b.ins().brif(wide, moved, &[], kept, &[]);
                    self.b.set_cold_block(moved);
                    self.b.switch_to_block(moved);
                    self.drop_byte_views();
                    self.b.ins().jump(kept, &[]);
                    self.b.switch_to_block(kept);
                }
                // Any word may move `f32` storage to words.
                self.drop_singles_views();
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                let v = self.get(f, *value);
                self.set(f, *dest, v);
            }
            MirInst::HeapFieldStore { dest, object, value, index, scalar, owned } => {
                let o = self.get(f, *object);
                let o = self.coerce(o, types::I64);
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let join = self.b.create_block();
                let vt = ty_of(f, *value);
                // A run that keeps counts stores in place too when the word's
                // type says whether it is an object: the new word gains an
                // owner, the old one loses one (reference-count plan step 6).
                // A number field's old and new words are numbers (`scalar`).
                let inline = counted_inline(vt) || *scalar || matches!(vt, MirTy::F64 | MirTy::Bool);
                if inline {
                    // In place when the object is an instance.
                    let (fast, slow) = self.field_slot(*object, o, *index, true);
                    self.b.switch_to_block(fast);
                    let at = self.b.block_params(fast)[0];
                    if counted_inline(vt) {
                        let old = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                        self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                        let plan = field_transfer(*value, *owned);
                        if plan.discharge {
                            // The distinct frame register can alias the stored
                            // value at runtime. Preserve the fused handoff.
                            self.owned_moves_in(f, v, *value, *owned);
                        } else if plan.acquire {
                            self.emit_hook(RETAIN, v);
                        } else {
                            self.mark_moved(v, *value);
                        }
                        if plan.retire {
                            self.emit_hook(RELEASE, old);
                        }
                    } else {
                        self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                    }
                    self.b.ins().jump(join, &[]);
                    self.b.switch_to_block(slow);
                }
                let i = self.b.ins().iconst(types::I64, i64::from(*index));
                let cx = self.cx();
                self.call_checked(self.set_field, &[cx, o, i, v]);
                // The helper counted the word: the frame's owner goes.
                if counted_inline(vt) {
                    self.owned_released(f, *owned);
                }
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                self.set(f, *dest, v);
            }
            MirInst::RcReuse { dest, src, moved } => {
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let t = MemFlagsData::trusted();
                let done = self.b.create_block();
                self.b.append_block_param(done, types::I64);
                let (helper, shared) = (self.b.create_block(), self.b.create_block());
                // An object someone else still owns loses this owner in
                // place, as `rc.dec` does, and keeps no slot: the helper is
                // for a last owner (or an immortal).
                let (object, none) = self.maybe_object(s);
                self.b.switch_to_block(none);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().jump(done, &[zero.into()]);
                self.b.switch_to_block(object);
                let o = self.b.ins().band_imm_u(s, !1i64);
                // Another thread's heap may name it: the helper counts it.
                if self.plan.shares {
                    let local = self.b.create_block();
                    self.xheap_test(o, helper, local);
                    self.b.switch_to_block(local);
                }
                let c = self.b.ins().uload32(t, o, HEADER_COUNT_OFFSET);
                let (last, test) = (self.b.create_block(), self.b.create_block());
                let one = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, c, 1);
                self.b.ins().brif(one, last, &[], test, &[]);
                self.b.switch_to_block(test);
                let immortal = self.b.ins().icmp_imm_s(IntCC::Equal, c, i64::from(COUNT_IMMORTAL));
                self.b.ins().brif(immortal, helper, &[], shared, &[]);
                // The last owner: the lean helper, which knows the word an
                // object of this heap.
                self.b.switch_to_block(last);
                let m = self.b.ins().iconst(types::I64, i64::from(*moved));
                let cx = self.cx();
                let call = self.b.ins().call(self.rc_take, &[cx, s, m]);
                let slot = self.b.inst_results(call)[0];
                self.b.ins().jump(done, &[slot.into()]);
                self.b.switch_to_block(shared);
                let n = self.b.ins().iadd_imm_s(c, -1);
                self.b.ins().istore32(t, n, o, HEADER_COUNT_OFFSET);
                // The moved words gain the owners the body did not count.
                for i in 0..32u32 {
                    if *moved & (1 << i) == 0 {
                        continue;
                    }
                    let ty = f.blocks.iter().flat_map(|b| &b.insts).find_map(|inst| match inst {
                        MirInst::MatchPayload { dest, scrutinee, index } | MirInst::ProductLoad { dest, object: scrutinee, slot: index } if scrutinee == src && *index == i => Some(ty_of(f, *dest)),
                        _ => None,
                    });
                    let w = self.payload(f, *src, s, i);
                    if ty.is_some_and(counted_inline) {
                        self.emit_hook(RETAIN, w);
                    } else {
                        let (call, join) = self.maybe_object(w);
                        self.b.switch_to_block(call);
                        let zero = self.b.ins().iconst(types::I64, 0);
                        let cx = self.cx();
                        self.b.ins().call(self.rc, &[cx, w, zero]);
                        self.b.ins().jump(join, &[]);
                        self.b.switch_to_block(join);
                    }
                }
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().jump(done, &[zero.into()]);
                self.b.switch_to_block(helper);
                let moved = self.b.ins().iconst(types::I64, i64::from(*moved));
                let cx = self.cx();
                let call = self.b.ins().call(self.rc_reuse, &[cx, s, moved]);
                let slot = self.b.inst_results(call)[0];
                self.b.ins().jump(done, &[slot.into()]);
                self.b.switch_to_block(done);
                let slot = self.b.block_params(done)[0];
                self.set(f, *dest, slot);
            }
            MirInst::Alloc { dest, kind, elems, kinds } | MirInst::AllocAt { dest, kind, elems, kinds, .. } => {
                let words = elems;
                // A slot `RcReuse` kept (`0`: none).
                let reuse = match inst {
                    MirInst::AllocAt { slot: Some(slot), .. } => {
                        let s = self.get(f, *slot);
                        Some(self.coerce(s, types::I64))
                    }
                    _ => None,
                };
                // Payload words the frame's owner moves into (`0`: none).
                let owned = match inst {
                    MirInst::AllocAt { owned, .. } => *owned,
                    _ => 0,
                };
                // An opaque body's `int` words may be objects: their kinds
                // stay unknown.
                let packed = || {
                    common::pack_word_kinds(words.iter().map(|w| match ty_of(f, *w) {
                        MirTy::I64 | MirTy::MaybeObj if f.opaque_words => common::WORD_UNKNOWN,
                        t => word_kind(t),
                    }))
                };
                let AllocCall { code, n, extra, last } =
                    alloc_call(*kind, words.len(), *kinds, packed, |t| self.plan.pcs.get(&t).copied()).map_err(|_| {
                        if matches!(kind, MirAllocKind::Coro { .. }) {
                            "generator of a body with no body id"
                        } else {
                            "function value of a body with no body id"
                        }
                    })?;
                // A unit variant is one shared immortal object per tag: read
                // from the table in the thread's state once it exists
                // (`coil_rt::unit_enum`), without a call.
                let unit_join = match kind {
                    MirAllocKind::Enum { tag } if words.is_empty() && reuse.is_none() && (*tag as usize) < COIL_RT_UNITS_LEN => {
                        let t = MemFlagsData::trusted();
                        let (have_heap, hit, slow, uj) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                        self.b.append_block_param(uj, types::I64);
                        let cx = self.cx();
                        let heap = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_RT);
                        self.b.ins().brif(heap, have_heap, &[], slow, &[]);
                        self.b.switch_to_block(have_heap);
                        let at = COIL_RT_UNITS + 8 * (*tag as i32);
                        let w = self.b.ins().load(types::I64, t, heap, at);
                        self.b.ins().brif(w, hit, &[], slow, &[]);
                        self.b.switch_to_block(hit);
                        self.b.ins().jump(uj, &[w.into()]);
                        self.b.set_cold_block(slow);
                        self.b.switch_to_block(slow);
                        Some(uj)
                    }
                    _ => None,
                };
                let born = self.born.contains(dest);
                let inline = inline_shape(*kind, words.len(), extra).and_then(inline_object);
                let join = inline.map(|obj| {
                    let join = self.b.create_block();
                    self.b.append_block_param(join, types::I64);
                    // An arena region's object (step 4c), in a fresh slot of
                    // the region: never one a dead object left.
                    let region = reuse.is_none() && self.plan.region_alloc.is_some() && f.region_allocs.contains(dest);
                    // A frame object (escape plan step 6): in a stack slot
                    // of this body, which the helper never sees.
                    let frame = reuse.is_none() && !self.is_pad && self.body_index.is_some_and(|i| self.plan.frame_allocs.get(&i).is_some_and(|s| s.contains(dest)));
                    let place = if frame {
                        // One slot per allocation, however often its code is
                        // emitted.
                        let slot = match self.frame_slots.get(dest) {
                            Some(&slot) => slot,
                            None => {
                                // The image fills the object's slot, which
                                // may be longer than the object.
                                let bytes = obj.slot.max(8 * obj.image.len() as u32);
                                let slot = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, bytes, 3));
                                self.frame_slots.insert(*dest, slot);
                                slot
                            }
                        };
                        Place::Frame(slot)
                    } else if region {
                        Place::Region
                    } else {
                        Place::Heap
                    };
                    self.inline_alloc(f, &obj, *kind, words, extra, join, reuse, owned, born, place);
                    join
                });
                // The runtime's allocation takes the slot (or gives it back).
                if let Some(slot) = reuse {
                    let cx = self.cx();
                    self.b.ins().call(self.offer_slot, &[cx, slot]);
                }
                let p = match last {
                    Some(w) => self.words_slot_with(f, words, Some(w as i64)),
                    None => self.words_slot(f, words),
                };
                let code = self.b.ins().iconst(types::I64, code as i64);
                let n = self.b.ins().iconst(types::I64, n as i64);
                let extra = self.b.ins().iconst(types::I64, extra as i64);
                let cx = self.cx();
                let call = self.call_checked(self.alloc, &[cx, code, p, n, extra]);
                let mut w = self.b.inst_results(call)[0];
                // A function value's own code: what its calls enter.
                if let Some(&(code, direct)) = self.value_codes.get(dest) {
                    let t = MemFlagsData::trusted();
                    let code = self.b.ins().func_addr(types::I64, code);
                    self.b.ins().store(t, code, w, FN_CODE_OFFSET);
                    let direct = self.b.ins().iconst(types::I64, i64::from(direct));
                    self.b.ins().istore16(t, direct, w, FN_DIRECT_OFFSET);
                }
                // The runtime made it uncounted: the frame's count goes in.
                if born {
                    self.emit_hook(RETAIN, w);
                }
                // The runtime counted every word: an owned one gives the
                // frame's owner back (the object holds one, so none frees).
                for (i, &e) in words.iter().enumerate() {
                    if i < 32 && owned & (1 << i) != 0 {
                        let x = self.get(f, e);
                        let x = self.coerce(x, types::I64);
                        if counted_inline(ty_of(f, e)) {
                            self.emit_hook(RELEASE, x);
                        } else {
                            let one = self.b.ins().iconst(types::I64, 1);
                            let cx = self.cx();
                            self.b.ins().call(self.rc, &[cx, x, one]);
                        }
                    }
                }
                if let Some(join) = join {
                    self.b.ins().jump(join, &[w.into()]);
                    self.b.switch_to_block(join);
                    w = self.b.block_params(join)[0];
                }
                if let Some(uj) = unit_join {
                    self.b.ins().jump(uj, &[w.into()]);
                    self.b.switch_to_block(uj);
                    w = self.b.block_params(uj)[0];
                }
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::ArrayPush { dest, array, value, owned } => {
                let a = self.get(f, *array);
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let l = ARRAY_SLOTS;
                // An owned push hands the array the frame's owner of the
                // word: the helper counts it, so the frame's goes after it.
                let moved = owned.filter(|_| counted_inline(ty_of(f, *value)));
                // In place when the array holds words and has room: the
                // element goes after the last, the length grows by one and
                // the element gains an owner, as the helper does. Otherwise
                // (bytes, lanes, a full `Vec`) the helper, which may move
                // the storage.
                let t = MemFlagsData::trusted();
                let (kind_b, words_b, room_b, fast, slow, join) =
                    (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                let (bytes_b, byte_fits, bytes_fast) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(a, kind_b, &[], slow, &[]);
                self.b.switch_to_block(kind_b);
                let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
                let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
                self.b.ins().brif(is, words_b, &[], slow, &[]);
                self.b.switch_to_block(words_b);
                let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
                let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
                self.b.ins().brif(is, room_b, &[], bytes_b, &[]);
                // Packed bytes: a value that fits a byte goes in place
                // when there is room. Byte storage has no word view and
                // holds no references, so only the new name's view is
                // taken again at its next access.
                self.b.switch_to_block(bytes_b);
                let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
                let small = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, v, 255);
                let ok = self.b.ins().band(is, small);
                // Singles: a `float` that a single holds exactly goes in
                // place when there is room, as a byte does.
                let single_b = if ty_of(f, *value) == MirTy::F64 { Some(self.b.create_block()) } else { None };
                self.b.ins().brif(ok, byte_fits, &[], single_b.unwrap_or(slow), &[]);
                if let Some(single_b) = single_b {
                    self.b.switch_to_block(single_b);
                    let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.singles_tag));
                    let x = self.coerce(v, types::F64);
                    let d = self.b.ins().fdemote(types::F32, x);
                    let back = self.b.ins().fpromote(types::F64, d);
                    let back = self.coerce(back, types::I64);
                    let exact = self.b.ins().icmp(IntCC::Equal, back, v);
                    let slen = self.b.ins().load(types::I64, t, a, l.singles_len_at as i32);
                    let scap = self.b.ins().load(types::I64, t, a, l.singles_cap_at as i32);
                    let room = self.b.ins().icmp(IntCC::UnsignedLessThan, slen, scap);
                    let ok = self.b.ins().band(is, exact);
                    let ok = self.b.ins().band(ok, room);
                    let single_fast = self.b.create_block();
                    self.b.ins().brif(ok, single_fast, &[], slow, &[]);
                    self.b.switch_to_block(single_fast);
                    let sptr = self.b.ins().load(types::I64, t, a, l.singles_ptr_at as i32);
                    let off = self.b.ins().ishl_imm_u(slen, 2);
                    let at = self.b.ins().iadd(sptr, off);
                    self.b.ins().store(t, d, at, 0);
                    let sn = self.b.ins().iadd_imm_s(slen, 1);
                    self.b.ins().store(t, sn, a, l.singles_len_at as i32);
                    // The storage did not move: another name of it (a
                    // singles view with the old length) takes its view
                    // again; this array's is in hand.
                    let others: Vec<_> = self.views.iter().filter(|(id, _)| **id != *array && **id != *dest && self.may_read_here(**id)).map(|(_, v)| *v).collect();
                    for v in others {
                        let p = self.b.use_var(v.ptr);
                        let same = self.b.ins().icmp(IntCC::Equal, p, sptr);
                        self.drop_view_if(v, v.singles, same);
                    }
                    self.set(f, *dest, a);
                    for id in [*array, *dest] {
                        if let Some(&v) = self.views.get(&id) {
                            let singles = self.b.ins().iconst(types::I64, VIEW_SINGLES as i64);
                            let zero = self.b.ins().iconst(types::I64, 0);
                            self.b.def_var(v.ok, singles);
                            self.b.def_var(v.ptr, sptr);
                            self.b.def_var(v.words, zero);
                            self.b.def_var(v.bytes, zero);
                            self.b.def_var(v.singles, sn);
                        }
                    }
                    self.b.ins().jump(join, &[]);
                }
                self.b.switch_to_block(byte_fits);
                let blen = self.b.ins().load(types::I64, t, a, l.bytes_len_at as i32);
                let bcap = self.b.ins().load(types::I64, t, a, l.bytes_cap_at as i32);
                let room = self.b.ins().icmp(IntCC::UnsignedLessThan, blen, bcap);
                self.b.ins().brif(room, bytes_fast, &[], slow, &[]);
                self.b.switch_to_block(bytes_fast);
                let bptr = self.b.ins().load(types::I64, t, a, l.bytes_ptr_at as i32);
                let at = self.b.ins().iadd(bptr, blen);
                self.b.ins().istore8(t, v, at, 0);
                let bn = self.b.ins().iadd_imm_s(blen, 1);
                self.b.ins().store(t, bn, a, l.bytes_len_at as i32);
                // The storage did not move: another name of it (a byte
                // view with the old length) takes its view again; this
                // array's is in hand.
                let others: Vec<_> = self.views.iter().filter(|(id, _)| **id != *array && **id != *dest && self.may_read_here(**id)).map(|(_, v)| *v).collect();
                for v in others {
                    let p = self.b.use_var(v.ptr);
                    let same = self.b.ins().icmp(IntCC::Equal, p, bptr);
                    self.drop_view_if(v, v.bytes, same);
                }
                self.set(f, *dest, a);
                for id in [*array, *dest] {
                    if let Some(&v) = self.views.get(&id) {
                        let bytes = self.b.ins().iconst(types::I64, VIEW_BYTES as i64);
                        let zero = self.b.ins().iconst(types::I64, 0);
                        self.b.def_var(v.ok, bytes);
                        self.b.def_var(v.ptr, bptr);
                        self.b.def_var(v.words, zero);
                        self.b.def_var(v.bytes, bn);
                        self.b.def_var(v.singles, zero);
                    }
                }
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(room_b);
                let len = self.b.ins().load(types::I64, t, a, l.len_at as i32);
                let cap = self.b.ins().load(types::I64, t, a, l.cap_at as i32);
                let room = self.b.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                self.b.ins().brif(room, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                let ptr = self.b.ins().load(types::I64, t, a, l.ptr_at as i32);
                let off = self.b.ins().ishl_imm_u(len, 3);
                let at = self.b.ins().iadd(ptr, off);
                self.b.ins().store(t, v, at, 0);
                let n = self.b.ins().iadd_imm_s(len, 1);
                self.b.ins().store(t, n, a, l.len_at as i32);
                let one = self.b.ins().iconst(types::I8, 1);
                self.b.ins().store(t, one, a, l.refs_at as i32);
                let vt = ty_of(f, *value);
                if counted_inline(vt) {
                    let plan = push_transfer(*value, moved);
                    if plan.discharge {
                        // Distinct registers can still alias at runtime.
                        self.owned_moves_in(f, v, *value, moved);
                    } else if plan.acquire {
                        self.emit_hook(RETAIN, v);
                    } else {
                        self.mark_moved(v, *value);
                    }
                } else if !matches!(vt, MirTy::F64 | MirTy::Bool) {
                    // A word that may name an object: the runtime counts it
                    // by the array's element kind.
                    let (call, done) = self.maybe_object(v);
                    self.b.switch_to_block(call);
                    let zero = self.b.ins().iconst(types::I64, 0);
                    let cx = self.cx();
                    self.b.ins().call(self.rc, &[cx, v, zero]);
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(done);
                }
                // The storage did not move: another array's view stays,
                // and one of this array's storage (another name of it,
                // with the old length) is taken again at its next access.
                // Its own view is in hand.
                let others: Vec<_> = self.views.iter().filter(|(id, _)| **id != *array && **id != *dest && self.may_read_here(**id)).map(|(_, v)| *v).collect();
                for v in others {
                    let p = self.b.use_var(v.ptr);
                    let same = self.b.ins().icmp(IntCC::Equal, p, ptr);
                    self.drop_view_if(v, v.words, same);
                }
                self.drop_lane_views_at(ptr);
                self.set(f, *dest, a);
                for id in [*array, *dest] {
                    if let Some(&v) = self.views.get(&id) {
                        let plain = self.b.ins().iconst(types::I64, VIEW_PLAIN as i64);
                        let zero = self.b.ins().iconst(types::I64, 0);
                        self.b.def_var(v.ok, plain);
                        self.b.def_var(v.ptr, ptr);
                        self.b.def_var(v.words, n);
                        self.b.def_var(v.bytes, zero);
                        self.b.def_var(v.singles, zero);
                    }
                }
                self.b.ins().jump(join, &[]);
                self.b.set_cold_block(slow);
                self.b.switch_to_block(slow);
                let cx = self.cx();
                let call = self.call_checked(self.array_push, &[cx, a, v]);
                let w = self.b.inst_results(call)[0];
                self.owned_released(f, moved);
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
            }
            MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, shape } if !dest_more.is_empty() => {
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let i = self.coerce(i, types::I64);
                let dests: Vec<ValueId> = [*dest, *dest_hi].into_iter().chain(dest_more.iter().copied()).collect();
                let k = dests.len();
                // In place when the array is in lanes and `i` in bounds;
                // otherwise the helper (a boxed element, a trap).
                let (fast, slow) = self.in_lane_view(f, *array, i);
                let join = self.b.create_block();
                for _ in 0..k {
                    self.b.append_block_param(join, types::I64);
                }
                self.b.switch_to_block(fast);
                let at = self.lane_element(*array, i);
                let words: Vec<cranelift_codegen::ir::BlockArg> = (0..k).map(|n| self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 8 * n as i32).into()).collect();
                self.b.ins().jump(join, &words);
                self.b.switch_to_block(slow);
                let kk = self.wide_shape_k(k, shape, 0);
                let out = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
                let cx = self.cx();
                self.call_checked(self.lane_index_wide, &[cx, a, i, kk, out]);
                let words: Vec<cranelift_codegen::ir::BlockArg> = (0..k).map(|n| self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 8 * n as i32).into()).collect();
                self.b.ins().jump(join, &words);
                self.b.switch_to_block(join);
                let words = self.b.block_params(join).to_vec();
                for (d, w) in dests.into_iter().zip(words) {
                    self.set_word(f, d, w);
                }
            }
            MirInst::LaneIndex { dest, dest_hi, array, index, .. } => {
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let i = self.coerce(i, types::I64);
                // In place when the array is in lanes and `i` in bounds;
                // otherwise the helper (a boxed element, a trap).
                let (fast, slow) = self.in_lane_view(f, *array, i);
                let join = self.b.create_block();
                self.b.append_block_param(join, types::I64);
                self.b.append_block_param(join, types::I64);
                self.b.switch_to_block(fast);
                let at = self.lane_element(*array, i);
                let lo = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                let hi = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 8);
                self.b.ins().jump(join, &[lo.into(), hi.into()]);
                self.b.switch_to_block(slow);
                let cx = self.cx();
                let call = self.call_checked(self.lane_index, &[cx, a, i]);
                let lo = self.b.inst_results(call)[0];
                let cx = self.cx();
                let hi = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_RET_HI);
                self.b.ins().jump(join, &[lo.into(), hi.into()]);
                self.b.switch_to_block(join);
                let (lo, hi) = (self.b.block_params(join)[0], self.b.block_params(join)[1]);
                self.set_word(f, *dest, lo);
                self.set_word(f, *dest_hi, hi);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, more, shape } if !more.is_empty() => {
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let i = self.coerce(i, types::I64);
                let mut words = Vec::with_capacity(2 + more.len());
                for v in [*lo, *hi].iter().chain(more) {
                    let w = self.get(f, *v);
                    words.push(self.coerce(w, types::I64));
                }
                // In place when the array is in lanes and `i` in bounds and
                // the words are numbers, so no count changes; a heap leaf's
                // store the helper counts.
                let (fast, slow) = self.in_lane_view(f, *array, i);
                let join = self.b.create_block();
                self.b.switch_to_block(fast);
                if shape.tag_mask == 0 {
                    let at = self.lane_element(*array, i);
                    for (n, &w) in words.iter().enumerate() {
                        self.b.ins().store(MemFlagsData::trusted(), w, at, 8 * n as i32);
                    }
                    self.b.ins().jump(join, &[]);
                } else {
                    self.b.ins().jump(slow, &[]);
                }
                self.b.switch_to_block(slow);
                let buf = self.lane_buffer(&words);
                let k = self.wide_shape_k(words.len(), shape, words.len());
                let cx = self.cx();
                self.call_checked(self.lane_store_wide, &[cx, a, i, buf, k]);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                let one = self.b.ins().iconst(types::I64, 1);
                self.set(f, *dest, one);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, shape, .. } => {
                let a = self.get(f, *array);
                let i = self.get(f, *index);
                let lo = self.get(f, *lo);
                let lo = self.coerce(lo, types::I64);
                let hi = self.get(f, *hi);
                let hi = self.coerce(hi, types::I64);
                let i = self.coerce(i, types::I64);
                let (fast, slow) = self.in_lane_view(f, *array, i);
                let join = self.b.create_block();
                self.b.switch_to_block(fast);
                // In place when no tag's word is an object, so no count
                // changes; else the helper counts the store.
                if shape.tag_mask == 0 {
                    let at = self.lane_element(*array, i);
                    self.b.ins().store(MemFlagsData::trusted(), lo, at, 0);
                    self.b.ins().store(MemFlagsData::trusted(), hi, at, 8);
                    self.b.ins().jump(join, &[]);
                } else {
                    self.b.ins().jump(slow, &[]);
                }
                self.b.switch_to_block(slow);
                let [t, p, u] = self.lane_shape(shape);
                let cx = self.cx();
                self.call_checked(self.lane_store, &[cx, a, i, lo, hi, t, p, u]);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                let one = self.b.ins().iconst(types::I64, 1);
                self.set(f, *dest, one);
            }
            MirInst::LanePush { dest, array, lo, hi, more, shape } if !more.is_empty() => {
                let a = self.get(f, *array);
                let mut words = Vec::with_capacity(2 + more.len());
                for v in [*lo, *hi].iter().chain(more) {
                    let w = self.get(f, *v);
                    words.push(self.coerce(w, types::I64));
                }
                let buf = self.lane_buffer(&words);
                let k = self.wide_shape_k(words.len(), shape, words.len());
                let cx = self.cx();
                let call = self.call_checked(self.lane_push_wide, &[cx, a, buf, k]);
                let w = self.b.inst_results(call)[0];
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::LanePush { dest, array, lo, hi, shape, .. } => {
                let a = self.get(f, *array);
                let lo = self.get(f, *lo);
                let lo = self.coerce(lo, types::I64);
                let hi = self.get(f, *hi);
                let hi = self.coerce(hi, types::I64);
                let [t, p, u] = self.lane_shape(shape);
                let cx = self.cx();
                let call = self.call_checked(self.lane_push, &[cx, a, lo, hi, t, p, u]);
                let w = self.b.inst_results(call)[0];
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::LanesToWords { dest, array, shape } => {
                let a = self.get(f, *array);
                let [t, p, u] = self.lane_shape(shape);
                let cx = self.cx();
                let call = self.call_checked(self.lanes_to_words, &[cx, a, t, p, u]);
                let w = self.b.inst_results(call)[0];
                self.drop_views();
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            // The runtime's cache of the string's object when it holds one
            // (`coil_native_string` reads the same entry first), else the
            // helper, which fills it.
            MirInst::String { dest, idx } => {
                let t = MemFlagsData::trusted();
                let (cached, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.append_block_param(join, types::I64);
                let cx = self.cx();
                let n = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_STRINGS_LEN);
                let fits = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, i64::from(*idx));
                self.b.ins().brif(fits, cached, &[], slow, &[]);
                self.b.switch_to_block(cached);
                let cx = self.cx();
                let cache = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_STRING_CACHE);
                let w = self.b.ins().load(types::I64, t, cache, i32::try_from(u64::from(*idx) * 8).map_err(|_| "string index".to_string())?);
                self.b.ins().brif(w, join, &[w.into()], slow, &[]);
                self.b.set_cold_block(slow);
                self.b.switch_to_block(slow);
                let i = self.b.ins().iconst(types::I64, i64::from(*idx));
                let cx = self.cx();
                let call = self.call_checked(self.string, &[cx, i]);
                let w = self.b.inst_results(call)[0];
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                self.set(f, *dest, w);
            }
            // A pad's end: the runtime goes on unwinding once the pad returns.
            MirInst::HostInvoke { dest, native_id, .. } if *native_id == common::UNWIND_RESUME_ID => {
                if numeric(ty_of(f, *dest)) {
                    let zero = self.b.ins().iconst(types::I64, 0);
                    self.set(f, *dest, zero);
                }
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. } if cells_op(f, *native_id, args).is_some() => {
                let op = cells_op(f, *native_id, args).expect("guarded");
                self.lower_cells_op(f, op, *dest, args);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id: common::HASH_COMBINE_ID, args, .. } if args.len() == 2 => {
                self.lower_hash_combine(f, *dest, args);
            }
            // `mem::raw` (memory strategies, step 1): the load, store or
            // atomic itself.
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. } if raw_mem_op(*native_id, args.len()) => {
                self.lower_raw_mem(f, *native_id, *dest, args);
            }
            // `mem::raw::layout(k)` with `k` a constant: the runtime's own
            // offset, as a constant (step 3d). Any other `k` calls the host.
            MirInst::HostInvoke { dest, dest_hi: None, native_id: common::MEM_LAYOUT_ID, args, .. }
                if args.len() == 1 && const_i64(f, args[0]).is_some() =>
            {
                let k = const_i64(f, args[0]).unwrap_or(-1);
                let x = self.b.ins().iconst(types::I64, layout_value(k));
                self.set(f, *dest, x);
            }
            // `prelude::num` (#3275): the instruction itself.
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. } if num_op(*native_id, args.len()) => {
                self.lower_num_op(f, *native_id, *dest, args);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, args } if map_op(f, *native_id, args).is_some() => {
                let op = map_op(f, *native_id, args).expect("guarded");
                self.lower_map_op(f, op, *dest, *native_id, *layout, args);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, args } if *native_id == common::STRING_KEEP_ID && args.len() == 1 => {
                // `string_keep`: only a view charged nothing (a slice of a
                // shared buffer) may pin a larger buffer, so only it takes
                // the call; any other word is kept as it is.
                let t = MemFlagsData::trusted();
                let sf = STRING_FREE;
                let s = self.get(f, args[0]);
                let s = self.coerce(s, types::I64);
                let (check, tagged, view, call, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.append_block_param(join, types::I64);
                let o = self.b.ins().band_imm_u(s, !1i64);
                self.b.ins().brif(o, check, &[], join, &[s.into()]);
                self.b.switch_to_block(check);
                let k = self.b.ins().uload8(types::I64, t, o, HEADER_KIND_OFFSET);
                let string = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_STRING));
                self.b.ins().brif(string, tagged, &[], join, &[s.into()]);
                self.b.switch_to_block(tagged);
                let tag = self.b.ins().uload8(types::I64, t, o, sf.tag_at as i32);
                let shared = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(sf.shared_tag));
                self.b.ins().brif(shared, view, &[], join, &[s.into()]);
                self.b.switch_to_block(view);
                let accounted = self.b.ins().uload32(t, o, sf.accounted_at as i32);
                self.b.ins().brif(accounted, join, &[s.into()], call, &[]);
                self.b.set_cold_block(call);
                self.b.switch_to_block(call);
                let w = self.host_call(f, *native_id, *layout, args);
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                if self.born.contains(dest) {
                    self.emit_hook(RETAIN, w);
                }
                if !keeps_views(*native_id) {
                    self.drop_views();
                }
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, args } if slice_in_place_fits(*native_id, *layout, args) && self.str_views.contains_key(&args[0]) => {
                // A short slice of a string whose bytes are in view: made
                // here (`slice_in_place`), else the host call.
                let born = self.born.contains(dest);
                let join = self.slice_in_place(f, args, born);
                let w = self.host_call(f, *native_id, *layout, args);
                if born {
                    self.emit_hook(RETAIN, w);
                }
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                if !keeps_views(*native_id) {
                    self.drop_views();
                }
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, args } if string_from_bytes_in_place_fits(*native_id, *layout, args) => {
                let born = self.born.contains(dest);
                let join = self.string_from_bytes_in_place(f, args[0], born);
                let w = self.host_call(f, *native_id, *layout, args);
                if born {
                    self.emit_hook(RETAIN, w);
                }
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let w = self.b.block_params(join)[0];
                if !keeps_views(*native_id) {
                    self.drop_views();
                }
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::HostInvoke { dest, dest_hi: None, native_id: common::VEC_DRAIN_ID, layout, args } if drains_one(f, args) => {
                // `pop()`: the last element goes in place, else the host
                // call (an element from the middle, another storage).
                let join = self.pop_in_place(f, args);
                let w = self.host_call(f, common::VEC_DRAIN_ID, *layout, args);
                self.drop_views();
                self.set(f, *dest, w);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
            }
            MirInst::HostInvoke { dest, dest_hi, native_id, layout, args } => {
                // `s[i]` on a string: the byte in place when `i` is in range,
                // else the host call (out of range, a boxed string).
                let byte_read = *native_id == common::STRING_BYTE_AT_ID && args.len() == 2 && self.str_views.contains_key(&args[0]);
                let join = if byte_read { Some(self.byte_in_place(f, args[0], args[1])) } else { None };
                let wait = if self.plan.wait_records && *native_id == common::TASK_COND_WAIT_ID
                    && dest_hi.is_none() && args.as_slice() == f.params.as_slice()
                {
                    self.wait_record(f, *dest, None)
                } else {
                    None
                };
                let w = self.host_call_with_wait(f, *native_id, *layout, args, wait);
                if self.born.contains(dest) {
                    self.emit_hook(RETAIN, w);
                }
                // A two-word result's tag, which the runtime left in the
                // context (`HOST_ENUM_LAYOUT_PAIR`).
                if let Some(h) = dest_hi {
                    let cx = self.cx();
                    let tag = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_RET_HI);
                    self.set(f, *h, tag);
                }
                if let Some(join) = join {
                    // `string_byte_at` neither collects nor moves anything:
                    // every view holds.
                    self.b.ins().jump(join, &[w.into()]);
                    self.b.switch_to_block(join);
                    let w = self.b.block_params(join)[0];
                    self.set(f, *dest, w);
                } else {
                    if !keeps_views(*native_id) {
                        self.drop_views();
                    }
                    self.set(f, *dest, w);
                    self.view_of(f, *dest);
                }
            }
            MirInst::Panic { dest, msg, explicit } => {
                let v = self.get(f, *msg);
                let v = self.coerce(v, types::I64);
                let explicit = self.b.ins().iconst(types::I64, i64::from(*explicit));
                let cx = self.cx();
                self.b.ins().call(self.panic, &[cx, v, explicit]);
                let one = self.b.ins().iconst(types::I64, 1);
                self.bail_if(one, TRAP_HELPER);
                if numeric(ty_of(f, *dest)) {
                    let zero = self.b.ins().iconst(types::I64, 0);
                    self.set(f, *dest, zero);
                }
            }
            MirInst::Print { dest, src } => {
                let v = self.get(f, *src);
                let v = self.coerce(v, types::I64);
                let cx = self.cx();
                let call = self.call_checked(self.print, &[cx, v]);
                let w = self.b.inst_results(call)[0];
                self.set(f, *dest, w);
            }
            MirInst::FreeEarly { dest, value, deep } => {
                // A frame object's slot is the frame's: a free gives back only
                // an object the helper made in its place.
                let frame_join = self.frame_slots.get(value).copied().map(|slot| {
                    let v = self.get(f, *value);
                    let v = self.coerce(v, types::I64);
                    let at = self.b.ins().stack_addr(types::I64, slot, 0);
                    let (heap, done) = (self.b.create_block(), self.b.create_block());
                    let same = self.b.ins().icmp(IntCC::Equal, v, at);
                    self.b.ins().brif(same, done, &[], heap, &[]);
                    self.b.switch_to_block(heap);
                    done
                });
                // With finalizers in the program the free may run `drop`s
                // on the runtime (and collect): root this frame's words then.
                let t = MemFlagsData::trusted();
                let cx = self.cx();
                let fin = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_HAS_FINALIZERS);
                let (slow, fast, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(fin, slow, &[], fast, &[]);
                self.b.set_cold_block(slow);
                self.b.switch_to_block(slow);
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let d = self.b.ins().iconst(types::I64, i64::from(*deep));
                let roots = self.epoch_mark();
                let prev = self.push_call();
                let cx = self.cx();
                self.b.ins().call(self.free_early, &[cx, v, d]);
                self.pop_call(prev);
                self.epoch_check(roots);
                self.drop_views();
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(fast);
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let d = self.b.ins().iconst(types::I64, i64::from(*deep));
                let cx = self.cx();
                self.b.ins().call(self.free_early, &[cx, v, d]);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                self.bail_on_helper();
                if let Some(done) = frame_join {
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(done);
                }
                if numeric(ty_of(f, *dest)) {
                    let zero = self.b.ins().iconst(types::I64, 0);
                    self.set(f, *dest, zero);
                }
            }
            MirInst::Stringify { dest, src, tag } => {
                let v = self.get(f, *src);
                let v = self.coerce(v, types::I64);
                // The instruction's packed operand.
                let op = common::stringify_instruction_operand(*tag);
                let op = self.b.ins().iconst(types::I64, i64::from(op));
                let cx = self.cx();
                let call = self.call_checked(self.stringify, &[cx, v, op]);
                let w = self.b.inst_results(call)[0];
                self.set(f, *dest, w);
            }
            MirInst::StrEq { dest, lhs, rhs, ne, strings } => {
                let a = self.get(f, *lhs);
                let a = self.coerce(a, types::I64);
                let c = self.get(f, *rhs);
                let c = self.coerce(c, types::I64);
                let helper = if *strings { self.str_eq } else { self.eq };
                let slow = |this: &mut Self| {
                    let cx = this.cx();
                    let call = this.call_checked(helper, &[cx, a, c]);
                    this.b.inst_results(call)[0]
                };
                // Two short strings compare in place, no call.
                let w = if *strings { self.inline_str_eq(a, c, true, slow) } else { slow(self) };
                let w = if *ne { self.b.ins().bxor_imm_u(w, 1) } else { w };
                self.set(f, *dest, w);
            }
            MirInst::LoadStatic { dest, slot } => {
                let at = self.static_at(*slot);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::StoreStatic { dest, slot, value } => {
                let v = self.get(f, *value);
                let v = self.coerce(v, types::I64);
                let at = self.static_at(*slot);
                self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
                let z = self.b.ins().iconst(types::I64, 0);
                self.set(f, *dest, z);
            }
            MirInst::ClearWord { dest, .. } => {
                let z = self.b.ins().iconst(types::I64, 0);
                self.set(f, *dest, z);
            }
            MirInst::MatchPayload { dest, scrutinee, index } => {
                let s = self.get(f, *scrutinee);
                let w = self.payload(f, *scrutinee, s, *index);
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
            MirInst::GcBarrier { dest, .. } => {
                let obj = *self.barriers.get(dest).ok_or("GcBarrier without an allocation")?;
                let w = self.get(f, obj);
                self.set(f, *dest, w);
                self.view_of(f, *dest);
            }
            // A share of no field marks the object in place: no call, so a
            // body whose only share is behind a `kinds` test stays a leaf
            // (#2506). The header's kind byte says whether the word is a
            // class instance or an array, the objects `Heap::cow_share`
            // marks; anything else (null, a tagged word's object of another
            // kind) is left as it is, as the helper leaves it. A pinned
            // object (archive 8.2) is never marked: the cold path calls the
            // helper, which hands back a copy of it for the new name.
            MirInst::Cow { dest, src, unique: false, field: None } => {
                self.count_cow(None);
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let flags = MemFlagsData::trusted();
                let o = self.b.ins().band_imm_u(s, !1i64);
                let (check, test, mark, copy, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                let word = self.b.append_block_param(join, types::I64);
                self.b.ins().brif(o, check, &[], join, &[s.into()]);
                self.b.switch_to_block(check);
                let k = self.b.ins().uload8(types::I64, flags, o, HEADER_KIND_OFFSET);
                let inst = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_INSTANCE));
                let arr = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_ARRAY));
                let either = self.b.ins().bor(inst, arr);
                if self.pins {
                    self.b.ins().brif(either, test, &[], join, &[s.into()]);
                    self.b.switch_to_block(test);
                    let bits = self.b.ins().uload8(types::I64, flags, o, HEADER_FLAGS_OFFSET);
                    let pinned = self.b.ins().band_imm_u(bits, i64::from(FLAG_PINNED));
                    self.b.ins().brif(pinned, copy, &[], mark, &[]);
                } else {
                    // No body pins: no object is pinned, so no copy path.
                    self.b.ins().brif(either, mark, &[], join, &[s.into()]);
                }
                self.b.switch_to_block(mark);
                let bits = self.b.ins().uload8(types::I32, flags, o, HEADER_FLAGS_OFFSET);
                let set = self.b.ins().bor_imm_u(bits, i64::from(FLAG_SHARED));
                self.b.ins().istore8(flags, set, o, HEADER_FLAGS_OFFSET);
                self.b.ins().jump(join, &[s.into()]);
                if self.pins {
                    self.b.set_cold_block(copy);
                    self.b.switch_to_block(copy);
                    let share = self.b.ins().iconst(types::I64, 0);
                    let cx = self.cx();
                    let call = self.b.ins().call(self.cow, &[cx, s, share]);
                    let w = self.b.inst_results(call)[0];
                    self.bail_on_helper();
                    self.b.ins().jump(join, &[w.into()]);
                }
                self.b.switch_to_block(join);
                self.set_word(f, *dest, word);
                self.view_of(f, *dest);
            }
            // The pin is a header flag beside the shared one, set for a class
            // instance or an array only, as a share marks only those.
            MirInst::CowPin { dest, src } => {
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let flags = MemFlagsData::trusted();
                let o = self.b.ins().band_imm_u(s, !1i64);
                let (check, pin, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                let was = self.b.append_block_param(join, types::I64);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().brif(o, check, &[], join, &[zero.into()]);
                self.b.switch_to_block(check);
                let k = self.b.ins().uload8(types::I64, flags, o, HEADER_KIND_OFFSET);
                let inst = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_INSTANCE));
                let arr = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_ARRAY));
                let either = self.b.ins().bor(inst, arr);
                self.b.ins().brif(either, pin, &[], join, &[zero.into()]);
                self.b.switch_to_block(pin);
                let bits = self.b.ins().uload8(types::I64, flags, o, HEADER_FLAGS_OFFSET);
                let set = self.b.ins().bor_imm_u(bits, i64::from(FLAG_PINNED));
                self.b.ins().istore8(flags, set, o, HEADER_FLAGS_OFFSET);
                let bit = self.b.ins().ushr_imm_u(bits, i64::from(FLAG_PINNED.trailing_zeros()));
                let p = self.b.ins().band_imm_u(bit, 1);
                self.b.ins().jump(join, &[p.into()]);
                self.b.switch_to_block(join);
                self.set(f, *dest, was);
            }
            MirInst::CowUnpin { dest, src, saved } => {
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let saved = self.get(f, *saved);
                let saved = self.coerce(saved, types::I64);
                let flags = MemFlagsData::trusted();
                let o = self.b.ins().band_imm_u(s, !1i64);
                let (test, check, unpin, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(saved, join, &[], test, &[]);
                self.b.switch_to_block(test);
                self.b.ins().brif(o, check, &[], join, &[]);
                self.b.switch_to_block(check);
                let k = self.b.ins().uload8(types::I64, flags, o, HEADER_KIND_OFFSET);
                let inst = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_INSTANCE));
                let arr = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_ARRAY));
                let either = self.b.ins().bor(inst, arr);
                self.b.ins().brif(either, unpin, &[], join, &[]);
                self.b.switch_to_block(unpin);
                let bits = self.b.ins().uload8(types::I32, flags, o, HEADER_FLAGS_OFFSET);
                let clear = self.b.ins().band_imm_u(bits, i64::from(!FLAG_PINNED));
                self.b.ins().istore8(flags, clear, o, HEADER_FLAGS_OFFSET);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.set(f, *dest, zero);
            }
            MirInst::RcInc { .. } | MirInst::RcDec { .. } => {
                let event = f.frame_transition(inst)?;
                // A fused allocation or COW transfer already supplied this owner.
                if !self.born_incs.contains(&event.token) && !self.cow_counts.contains(&event.token) {
                    let s = self.get(f, event.source);
                    let s = self.coerce(s, types::I64);
                    if event.inline_eligible() {
                        self.calm_count = self.calm.contains(&event.source);
                        self.emit_hook(if event.releases() { RELEASE } else { RETAIN }, s);
                        self.calm_count = false;
                    } else {
                        let dec = self.b.ins().iconst(types::I64, i64::from(event.releases()));
                        let (call, join) = if let Some(g) = event.guard {
                            let g = self.get(f, g);
                            let g = self.coerce(g, types::I64);
                            let (call, join) = (self.b.create_block(), self.b.create_block());
                            self.b.ins().brif(g, call, &[], join, &[]);
                            (call, join)
                        } else {
                            self.maybe_object(s)
                        };
                        self.b.switch_to_block(call);
                        let cx = self.cx();
                        self.b.ins().call(self.rc, &[cx, s, dec]);
                        self.b.ins().jump(join, &[]);
                        self.b.switch_to_block(join);
                    }
                }
                let zero = self.b.ins().iconst(types::I64, 0);
                self.set(f, event.token, zero);
            }
            // A write's copy test: only a class instance or an array marked
            // shared may need a copy (`Heap::cow_unique` copies it when its
            // count is above one too), so a word that names anything else, or
            // an object not marked, skips the helper. For a field, the test
            // reads the field's word in place when the object is an instance
            // whose slots native code can address; otherwise the helper.
            MirInst::Cow { dest, src, unique: true, field } => {
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let t = MemFlagsData::trusted();
                let (call_b, done) = (self.b.create_block(), self.b.create_block());
                let word = self.b.append_block_param(done, types::I64);
                // For the count: where the field's word is (0: not in place),
                // and the word before the call.
                let counted = self.cow_word.map(|_| [self.b.append_block_param(call_b, types::I64), self.b.append_block_param(call_b, types::I64)]);
                let mut place = None;
                let tested = match field {
                    Some(i) => {
                        let (fast, slow) = self.field_slot(*src, s, *i, true);
                        self.b.switch_to_block(slow);
                        let none = counted.map(|_| self.b.ins().iconst(types::I64, 0));
                        let args: Vec<_> = none.into_iter().flat_map(|z| [z.into(); 2]).collect();
                        self.b.ins().jump(call_b, &args);
                        self.b.switch_to_block(fast);
                        let at = self.b.block_params(fast)[0];
                        place = Some(at);
                        self.b.ins().load(types::I64, t, at, 0)
                    }
                    None => s,
                };
                let o = if field.is_some() {
                    // A field copy-on-write tests is a class's or an array's
                    // (`hir::cow::cow_ty`, as an element's for `CowIndex`): its
                    // word is `0` or an object, so no heap range or kind test.
                    let (aligned, object) = (self.b.create_block(), self.b.create_block());
                    let tagged = self.b.ins().band_imm_u(tested, 6);
                    self.b.ins().brif(tagged, done, &[s.into()], aligned, &[]);
                    self.b.switch_to_block(aligned);
                    self.b.ins().brif(tested, object, &[], done, &[s.into()]);
                    self.b.switch_to_block(object);
                    self.b.ins().band_imm_u(tested, !1i64)
                } else {
                    let (object, plain) = self.maybe_object(tested);
                    self.b.switch_to_block(plain);
                    self.b.ins().jump(done, &[s.into()]);
                    self.b.switch_to_block(object);
                    let o = self.b.ins().band_imm_u(tested, !1i64);
                    let k = self.b.ins().uload8(types::I64, t, o, HEADER_KIND_OFFSET);
                    let inst = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_INSTANCE));
                    let arr = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(KIND_ARRAY));
                    let either = self.b.ins().bor(inst, arr);
                    let flag_b = self.b.create_block();
                    self.b.ins().brif(either, flag_b, &[], done, &[s.into()]);
                    self.b.switch_to_block(flag_b);
                    o
                };
                let bits = self.b.ins().uload8(types::I64, t, o, HEADER_FLAGS_OFFSET);
                let shared = self.b.ins().band_imm_u(bits, i64::from(FLAG_SHARED));
                let args = match counted {
                    Some(_) => {
                        let at = place.unwrap_or_else(|| self.b.ins().iconst(types::I64, 0));
                        vec![at.into(), tested.into()]
                    }
                    None => Vec::new(),
                };
                self.b.ins().brif(shared, call_b, &args, done, &[s.into()]);
                self.b.set_cold_block(call_b);
                self.b.switch_to_block(call_b);
                let call = match field {
                    Some(i) => {
                        let i = self.b.ins().iconst(types::I64, i64::from(*i));
                        let cx = self.cx();
                        self.b.ins().call(self.cow_field, &[cx, s, i])
                    }
                    None => {
                        let u = self.b.ins().iconst(types::I64, 1);
                        let cx = self.cx();
                        self.b.ins().call(self.cow, &[cx, s, u])
                    }
                };
                let w = self.b.inst_results(call)[0];
                self.bail_on_helper();
                if let Some([at, was]) = counted {
                    match field {
                        Some(_) => {
                            let (read, next) = (self.b.create_block(), self.b.create_block());
                            self.b.ins().brif(at, read, &[], next, &[]);
                            self.b.switch_to_block(read);
                            let now = self.b.ins().load(types::I64, t, at, 0);
                            self.count_cow(Some((was, now)));
                            self.b.ins().jump(next, &[]);
                            self.b.switch_to_block(next);
                        }
                        None => self.count_cow(Some((was, w))),
                    }
                }
                // A moved source: the copy gains the frame's owner and the
                // source loses it here; the same object keeps it as it is.
                if self.cow_moved.contains(dest) {
                    let same = self.b.ins().icmp(IntCC::Equal, w, s);
                    let (moved, kept) = (self.b.create_block(), self.b.create_block());
                    self.b.ins().brif(same, kept, &[], moved, &[]);
                    self.b.switch_to_block(moved);
                    self.emit_hook(RETAIN, w);
                    self.emit_hook(RELEASE, s);
                    self.b.ins().jump(kept, &[]);
                    self.b.switch_to_block(kept);
                }
                self.b.ins().jump(done, &[w.into()]);
                self.b.switch_to_block(done);
                self.set_word(f, *dest, word);
                self.view_of(f, *dest);
            }
            // An element's copy test: the element read as `Index` reads it
            // (its bounds checked there), then the shared flag of an object
            // it names; only a shared one calls the helper, which copies a
            // class instance or an array, stores the copy back and hands it
            // back. Dest is the element after the test.
            MirInst::CowIndex { dest, array, index } => {
                let a = self.get(f, *array);
                let a = self.coerce(a, types::I64);
                let i = self.get(f, *index);
                let (fast, slow, join) = self.in_view(f, *array, i, true);
                self.b.switch_to_block(fast);
                let at = self.element(*array, i);
                let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(slow);
                let cx = self.cx();
                let call = self.call_checked(self.index, &[cx, a, i]);
                let w = self.b.inst_results(call)[0];
                self.b.ins().jump(join, &[w.into()]);
                self.b.switch_to_block(join);
                let elem = self.b.block_params(join)[0];
                let t = MemFlagsData::trusted();
                let (call_b, done) = (self.b.create_block(), self.b.create_block());
                self.b.append_block_param(done, types::I64);
                // The element's static type is a class or an array, so a word
                // there is `0` or an object: an immediate's tag bits or `0`
                // skip the test, and no heap range check is needed (a word
                // out of the heap names an object the helper leaves alone).
                let (aligned, object) = (self.b.create_block(), self.b.create_block());
                let tagged = self.b.ins().band_imm_u(elem, 6);
                self.b.ins().brif(tagged, done, &[elem.into()], aligned, &[]);
                self.b.switch_to_block(aligned);
                self.b.ins().brif(elem, object, &[], done, &[elem.into()]);
                self.b.switch_to_block(object);
                let o = self.b.ins().band_imm_u(elem, !1i64);
                let bits = self.b.ins().uload8(types::I64, t, o, HEADER_FLAGS_OFFSET);
                let shared = self.b.ins().band_imm_u(bits, i64::from(FLAG_SHARED));
                self.b.ins().brif(shared, call_b, &[], done, &[elem.into()]);
                self.b.set_cold_block(call_b);
                self.b.switch_to_block(call_b);
                let i = self.coerce(i, types::I64);
                let cx = self.cx();
                let call = self.b.ins().call(self.cow_index, &[cx, a, i]);
                let w = self.b.inst_results(call)[0];
                self.bail_on_helper();
                self.count_cow(Some((elem, w)));
                self.b.ins().jump(done, &[w.into()]);
                self.b.switch_to_block(done);
                let elem = self.b.block_params(done)[0];
                self.set_word(f, *dest, elem);
                self.view_of(f, *dest);
            }
            MirInst::Cow { dest, src, unique, field } => {
                let s = self.get(f, *src);
                let s = self.coerce(s, types::I64);
                let call = match field {
                    Some(i) => {
                        let i = self.b.ins().iconst(types::I64, i64::from(*i));
                        let cx = self.cx();
                        self.b.ins().call(self.cow_field, &[cx, s, i])
                    }
                    None => {
                        let u = self.b.ins().iconst(types::I64, i64::from(*unique));
                        let cx = self.cx();
                        self.b.ins().call(self.cow, &[cx, s, u])
                    }
                };
                let w = self.b.inst_results(call)[0];
                self.bail_on_helper();
                self.set_word(f, *dest, w);
                self.view_of(f, *dest);
            }
        }
        Ok(())
    }

    /// The address of static `slot`, or bail when the machine has fewer
    /// statics (the runtime reads `0` there and drops the store; never seen).
    fn static_at(&mut self, slot: u32) -> cranelift_codegen::ir::Value {
        let t = MemFlagsData::trusted();
        let cx = self.cx();
        let len = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_STATICS_LEN);
        let out = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, len, i64::from(slot));
        self.bail_if(out, TRAP_HELPER);
        let cx = self.cx();
        let base = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_STATICS);
        self.b.ins().iadd_imm_u(base, i64::from(slot) * 8)
    }

    /// The callee at `target` and the words of a call of it on `args`.
    fn call_words(&mut self, f: &MirFunc, target: Label, args: &[ValueId]) -> Result<(usize, FuncRef, Vec<cranelift_codegen::ir::Value>), String> {
        let callee = *self.by_label.get(&target).ok_or("unknown callee")?;
        let fref = *self.module_refs.get(&callee).ok_or("callee not compiled")?;
        let sig = self.b.func.dfg.ext_funcs[fref].signature;
        let params: Vec<Type> = self.b.func.dfg.signatures[sig].params.iter().map(|p| p.value_type).collect();
        let used = self.plan.used_params.get(&callee).copied().unwrap_or(params.len());
        if args.len() < used {
            return Err(format!("call of {} words to a body that reads {used}", args.len()));
        }
        let mut vals = Vec::with_capacity(params.len());
        for (i, &want) in params.iter().enumerate() {
            let x = match args.get(i) {
                Some(a) => self.get(f, *a),
                None => self.b.ins().iconst(types::I64, 0),
            };
            vals.push(self.coerce(x, want));
        }
        Ok((callee, fref, vals))
    }

    /// A call that takes this frame ([`Plan::tail_sites`]): the callee
    /// returns to this body's caller, so nothing here runs after it.
    fn tail_call(&mut self, f: &MirFunc, inst: &MirInst) -> Result<(), String> {
        let MirInst::Call { target, args, .. } = inst else {
            return Err("tail site without a call".to_string());
        };
        let (_, fref, vals) = self.call_words(f, *target, args)?;
        self.leave();
        self.b.ins().return_call(fref, &vals);
        Ok(())
    }

    fn pair_value(&mut self, f: &MirFunc, lo: ValueId, hi: ValueId) -> cranelift_codegen::ir::Value {
        if let Some(&v) = self.vectors.get(&(lo, hi)) {
            return v;
        }
        if let Some(&var) = self.vector_phis.get(&(lo, hi)) {
            return self.b.use_var(var);
        }
        let ty = Self::vec_ty(cl_ty(ty_of(f, lo)));
        let (a, b) = (self.get(f, lo), self.get(f, hi));
        let v = self.b.ins().scalar_to_vector(ty, a);
        self.b.ins().insertlane(v, b, 1)
    }

    fn set_pair(&mut self, f: &MirFunc, lo: ValueId, hi: ValueId, result: cranelift_codegen::ir::Value) {
        if ty_of(f, lo) == ty_of(f, hi) && self.b.func.dfg.value_type(result).lane_type() == cl_ty(ty_of(f, lo)) {
            self.vectors.insert((lo, hi), result);
        }
        let x = self.b.ins().extractlane(result, 0);
        let y = self.b.ins().extractlane(result, 1);
        self.set(f, lo, x);
        self.set(f, hi, y);
    }

    fn emit_pair_op(&mut self, f: &MirFunc, op: PairOp, args: &[ValueId], lo: ValueId, hi: ValueId) -> Result<(), String> {
        if let PairOp::Splat(width) = op {
            let x = self.get(f, args[0]);
            let (lane, vector) = match width {
                8 => (types::I8, types::I8X16),
                16 => (types::I16, types::I16X8),
                32 => (types::I32, types::I32X4),
                _ => unreachable!(),
            };
            let low = self.b.ins().ireduce(lane, x);
            let lanes = self.b.ins().splat(vector, low);
            let words = self.vcoerce(lanes, types::I64X2);
            let word = self.b.ins().extractlane(words, 0);
            self.set(f, lo, word);
            if hi != lo {
                self.set(f, hi, word);
            }
            return Ok(());
        }
        let a = self.pair_value(f, args[0], args[1]);
        let b = if args.len() == 2 { a } else { self.pair_value(f, args[2], args[3]) };
        let result = match op {
            PairOp::Packed(width, kind) => self.packed(width, kind, a, b),
            PairOp::Float(bin) => self.fbin(bin, a, b)?,
            PairOp::Add => self.b.ins().iadd(a, b),
            PairOp::Sub => self.b.ins().isub(a, b),
            PairOp::Mul => self.b.ins().imul(a, b),
            PairOp::And => self.b.ins().band(a, b),
            PairOp::Or => self.b.ins().bor(a, b),
            PairOp::Xor => self.b.ins().bxor(a, b),
            PairOp::Splat(_) => unreachable!(),
        };
        self.set_pair(f, lo, hi, result);
        Ok(())
    }

    /// A direct call of the body at `target`.
    fn call(&mut self, f: &MirFunc, dest: ValueId, dest_hi: Option<ValueId>, dest_more: &[ValueId], target: Label, args: &[ValueId]) -> Result<(), String> {
        if let Some(hi) = dest_hi
            && dest_more.is_empty()
            && let Some(&op) = self.by_label.get(&target).and_then(|i| self.plan.pair_ops.get(i))
            && self.supports_pair(op)
            && op.accepts(f, args)
        {
            return self.emit_pair_op(f, op, args, dest, hi);
        }
        let join = if dest_more.is_empty() && !self.is_pad
            && let Some(&access) = self.plan.pair_access.get(&target)
            && access.accepts(f, args, dest, dest_hi)
            && self.views.contains_key(&args[0])
        {
            Some(self.emit_access(f, access, args, dest, dest_hi, true))
        } else { None };
        let (dest, dest_hi) = (&dest, &dest_hi);
        let (callee, fref, vals) = self.call_words(f, target, args)?;
        let roots = if self.plan.may_gc.contains(&callee) { self.epoch_mark() } else { None };
        let prev = if self.plan.runtime_reach.contains(&callee) {
            // Only an ordinary non-tail call to this exact compiled body.
            // A missing entry id never falls back to a debug alias.
            let wait = if self.plan.wait_records && dest_hi.is_none() && dest_more.is_empty()
                && args == f.params.as_slice() && !self.plan.drops.contains(&callee)
            {
                self.plan.pcs.get(&target).copied().and_then(|pc| self.wait_record(f, *dest, Some(pc)))
            } else { None };
            Some(self.push_record(wait))
        } else { None };
        let call = self.b.ins().call(fref, &vals);
        let results = self.b.inst_results(call).to_vec();
        if let Some(prev) = prev {
            self.pop_call(prev);
        }
        self.epoch_check(roots);
        self.bail_on_helper();
        if self.plan.moves.contains(&callee) {
            self.drop_views();
        }
        self.set(f, *dest, results[0]);
        if let Some(h) = dest_hi {
            let x = *results.get(1).ok_or("two-word call of a one-word body")?;
            self.set(f, *h, x);
        }
        if !dest_more.is_empty() {
            if results.len() != 2 + dest_more.len() {
                return Err(format!("call of {} words to a body that returns {}", 2 + dest_more.len(), results.len()));
            }
            for (w, &x) in dest_more.iter().zip(&results[2..]) {
                self.set(f, *w, x);
            }
        }
        if let Some(join) = join {
            if let Some(hi) = *dest_hi {
                let v = self.pair_value(f, *dest, hi);
                self.b.ins().jump(join, &[v.into()]);
                self.b.switch_to_block(join);
                self.set_pair(f, *dest, hi, self.b.block_params(join)[0]);
            } else {
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
            }
        }
        self.view_of(f, *dest);
        Ok(())
    }

    /// Check the actual unwind homes against SSA before entering the
    /// host or the helper. A mismatch disarms the entire local set.
    fn wait_record(&mut self, f: &MirFunc, dest: ValueId, callee: Option<u32>) -> Option<WaitRecord> {
        let proof = f.wait_owners.as_ref()?;
        let tag = match (proof.task_entry, callee) {
            (true, None) => WAIT_SITE_TAG,
            (true, Some(_)) => WAIT_CALLER_TAG,
            (false, None) => WAIT_HELPER_TAG,
            (false, Some(_)) => return None,
        };
        if proof.site != dest || self.is_pad || self.body_id.is_none()
            || self.pad_fn.is_none() || proof.slots.is_empty()
        {
            return None;
        }
        let base = self.homes_addr()?;
        let counted = f.counted_homes()?;
        let mut mask = 0u64;
        for &(_, h) in &proof.slots {
            let bit = 1u64.checked_shl(u32::from(h))?;
            if usize::from(h) >= f.homes.len() || counted & bit == 0 || mask & bit != 0 {
                return None;
            }
            mask |= bit;
        }
        let mut armed = self.b.ins().iconst(types::I64, mask as i64);
        let zero = self.b.ins().iconst(types::I64, 0);
        for &(owner, h) in &proof.slots {
            let word = self.b.ins().load(types::I64, MemFlagsData::trusted(), base, i32::from(h) * 8);
            let expected = self.get(f, owner);
            let same = self.b.ins().icmp(IntCC::Equal, word, expected);
            let live = self.b.ins().icmp_imm_s(IntCC::NotEqual, word, 0);
            let ok = self.b.ins().band(same, live);
            armed = self.b.ins().select(ok, armed, zero);
        }
        Some(WaitRecord { base, mask: armed, tag, callee })
    }

    /// [`value_signature`] of a call.
    fn value_sig(&mut self, args: usize, dicts: usize, pair: bool) -> cranelift_codegen::ir::SigRef {
        let conv = self.c_conv;
        *self.value_sigs.entry((args, dicts, pair)).or_insert_with(|| self.b.func.import_signature(value_signature(conv, args, dicts, pair)))
    }

    /// The call of `callee` on the `n` words at `args` its own code does not
    /// take ([`define_value_call`]): the word it gives goes to `join`, a
    /// twin's two to `both`.
    fn call_slow(&mut self, callee: cranelift_codegen::ir::Value, args: cranelift_codegen::ir::Value, n: usize, dicts: u32, join: cranelift_codegen::ir::Block, both: Option<cranelift_codegen::ir::Block>) {
        let n = self.b.ins().iconst(types::I64, n as i64);
        let d = self.b.ins().iconst(types::I64, i64::from(dicts));
        let cx = self.cx();
        let given = [cx, callee, args, n, d];
        let Some(both) = both else {
            let call = self.b.ins().call(self.value_call, &given);
            let w = self.b.inst_results(call)[0];
            self.b.ins().jump(join, &[w.into()]);
            return;
        };
        let call = self.b.ins().call(self.value_call_pair, &given);
        let (w, gave) = (self.b.inst_results(call)[0], self.b.inst_results(call)[1]);
        let twin = self.b.create_block();
        self.b.ins().brif(gave, twin, &[], join, &[w.into()]);
        self.b.switch_to_block(twin);
        let cx = self.cx();
        let hi = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_RET_HI);
        self.b.ins().jump(both, &[w.into(), hi.into()]);
    }

    /// Before a call that may run interpreted code: link this frame's call site
    /// into `NativeCtx::calls`, so a panic the runtime reports meanwhile names
    /// this frame in its backtrace. Returns the chain's previous head.
    fn push_call(&mut self) -> cranelift_codegen::ir::Value {
        self.push_record(None)
    }

    fn push_record(&mut self, wait: Option<WaitRecord>) -> cranelift_codegen::ir::Value {
        let active = wait.is_none() && self.active_mask != 0;
        // Reuse a single record across non-overlapping calls in this body.
        let slot = match (wait, self.calls_slot) {
            (Some(record), _) => self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                cranelift_codegen::ir::StackSlotKind::ExplicitSlot, if record.callee.is_some() { 40 } else { 32 }, 3,
            )),
            (None, Some(s)) => s,
            (None, None) => {
                let s = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                    cranelift_codegen::ir::StackSlotKind::ExplicitSlot, if active { 32 } else { 16 }, 3,
                ));
                self.calls_slot = Some(s);
                s
            }
        };
        let t = MemFlagsData::trusted();
        let cx = self.cx();
        let prev = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_CALLS);
        self.b.ins().stack_store(types::I64, prev, slot, 0);
        let mut site = self.site();
        if let Some(WaitRecord { base, mask, tag, callee }) = wait {
            site |= tag as i64;
            if let Some(pc) = callee {
                let target = self.b.ins().iconst(types::I64, i64::from(pc));
                self.b.ins().stack_store(types::I64, target, slot, 32);
            }
            self.b.ins().stack_store(types::I64, base, slot, 16);
            self.b.ins().stack_store(types::I64, mask, slot, 24);
        } else if active {
            site |= ACTIVE_HOMES_TAG as i64;
            let base = self.homes_addr().expect("a body with counted homes");
            let mask = self.b.ins().iconst(types::I64, self.active_mask as i64);
            self.b.ins().stack_store(types::I64, base, slot, 16);
            self.b.ins().stack_store(types::I64, mask, slot, 24);
        }
        let site = self.b.ins().iconst(types::I64, site);
        self.b.ins().stack_store(types::I64, site, slot, 8);
        let at = self.b.ins().stack_addr(types::I64, slot, 0);
        let cx = self.cx();
        self.b.ins().store(t, at, cx, NATIVE_CTX_CALLS);
        prev
    }

    /// Unlink [`Self::push_call`]'s record.
    fn pop_call(&mut self, prev: cranelift_codegen::ir::Value) {
        let cx = self.cx();
        self.b.ins().store(MemFlagsData::trusted(), prev, cx, NATIVE_CTX_CALLS);
    }

    /// Where the homes are, when the body has some.
    fn homes_addr(&mut self) -> Option<cranelift_codegen::ir::Value> {
        self.homes_ptr.or_else(|| Some(self.b.ins().stack_addr(types::I64, self.homes_slot?, 0)))
    }

    /// Base address and offset of home `h`.
    fn home_at(&mut self, h: u16) -> Result<(cranelift_codegen::ir::Value, i32), String> {
        let off = i32::from(h) * 8;
        if let Some(p) = self.homes_ptr {
            return Ok((p, off));
        }
        let slot = self.homes_slot.ok_or("home outside a body with homes")?;
        Ok((self.b.ins().stack_addr(types::I64, slot, 0), off))
    }

    /// The words of `vs` in a new stack slot, in order; its address.
    /// Inline allocation of `obj` (`inline_object`): a
    /// slot `RcReuse` kept, or one the strategy's `alloc` hook gives (with
    /// the heap's gate open, for an instance no `drop` on its type, and
    /// room in the class's chunk or a slot freed early), then the slot's
    /// image with `words` in place, and a jump to `join` with its address.
    /// Otherwise the code after this (the current block, on return) calls
    /// the helper, which refills. With `region`, an arena region's object
    /// (memory strategies step 4c): the region's `alloc` hook gives the
    /// slot, and the object is born with the immortal count.
    #[allow(clippy::too_many_arguments)]
    fn inline_alloc(&mut self, f: &MirFunc, obj: &InlineObject, kind: MirAllocKind, words: &[ValueId], extra: u64, join: Block, reuse: Option<cranelift_codegen::ir::Value>, owned: u32, born: bool, place: Place) {
        let region = matches!(place, Place::Region);
        let frame = matches!(place, Place::Frame(_));
        let mem = MemFlagsData::trusted();
        let slow = self.b.create_block();
        let bump = self.b.create_block();
        let fast = self.b.create_block();
        self.b.append_block_param(fast, types::I64);
        // A type with a `drop` stays out of the nursery: the helper
        // allocates it old and lists it. Jumps to `ok` (with `args`) when
        // the inline allocation may go on.
        let young_ok = |this: &mut Self, counts: cranelift_codegen::ir::Value, ok: Block, args: &[cranelift_codegen::ir::BlockArg]| {
            let gate = this.b.ins().load(types::I64, mem, counts, COUNTS_INLINE_GATE);
            let MirAllocKind::Object { type_id, .. } = kind else {
                this.b.ins().brif(gate, ok, args, slow, &[]);
                return;
            };
            let check = this.b.create_block();
            this.b.ins().brif(gate, check, &[], slow, &[]);
            this.b.switch_to_block(check);
            let word = i64::from(type_id / 64);
            let len = this.b.ins().load(types::I64, mem, counts, COUNTS_FIN_LEN);
            let past = this.b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, word);
            let test = this.b.create_block();
            this.b.ins().brif(past, ok, args, test, &[]);
            this.b.switch_to_block(test);
            let base = this.b.ins().load(types::I64, mem, counts, COUNTS_FIN_WORDS);
            let bits = this.b.ins().load(types::I64, mem, base, (word * 8) as i32);
            let bit = this.b.ins().band_imm_s(bits, 1_i64 << (type_id % 64));
            this.b.ins().brif(bit, slow, &[], ok, args);
        };
        // A slot `RcReuse` kept, a young enum's or instance's (one layout):
        // the image goes there, with no bump and no free list. A wide
        // instance's slot is larger: the runtime frees the kept one.
        if let Some(slot) = reuse
            && obj.self_ptr.is_some()
        {
            let fresh = self.b.create_block();
            self.b.ins().brif(slot, slow, &[], fresh, &[]);
            self.b.switch_to_block(fresh);
        } else if let Some(slot) = reuse {
            let (kept, take, fresh) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
            self.b.ins().brif(slot, kept, &[], fresh, &[]);
            self.b.switch_to_block(kept);
            let cx = self.cx();
            let counts = self.b.ins().load(types::I64, mem, cx, NATIVE_CTX_ALLOC_COUNTS);
            young_ok(self, counts, take, &[]);
            // The new object takes the place of the placeholder the slot
            // holds (`Heap::hold_slot`): one object still, of its size.
            self.b.switch_to_block(take);
            let c = self.b.ins().load(types::I64, mem, counts, COUNTS_ALLOC_BYTES);
            let c = self.b.ins().iadd_imm_s(c, i64::from(obj.size) - HELD_SLOT_BYTES as i64);
            self.b.ins().store(mem, c, counts, COUNTS_ALLOC_BYTES);
            self.b.ins().jump(fast, &[slot.into()]);
            self.b.switch_to_block(fresh);
        }
        // A fresh slot: the strategy's `alloc` hook, which counts it
        // allocated, or the helper. A frame object's type with a `drop`
        // goes to the helper, as with the gate shut.
        if frame {
            let cx = self.cx();
            let counts = self.b.ins().load(types::I64, mem, cx, NATIVE_CTX_ALLOC_COUNTS);
            young_ok(self, counts, bump, &[]);
        } else {
            self.b.ins().jump(bump, &[]);
        }
        self.b.switch_to_block(bump);
        let type_id = match kind {
            MirAllocKind::Object { type_id, .. } => i64::from(type_id),
            _ => -1,
        };
        let hook_args: Vec<_> = [i64::from(obj.class), i64::from(obj.slot), i64::from(obj.size), type_id]
            .into_iter()
            .map(|k| (self.b.ins().iconst(types::I64, k), Some(k)))
            .collect();
        let plan = self.plan;
        let at = match place {
            Place::Frame(slot) => self.b.ins().stack_addr(types::I64, slot, 0),
            Place::Region => match plan.region_alloc.as_ref() {
                Some(hook) => self.emit_hook_body(hook, true, &hook_args, Some(slow)),
                None => self.emit_hook_with(ALLOC, &hook_args, Some(slow)),
            }
            .expect("`alloc` returns the slot"),
            Place::Heap => self.emit_hook_with(ALLOC, &hook_args, Some(slow)).expect("`alloc` returns the slot"),
        };
        // A region's or frame's object is born with the immortal count: no
        // count change touches it, and the region's end or the frame's
        // gives it back.
        let born_count = if region || frame { COUNT_IMMORTAL } else { self.plan.born_count };
        // A region's object is the region's to free, never the collector's.
        let traced = !region && !frame && self.plan.born_traced;
        self.b.ins().jump(fast, &[at.into()]);
        self.b.switch_to_block(fast);
        let at = self.b.block_params(fast)[0];
        let first = obj.words_at as usize;
        for (i, &img) in obj.image.iter().enumerate() {
            let x = match i.checked_sub(first).and_then(|k| words.get(k)) {
                Some(&v) => {
                    let x = self.get(f, v);
                    self.coerce(x, types::I64)
                }
                // A wide instance's words pointer: its own slot's tail.
                None if obj.self_ptr.is_some_and(|(at, _)| at as usize == i) => {
                    let (_, by) = obj.self_ptr.unwrap_or_default();
                    self.b.ins().iadd_imm_s(at, i64::from(by))
                }
                None => self.b.ins().iconst(types::I64, born_image(img, i, born, born_count, traced) as i64),
            };
            self.b.ins().store(mem, x, at, (i * 8) as i32);
        }
        if !region
            && !frame
            && let MirAllocKind::Object { type_id, .. } = kind
            && self.plan.owned_types.contains(&type_id)
        {
            let cx = self.cx();
            let rt = self.b.ins().load(types::I64, mem, cx, NATIVE_CTX_RT);
            let number = self.b.ins().uload8(types::I32, mem, rt, COIL_RT_NUMBER);
            self.b.ins().istore8(mem, number, at, COIL_HEADER_OWNER);
        }
        // Each payload word that names an object gains an owner, as the
        // runtime's allocation counts them (an instance's fields are stored
        // after it is made), but for one the frame's owner moves into. A
        // frame object's words own nothing.
        if !frame && matches!(kind, MirAllocKind::Enum { .. }) {
            let kinds = (extra >> 32) as u32;
            for (k, &v) in words.iter().enumerate() {
                let word_kind = if k < 16 { ((kinds >> (2 * k)) & 3) as u8 } else { common::WORD_UNKNOWN };
                let vt = ty_of(f, v);
                if matches!(word_kind, common::WORD_SCALAR | common::WORD_BYTE) || matches!(vt, MirTy::F64 | MirTy::Bool) {
                    continue;
                }
                if k < 32 && owned & (1 << k) != 0 {
                    continue;
                }
                let x = self.get(f, v);
                let x = self.coerce(x, types::I64);
                if counted_inline(vt) {
                    self.emit_hook(RETAIN, x);
                } else {
                    let (call, done) = self.maybe_object(x);
                    self.b.switch_to_block(call);
                    let zero = self.b.ins().iconst(types::I64, 0);
                    let cx = self.cx();
                    self.b.ins().call(self.rc, &[cx, x, zero]);
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(done);
                }
            }
        }
        if region {
            self.region_dirty_marks(f, kind, words, extra);
        }
        self.b.ins().jump(join, &[at.into()]);
        self.b.switch_to_block(slow);
    }

    /// For a region's new object: mark the region's end as having work for
    /// each object (`COUNTS_REGION_DIRTY`) unless the object is an enum
    /// whose words each are a number or an immortal object (another of a
    /// region's, a unit variant). An enum is not changed in place after it
    /// is built, so what it holds then is what the end finds; anything else
    /// may be.
    fn region_dirty_marks(&mut self, f: &MirFunc, kind: MirAllocKind, words: &[ValueId], extra: u64) {
        let t = MemFlagsData::trusted();
        let mem = MemFlagsData::trusted();
        let cx = self.cx();
        let counts = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_ALLOC_COUNTS);
        let at = layout_value(common::memory_layout::COUNTS_REGION_DIRTY) as i32;
        let mut checks = Vec::new();
        let mut dirty = !matches!(kind, MirAllocKind::Enum { .. });
        if !dirty {
            let kinds = (extra >> 32) as u32;
            for (k, &v) in words.iter().enumerate() {
                let word_kind = if k < 16 { ((kinds >> (2 * k)) & 3) as u8 } else { common::WORD_UNKNOWN };
                let vt = ty_of(f, v);
                if matches!(word_kind, common::WORD_SCALAR | common::WORD_BYTE) || matches!(vt, MirTy::F64 | MirTy::Bool) {
                    continue;
                }
                if !counted_inline(vt) {
                    dirty = true;
                    break;
                }
                checks.push(v);
            }
        }
        if dirty {
            let one = self.b.ins().iconst(types::I64, 1);
            self.b.ins().store(mem, one, counts, at);
            return;
        }
        for v in checks {
            let x = self.get(f, v);
            let x = self.coerce(x, types::I64);
            let (object, done) = self.maybe_object(x);
            self.b.switch_to_block(object);
            let o = self.b.ins().band_imm_u(x, !1i64);
            let c = self.b.ins().uload32(t, o, HEADER_COUNT_OFFSET);
            let mortal = self.b.ins().icmp_imm_s(IntCC::NotEqual, c, i64::from(COUNT_IMMORTAL));
            let mortal = self.b.ins().uextend(types::I64, mortal);
            let was = self.b.ins().load(types::I64, mem, counts, at);
            let now = self.b.ins().bor(was, mortal);
            self.b.ins().store(mem, now, counts, at);
            self.b.ins().jump(done, &[]);
            self.b.switch_to_block(done);
        }
    }

    /// Before a return: use every `gc::root` handle, so each one stays
    /// live until the body returns, as an unused `let r = root(h)` asks.
    fn keep_roots(&mut self, f: &MirFunc) {
        for v in self.root_handles.clone() {
            self.keep_word(f, v);
        }
    }

    /// A use of `v` that does nothing else: its word stays live to here.
    fn keep_word(&mut self, f: &MirFunc, v: ValueId) {
        let slot = *self.keep_slot.get_or_insert_with(|| {
            self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, 8, 3))
        });
        let x = self.get(f, v);
        let x = self.coerce(x, types::I64);
        self.b.ins().stack_store(types::I64, x, slot, 0);
    }

    fn words_slot(&mut self, f: &MirFunc, vs: &[ValueId]) -> cranelift_codegen::ir::Value {
        self.words_slot_with(f, vs, None)
    }

    /// [`Self::words_slot`] with the constant `last` after the words.
    fn words_slot_with(&mut self, f: &MirFunc, vs: &[ValueId], last: Option<i64>) -> cranelift_codegen::ir::Value {
        self.words_slot_consts(f, vs, last.as_slice())
    }

    /// An extern call on the runtime's call (`coil_native_ffi`),
    /// with no address: its result word.
    fn runtime_extern_call(&mut self, f: &MirFunc, dest: ValueId, sig: &compiler::native_mir::MirExternSig, args: &[ValueId]) -> cranelift_codegen::ir::Value {
        self.runtime_ffi = true;
        // A call through a C function pointer (#3272): `0`, the address and
        // the arguments, then its signature's tags.
        let at = sig.symbol.is_empty();
        let words: Vec<ValueId> = if at { args.iter().take(1).chain(args.iter().skip(2)).copied().collect() } else { args.iter().take(2).chain(args.iter().skip(3)).copied().collect() };
        let tags: Vec<i64> = if at { sig.params.iter().chain([&sig.ret]).map(|&t| i64::from(t)).collect() } else { sig.variadic.iter().flatten().map(|&t| i64::from(t)).collect() };
        let operand = (words.len() as u64 - 2) | if sig.variadic.is_some() { 1 << 16 } else { 0 } | if at { common::FFI_CALL_AT } else { 0 };
        let o = self.b.ins().iconst(types::I64, i64::from(common::FFI_OP_CALL));
        let x = self.b.ins().iconst(types::I64, operand as i64);
        let p = self.words_slot_consts(f, &words, &tags);
        let n = self.b.ins().iconst(types::I64, (words.len() + tags.len()) as i64);
        let roots = self.epoch_mark();
        let prev = self.push_call();
        let cx = self.cx();
        let call = self.b.ins().call(self.ffi, &[cx, o, x, p, n]);
        let w = self.b.inst_results(call)[0];
        self.pop_call(prev);
        self.epoch_check(roots);
        self.bail_on_helper();
        self.coerce(w, cl_ty(ty_of(f, dest)))
    }

    /// An extern call straight to the C function at `args[2]` (its
    /// address static), on `args[3..]` as `params`: its result word. No
    /// coil code runs and nothing collects during it (the program makes no
    /// callback), so it needs no roots. The runtime makes each pointer
    /// argument (lent in place or a copy, written back after the call) and
    /// packs each struct one; one that cannot be passed panics.
    #[allow(clippy::too_many_arguments)]
    fn direct_extern_call(
        &mut self,
        f: &MirFunc,
        dest: ValueId,
        sig: &compiler::native_mir::MirExternSig,
        args: &[ValueId],
        call: &CCall,
    ) -> cranelift_codegen::ir::Value {
        use cranelift_codegen::ir::{ArgumentPurpose, StackSlotData, StackSlotKind};
        let (params, ret, va) = (call.params.as_slice(), call.ret, call.va);
        let words = &args[3..];
        let ptrs: Vec<usize> = (0..params.len()).filter(|&i| matches!(params[i], CArg::Ptr(_))).collect();
        let structs: Vec<usize> = (0..params.len()).filter(|&i| matches!(params[i], CArg::Struct { .. })).collect();
        let want = cl_ty(ty_of(f, dest));
        let mut made = HashMap::default();
        let mut packed = HashMap::default();
        if !ptrs.is_empty() {
            let slot = self.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, (ptrs.len() * 8) as u32, 3));
            for (k, &i) in ptrs.iter().enumerate() {
                let CArg::Ptr(kind) = params[i] else { continue };
                let w = self.get(f, words[i]);
                let w = self.coerce(w, types::I64);
                // Where C may call back, coil code runs while C holds the
                // pointer and may grow or drop the buffer: it is a copy,
                // written back after the call, as the runtime's call makes.
                let kind = if self.cb.is_some() && kind != FFI_ARG_CSTR { kind | FFI_ARG_SHARED } else { kind };
                let mut kind_v = self.b.ins().iconst(types::I64, kind as i64);
                // A buffer that is another argument too is copied (as the
                // runtime's call does), so C sees no aliasing.
                if self.cb.is_none() && (kind == FFI_ARG_CONST_BYTES || kind == FFI_ARG_BYTES || kind == FFI_ARG_FLOATS32) {
                    for (j, &other) in words.iter().enumerate() {
                        if j != i {
                            let o = self.get(f, other);
                            let o = self.coerce(o, types::I64);
                            let same = self.b.ins().icmp(IntCC::Equal, w, o);
                            let same = self.b.ins().uextend(types::I64, same);
                            let bit = self.b.ins().ishl_imm_u(same, 8);
                            kind_v = self.b.ins().bor(kind_v, bit);
                        }
                    }
                }
                let out = self.b.ins().stack_addr(types::I64, slot, (k * 8) as i32);
                let cx = self.cx();
                self.b.ins().call(self.ffi_arg, &[cx, kind_v, w, out]);
                made.insert(i, (slot, k));
            }
        }
        // Each struct argument's C bytes, in a buffer of its own (16-byte
        // aligned, as Windows x64 wants a copy it is lent).
        for &i in &structs {
            let CArg::Struct { id, size, .. } = params[i] else { continue };
            let slot = self.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 4));
            let w = self.get(f, words[i]);
            let w = self.coerce(w, types::I64);
            let id_v = self.b.ins().iconst(types::I64, i64::from(id));
            let at = self.b.ins().stack_addr(types::I64, slot, 0);
            let cx = self.cx();
            self.b.ins().call(self.ffi_struct_in, &[cx, id_v, w, at]);
            packed.insert(i, slot);
        }
        // A callback argument whose function is a value: its C pointer,
        // made (once per function) at run time.
        let mut made_fns = HashMap::default();
        for (i, p) in params.iter().enumerate() {
            let CArg::Callback(aux) = *p else { continue };
            let known = self.cb.as_ref().is_some_and(|cb| thunk_key(aux, cb.pcs.get(&words[i]).copied()).is_some());
            if !known {
                let w = self.get(f, words[i]);
                let w = self.coerce(w, types::I64);
                let aux_v = self.b.ins().iconst(types::I64, i64::from(aux));
                let cx = self.cx();
                let call = self.b.ins().call(self.cb_fn, &[cx, w, aux_v]);
                made_fns.insert(i, self.b.inst_results(call)[0]);
            }
        }
        // An argument that cannot be passed has set its panic.
        if !ptrs.is_empty() || !structs.is_empty() || !made_fns.is_empty() {
            self.bail_on_helper();
        }
        let mut csig = Signature::new(self.c_conv);
        let mut cargs = Vec::with_capacity(params.len() + 1);
        // A struct result too large for registers: C writes it through a
        // hidden pointer, the first argument (x8 on AArch64).
        let ret_slot = match ret {
            CRet::Struct { size, .. } => Some(self.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size.max(32), 4))),
            _ => None,
        };
        if let Some(image) = &call.image {
            self.image_args(f, image, words, params, &made, &made_fns, &packed, ret_slot, &mut csig, &mut cargs);
        } else if let (CRet::Struct { n: 0, .. }, Some(slot)) = (ret, ret_slot) {
            csig.params.push(AbiParam::special(types::I64, ArgumentPurpose::StructReturn));
            cargs.push(self.b.ins().stack_addr(types::I64, slot, 0));
        }
        let zero_words = |b: &mut FunctionBuilder, csig: &mut Signature, cargs: &mut Vec<_>, ty: Type, n: u8| {
            for _ in 0..n {
                csig.params.push(AbiParam::new(ty));
                cargs.push(if ty == types::F64 { b.ins().f64const(0.0) } else { b.ins().iconst(types::I64, 0) });
            }
        };
        for (i, (&a, p)) in words.iter().zip(params).enumerate().filter(|_| call.image.is_none()) {
            if let (Some(CVa::Stack { gpad, fpad }), true) = (va, i == sig.params.len()) {
                zero_words(&mut self.b, &mut csig, &mut cargs, types::I64, gpad);
                zero_words(&mut self.b, &mut csig, &mut cargs, types::F64, fpad);
            }
            match *p {
                CArg::Struct { size, how, .. } => {
                    let slot = packed[&i];
                    match how {
                        SPass::Regs(tys, offs, n) => {
                            for (&t, &off) in tys.iter().zip(&offs).take(n as usize) {
                                csig.params.push(AbiParam::new(t));
                                cargs.push(self.b.ins().stack_load(types::I64, t, slot, i32::from(off)));
                            }
                        }
                        SPass::Stack => {
                            csig.params.push(AbiParam::special(types::I64, ArgumentPurpose::StructArgument(size)));
                            cargs.push(self.b.ins().stack_addr(types::I64, slot, 0));
                        }
                        SPass::Ref => {
                            csig.params.push(AbiParam::new(types::I64));
                            cargs.push(self.b.ins().stack_addr(types::I64, slot, 0));
                        }
                    }
                }
                _ => {
                    let v = self.c_arg_value(f, i, a, *p, &made, &made_fns);
                    csig.params.push(AbiParam::new(self.b.func.dfg.value_type(v)));
                    cargs.push(v);
                }
            }
        }
        match ret {
            CRet::Void => {}
            CRet::Word(t) | CRet::Int(t, _) => csig.returns.push(AbiParam::new(t)),
            CRet::Bool => csig.returns.push(AbiParam::new(types::I8)),
            CRet::Str => csig.returns.push(AbiParam::new(types::I64)),
            CRet::Struct { regs, n, .. } => csig.returns.extend(regs.iter().take(n as usize).map(|&t| AbiParam::new(t))),
        }
        let addr = self.get(f, args[2]);
        let mut addr = self.coerce(addr, types::I64);
        if let Some(CVa::Thunk { pad }) = va {
            zero_words(&mut self.b, &mut csig, &mut cargs, types::I64, pad);
            csig.params.push(AbiParam::new(types::I64));
            cargs.push(addr);
            addr = self.b.ins().func_addr(types::I64, self.va_call);
        }
        if let Some(CVa::ThunkF { pad }) = va {
            zero_words(&mut self.b, &mut csig, &mut cargs, types::F64, pad);
            csig.params.push(AbiParam::new(types::F64));
            cargs.push(self.b.ins().bitcast(types::F64, MemFlagsData::new(), addr));
            addr = self.b.ins().func_addr(types::I64, self.va_call_f);
        }
        // Every register is an argument: the C function's address goes in
        // the pinned register for the call alone, the context put back
        // after it.
        let target = match &call.image {
            Some(Image { va: true, .. }) => Some(std::mem::replace(&mut addr, self.b.ins().func_addr(types::I64, self.va_call_p))),
            _ => None,
        };
        let results: Vec<_> = if let Some(cb) = &self.cb {
            // A callback may run coil code: the trampoline records the
            // context the callback runs in, and a panic in it bails here.
            let shape = (csig.params.clone(), csig.returns.iter().map(|p| p.value_type).collect());
            let tramp = cb.calls[&shape];
            let cx = self.cx();
            let mut targs = vec![cx, addr];
            targs.extend(cargs);
            let roots = self.epoch_mark();
            let prev = self.push_call();
            let pin = target.map(|t| self.pin_for_call(t));
            let call = self.b.ins().call(tramp, &targs);
            let results = self.b.inst_results(call).to_vec();
            if let Some(old) = pin {
                self.b.ins().set_pinned_reg(old);
            }
            self.pop_call(prev);
            self.epoch_check(roots);
            self.bail_on_helper();
            results
        } else {
            let csig = self.b.import_signature(csig);
            let pin = target.map(|t| self.pin_for_call(t));
            let call = self.b.ins().call_indirect(csig, addr, &cargs);
            let results = self.b.inst_results(call).to_vec();
            if let Some(old) = pin {
                self.b.ins().set_pinned_reg(old);
            }
            results
        };
        let r = results.first().copied();
        let out = match (ret, r) {
            (CRet::Bool, Some(r)) => {
                let b = self.b.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
                self.b.ins().uextend(types::I64, b)
            }
            (CRet::Str, Some(r)) => {
                let cx = self.cx();
                let call = self.call_checked(self.ffi_str, &[cx, r]);
                self.b.inst_results(call)[0]
            }
            // A C `float` result widened exactly to a `float`.
            (CRet::Word(types::F32), Some(r)) => self.b.ins().fpromote(types::F64, r),
            (CRet::Word(_), Some(r)) => r,
            (CRet::Int(_, true), Some(r)) => self.b.ins().sextend(types::I64, r),
            (CRet::Int(_, false), Some(r)) => self.b.ins().uextend(types::I64, r),
            (CRet::Struct { id, offs, .. }, _) => {
                let slot = ret_slot.expect("a struct result has its buffer");
                for (&w, &off) in results.iter().zip(&offs) {
                    self.b.ins().stack_store(types::I64, w, slot, i32::from(off));
                }
                let id_v = self.b.ins().iconst(types::I64, i64::from(id));
                let at = self.b.ins().stack_addr(types::I64, slot, 0);
                let cx = self.cx();
                let call = self.call_checked(self.ffi_struct_out, &[cx, id_v, at]);
                self.b.inst_results(call)[0]
            }
            _ => self.b.ins().iconst(types::I64, 0),
        };
        // A returned string may be an argument's copy: it is read first.
        if !ptrs.is_empty() || params.iter().any(|p| matches!(p, CArg::Struct { lends: true, .. })) {
            let cx = self.cx();
            self.b.ins().call(self.ffi_done, &[cx]);
        }
        self.coerce(out, want)
    }

    /// A direct extern call's argument `i` (on `a`, passed as `p`, not a
    /// struct) as its C type: an `i64`, `f64`, `f32` or (a `bool`) `i8`.
    fn c_arg_value(
        &mut self,
        f: &MirFunc,
        i: usize,
        a: ValueId,
        p: CArg,
        made: &HashMap<usize, (cranelift_codegen::ir::StackSlot, usize)>,
        made_fns: &HashMap<usize, cranelift_codegen::ir::Value>,
    ) -> cranelift_codegen::ir::Value {
        match p {
            CArg::Callback(aux) => {
                let cb = self.cb.as_ref().expect("a callback argument runs in a program that calls back");
                match thunk_key(aux, cb.pcs.get(&a).copied()) {
                    Some(key) => {
                        let thunk = cb.thunks[&key];
                        self.b.ins().func_addr(types::I64, thunk)
                    }
                    None => made_fns[&i],
                }
            }
            CArg::Ptr(_) => {
                let (slot, k) = made[&i];
                self.b.ins().stack_load(types::I64, types::I64, slot, (k * 8) as i32)
            }
            CArg::Word(t) => {
                let w = self.get(f, a);
                match t {
                    types::F64 => self.coerce(w, types::F64),
                    // A C `float`: the `float` word rounded to 32 bits.
                    types::F32 => {
                        let w = self.coerce(w, types::F64);
                        self.b.ins().fdemote(types::F32, w)
                    }
                    types::I64 => self.coerce(w, types::I64),
                    // A `bool` word is `0` or `1`: its low byte.
                    _ => {
                        let w = self.coerce(w, types::I64);
                        self.b.ins().ireduce(t, w)
                    }
                }
            }
            CArg::Int(t, signed) => {
                let w = self.get(f, a);
                let w = self.coerce(w, types::I64);
                let narrow = self.b.ins().ireduce(t, w);
                if signed { self.b.ins().sextend(types::I64, narrow) } else { self.b.ins().uextend(types::I64, narrow) }
            }
            CArg::Struct { .. } => unreachable!("a struct argument is passed from its buffer"),
        }
    }

    /// The parameters of an [`Image`] call: each argument's pieces put in
    /// the registers and stack bytes its plan names (a struct's from its
    /// buffer in `packed`, an indirect one's address, the result buffer's
    /// address where the plan takes one), then each register and stack
    /// word as a parameter.
    #[allow(clippy::too_many_arguments)]
    fn image_args(
        &mut self,
        f: &MirFunc,
        image: &Image,
        words: &[ValueId],
        params: &[CArg],
        made: &HashMap<usize, (cranelift_codegen::ir::StackSlot, usize)>,
        made_fns: &HashMap<usize, cranelift_codegen::ir::Value>,
        packed: &HashMap<usize, cranelift_codegen::ir::StackSlot>,
        ret_slot: Option<cranelift_codegen::ir::StackSlot>,
        csig: &mut Signature,
        cargs: &mut Vec<cranelift_codegen::ir::Value>,
    ) {
        use common::c_abi::{ArgPlan, Loc, Reg, RetPlan};
        use cranelift_codegen::ir::{ArgumentPurpose, StackSlotData, StackSlotKind, Value};
        // A narrow integer stored whole up to 4 bytes past its own may run
        // past the last argument.
        let stack = self.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, image.plan.stack_size + 8, 3));
        let mut regs: HashMap<Reg, Value> = HashMap::default();
        if let (RetPlan::Indirect { reg }, Some(slot)) = (&image.plan.ret, ret_slot) {
            let at = self.b.ins().stack_addr(types::I64, slot, 0);
            regs.insert(*reg, at);
        }
        // A register's value from a scalar: the bits as they are.
        let as_gpr = |b: &mut FunctionBuilder, v: Value| match b.func.dfg.value_type(v) {
            types::I64 => v,
            types::F64 => b.ins().bitcast(types::I64, MemFlagsData::new(), v),
            types::F32 => {
                let x = b.ins().bitcast(types::I32, MemFlagsData::new(), v);
                b.ins().uextend(types::I64, x)
            }
            _ => b.ins().uextend(types::I64, v),
        };
        let as_fpr = |b: &mut FunctionBuilder, v: Value| match b.func.dfg.value_type(v) {
            types::F64 => v,
            _ => {
                let x = as_gpr(b, v);
                b.ins().bitcast(types::F64, MemFlagsData::new(), x)
            }
        };
        for (i, ((&a, &p), plan)) in words.iter().zip(params).zip(&image.plan.args).enumerate() {
            let buf = packed.get(&i).copied();
            let pieces: Vec<(Option<Value>, common::c_abi::Piece)> = match plan {
                ArgPlan::Indirect { loc } => {
                    let at = self.b.ins().stack_addr(types::I64, buf.expect("an indirect argument is a struct"), 0);
                    vec![(Some(at), common::c_abi::Piece { src: 0, size: 8, loc: *loc, width: 8, fill: common::c_abi::Fill::Bytes })]
                }
                ArgPlan::Direct(pieces) => {
                    let v = if buf.is_some() { None } else { Some(self.c_arg_value(f, i, a, p, made, made_fns)) };
                    pieces.iter().map(|&pc| (v, pc)).collect()
                }
            };
            for (v, pc) in pieces {
                match (v, pc.loc) {
                    (Some(v), Loc::Reg(r @ Reg::Gpr(_))) => {
                        regs.insert(r, as_gpr(&mut self.b, v));
                    }
                    (Some(v), Loc::Reg(r @ Reg::Fpr(_))) => {
                        regs.insert(r, as_fpr(&mut self.b, v));
                    }
                    (Some(v), Loc::Stack(off)) => {
                        let ty = self.b.func.dfg.value_type(v);
                        let v = match ty {
                            types::F64 | types::F32 => v,
                            // An integer as its slot takes it: a whole word,
                            // or (Apple arm64) its own size, extended to
                            // 32 bits as C callers do.
                            _ if pc.width >= 8 => as_gpr(&mut self.b, v),
                            types::I64 if pc.size == 8 => v,
                            types::I64 => self.b.ins().ireduce(types::I32, v),
                            _ => self.b.ins().uextend(types::I32, v),
                        };
                        self.b.ins().stack_store(types::I64, v, stack, off as i32);
                    }
                    (None, loc) => {
                        let slot = buf.expect("a struct argument has its buffer");
                        let src = pc.src as i32;
                        match loc {
                            Loc::Reg(r @ Reg::Gpr(_)) => {
                                let w = self.b.ins().stack_load(types::I64, types::I64, slot, src);
                                regs.insert(r, w);
                            }
                            Loc::Reg(r @ Reg::Fpr(_)) => {
                                let w = if pc.size == 4 {
                                    let x = self.b.ins().stack_load(types::I64, types::F32, slot, src);
                                    as_fpr(&mut self.b, x)
                                } else {
                                    self.b.ins().stack_load(types::I64, types::F64, slot, src)
                                };
                                regs.insert(r, w);
                            }
                            // The bytes copied as they are.
                            Loc::Stack(off) => {
                                let mut k = 0;
                                for (n, ty) in [(8, types::I64), (4, types::I32), (2, types::I16), (1, types::I8)] {
                                    while pc.size - k >= n {
                                        let w = self.b.ins().stack_load(types::I64, ty, slot, src + k as i32);
                                        self.b.ins().stack_store(types::I64, w, stack, (off + k) as i32);
                                        k += n;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for (s, t) in image.slots() {
            let v = match s {
                ImageSlot::Sret => {
                    csig.params.push(AbiParam::special(t, ArgumentPurpose::StructReturn));
                    cargs.push(regs[&Reg::Gpr(8)]);
                    continue;
                }
                ImageSlot::Gpr(n) => regs.get(&Reg::Gpr(n)).copied().unwrap_or_else(|| self.b.ins().iconst(types::I64, 0)),
                ImageSlot::Fpr(n) => regs.get(&Reg::Fpr(n)).copied().unwrap_or_else(|| self.b.ins().f64const(0.0)),
                ImageSlot::Word(off) => self.b.ins().stack_load(types::I64, types::I64, stack, off as i32),
            };
            csig.params.push(AbiParam::new(t));
            cargs.push(v);
        }
    }

    /// Put `target` in the pinned register for the call that follows: the
    /// value to put back after it.
    fn pin_for_call(&mut self, target: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let old = self.b.ins().get_pinned_reg(types::I64);
        self.b.ins().set_pinned_reg(target);
        old
    }

    /// [`Self::words_slot`] with the constants `tail` after the words.
    fn words_slot_consts(&mut self, f: &MirFunc, vs: &[ValueId], tail: &[i64]) -> cranelift_codegen::ir::Value {
        let n = vs.len() + tail.len();
        let slot = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            (n.max(1) * 8) as u32,
            3,
        ));
        for (i, v) in vs.iter().enumerate() {
            let x = self.get(f, *v);
            let x = self.coerce(x, types::I64);
            self.b.ins().stack_store(types::I64, x, slot, (i * 8) as i32);
        }
        for (i, &c) in tail.iter().enumerate() {
            let x = self.b.ins().iconst(types::I64, c);
            self.b.ins().stack_store(types::I64, x, slot, ((vs.len() + i) * 8) as i32);
        }
        self.b.ins().stack_addr(types::I64, slot, 0)
    }

    /// Payload word `index` of the matched `scrutinee` (word `s`): a niche
    /// word is its own payload; a boxed
    /// enum's comes from its object.
    fn payload(&mut self, f: &MirFunc, scrutinee: ValueId, s: cranelift_codegen::ir::Value, index: u32) -> cranelift_codegen::ir::Value {
        let s = self.coerce(s, types::I64);
        if matches!(ty_of(f, scrutinee), MirTy::NicheOpt | MirTy::NicheRes) {
            return s;
        }
        let Some(&(ptr, len)) = self.payload_views.get(&scrutinee) else {
            return self.product_load(s, index);
        };
        // The view when it has the word; otherwise the in-place read,
        // which takes the view for the next read.
        let (have, take, done) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.append_block_param(done, types::I64);
        let n = self.b.use_var(len);
        let p = self.b.use_var(ptr);
        let has = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, i64::from(index));
        self.b.ins().brif(has, have, &[], take, &[]);
        self.b.switch_to_block(have);
        let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), p, i64::from(index) as i32 * 8);
        self.b.ins().jump(done, &[w.into()]);
        self.b.switch_to_block(take);
        let (fast, slow, view) = self.product_slot_view(s, index, false);
        self.b.switch_to_block(slow);
        let args = self.bail_args(TRAP_HELPER);
        self.b.ins().jump(self.bail, &args);
        self.b.switch_to_block(fast);
        let (vp, vn) = view;
        self.b.def_var(ptr, vp);
        self.b.def_var(len, vn);
        let at = self.b.block_params(fast)[0];
        let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
        self.b.ins().jump(done, &[w.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// Enum object `o`'s `tag | payload length << 32`, read in place, or
    /// from `coil_native_enum_tag` for anything the inline read does not
    /// know (`0`, another kind, another payload storage), which bails when
    /// `o` is not an enum. With `view`, it takes the payload's `(pointer, length)` too on the
    /// in-place paths ([`Self::payload_views`]).
    fn enum_tag_word(&mut self, o: cranelift_codegen::ir::Value, view: Option<(Variable, Variable)>) -> cranelift_codegen::ir::Value {
        let o = self.coerce(o, types::I64);
        let l = PRODUCT_SLOTS;
        let flags = MemFlagsData::trusted();
        let (kind, storage, inline, spill_test, spill, slow, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(done, types::I64);
        self.b.ins().brif(o, kind, &[], slow, &[]);
        self.b.switch_to_block(kind);
        let k = self.b.ins().uload8(types::I64, flags, o, l.kind_at as i32);
        let is_enum = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.enum_kind));
        self.b.ins().brif(is_enum, storage, &[], slow, &[]);
        self.b.switch_to_block(storage);
        let tag = self.b.ins().uload32(flags, o, l.enum_tag_at as i32);
        let st = self.b.ins().uload8(types::I64, flags, o, l.storage_at as i32);
        let is_inline = self.b.ins().icmp_imm_s(IntCC::Equal, st, i64::from(l.inline_tag));
        self.b.ins().brif(is_inline, inline, &[], spill_test, &[]);
        self.b.switch_to_block(inline);
        let len = self.b.ins().uload8(types::I64, flags, o, l.inline_len_at as i32);
        if let Some((vp, vn)) = view {
            let ptr = self.b.ins().iadd_imm_s(o, i64::from(l.inline_slots_at));
            self.b.def_var(vp, ptr);
            self.b.def_var(vn, len);
        }
        let hi = self.b.ins().ishl_imm_u(len, 32);
        let tl = self.b.ins().bor(tag, hi);
        self.b.ins().jump(done, &[tl.into()]);
        self.b.switch_to_block(spill_test);
        let is_spill = self.b.ins().icmp_imm_s(IntCC::Equal, st, i64::from(l.spill_tag));
        self.b.ins().brif(is_spill, spill, &[], slow, &[]);
        self.b.switch_to_block(spill);
        let len = self.b.ins().load(types::I64, flags, o, l.spill_len_at as i32);
        if let Some((vp, vn)) = view {
            let ptr = self.b.ins().load(types::I64, flags, o, l.spill_ptr_at as i32);
            self.b.def_var(vp, ptr);
            self.b.def_var(vn, len);
        }
        let hi = self.b.ins().ishl_imm_u(len, 32);
        let tl = self.b.ins().bor(tag, hi);
        self.b.ins().jump(done, &[tl.into()]);
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        let call = self.b.ins().call(self.enum_tag, &[o]);
        let tl = self.b.inst_results(call)[0];
        // Only the helper says `-1` (not an enum): the in-place reads found one.
        let not_enum = self.b.ins().icmp_imm_s(IntCC::Equal, tl, -1);
        self.bail_if(not_enum, TRAP_HELPER);
        self.b.ins().jump(done, &[tl.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// Enum object `o`'s tag, read in place, or from
    /// `coil_native_enum_tag` for anything else (`0`, another kind), which
    /// bails when `o` is not an enum.
    fn enum_tag(&mut self, o: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let o = self.coerce(o, types::I64);
        let l = PRODUCT_SLOTS;
        let flags = MemFlagsData::trusted();
        let (kind, read, slow, done) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.append_block_param(done, types::I64);
        self.b.ins().brif(o, kind, &[], slow, &[]);
        self.b.switch_to_block(kind);
        let k = self.b.ins().uload8(types::I64, flags, o, l.kind_at as i32);
        let is_enum = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.enum_kind));
        self.b.ins().brif(is_enum, read, &[], slow, &[]);
        self.b.switch_to_block(read);
        let tag = self.b.ins().uload32(flags, o, l.enum_tag_at as i32);
        self.b.ins().jump(done, &[tag.into()]);
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        let call = self.b.ins().call(self.enum_tag, &[o]);
        let tl = self.b.inst_results(call)[0];
        let not_enum = self.b.ins().icmp_imm_s(IntCC::Equal, tl, -1);
        self.bail_if(not_enum, TRAP_HELPER);
        let tag = self.b.ins().band_imm_u(tl, 0xffff_ffff);
        self.b.ins().jump(done, &[tag.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// [`Self::enum_tag`] of `o`, read once per value: the tag `var` holds
    /// when a tag test of `o` ran before, else read and kept there.
    fn cached_enum_tag(&mut self, o: cranelift_codegen::ir::Value, var: Variable) -> cranelift_codegen::ir::Value {
        let (read, done) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(done, types::I64);
        let known = self.b.use_var(var);
        let unknown = self.b.ins().icmp_imm_s(IntCC::Equal, known, UNKNOWN_TAG);
        self.b.ins().brif(unknown, read, &[], done, &[known.into()]);
        self.b.switch_to_block(read);
        let t = self.enum_tag(o);
        self.b.def_var(var, t);
        self.b.ins().jump(done, &[t.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// Word `slot` of product object `o`, read in place
    /// ([`Self::product_slot`]). Only a compiler bug reads a slot of
    /// anything else, or past the object: that bails (a panic).
    fn product_load(&mut self, o: cranelift_codegen::ir::Value, slot: u32) -> cranelift_codegen::ir::Value {
        let o = self.coerce(o, types::I64);
        let (fast, slow) = self.product_slot(o, slot, false);
        self.b.switch_to_block(slow);
        let args = self.bail_args(TRAP_HELPER);
        self.b.ins().jump(self.bail, &args);
        self.b.switch_to_block(fast);
        let at = self.b.block_params(fast)[0];
        self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0)
    }

    /// Fill `v`'s view right after `v` is defined, when the body indexes it.
    fn view_of(&mut self, f: &MirFunc, v: ValueId) {
        self.lane_view_of(f, v);
        if let Some(&vars) = self.views.get(&v)
            && self.lazy_views.contains(&v)
        {
            let (unknown, zero) = (self.b.ins().iconst(types::I64, VIEW_UNKNOWN), self.b.ins().iconst(types::I64, 0));
            self.def_view_state(vars, unknown, zero, zero);
            return;
        }
        self.fill_view(f, v, true);
    }

    /// Take `array`'s word view again when it was dropped (an op that may
    /// move its storage ran since it was taken), in a cold block, so the
    /// element accesses after a call or a push stay in place.
    fn ensure_view(&mut self, f: &MirFunc, array: ValueId) {
        let ok = self.views[&array].ok;
        let state = self.b.use_var(ok);
        let unknown = self.b.ins().icmp_imm_s(IntCC::Equal, state, VIEW_UNKNOWN);
        let (fill, have) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(unknown, fill, &[], have, &[]);
        self.b.set_cold_block(fill);
        self.b.switch_to_block(fill);
        self.fill_view(f, array, false);
        self.b.ins().jump(have, &[]);
        self.b.switch_to_block(have);
    }

    /// The length of `array`, a string or an array whose word view has not
    /// been taken yet ([`Self::fresh_views`]): what kind of object it is
    /// decides, with no test of a view first. An array's view is taken here.
    fn first_len(&mut self, f: &MirFunc, dest: ValueId, array: ValueId) {
        let a = self.get(f, array);
        let word = self.coerce(a, types::I64);
        let [kind_b, tag_b, words_b, other_b, test_b, str_b, helper, join] = std::array::from_fn(|_| self.b.create_block());
        self.b.append_block_param(join, types::I64);
        let (l, sl, t) = (ARRAY_SLOTS, STRING_SLOTS, MemFlagsData::trusted());
        self.b.ins().brif(word, kind_b, &[], helper, &[]);
        self.b.switch_to_block(kind_b);
        let kind = self.b.ins().uload8(types::I64, t, word, l.kind_at as i32);
        let is_array = self.b.ins().icmp_imm_s(IntCC::Equal, kind, i64::from(l.kind));
        self.b.ins().brif(is_array, tag_b, &[], test_b, &[]);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, word, l.data_at as i32);
        let is_words = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        self.b.ins().brif(is_words, words_b, &[], other_b, &[]);
        // Arrays of words, most of them.
        self.b.switch_to_block(words_b);
        let n = self.b.ins().load(types::I64, t, word, l.len_at as i32);
        let view = self.views[&array];
        let ptr = self.b.ins().load(types::I64, t, word, l.ptr_at as i32);
        let plain = self.b.ins().iconst(types::I64, VIEW_PLAIN as i64);
        self.b.def_var(view.ok, plain);
        self.b.def_var(view.ptr, ptr);
        self.b.def_var(view.words, n);
        self.b.ins().jump(join, &[n.into()]);
        // Bytes, singles and what only the runtime knows.
        self.b.switch_to_block(other_b);
        self.fill_view(f, array, false);
        let view = self.views[&array];
        let state = self.b.use_var(view.ok);
        let known = self.view_has_len(state);
        let n = self.view_len(view);
        self.b.ins().brif(known, join, &[n.into()], helper, &[]);
        self.b.switch_to_block(test_b);
        let is_string = self.b.ins().icmp_imm_s(IntCC::Equal, kind, i64::from(sl.kind));
        self.b.ins().brif(is_string, str_b, &[], helper, &[]);
        self.b.switch_to_block(str_b);
        let n = self.inline_str_len(word);
        self.b.ins().jump(join, &[n.into()]);
        self.b.set_cold_block(helper);
        self.b.switch_to_block(helper);
        let call = self.b.ins().call(self.len, &[a]);
        let n = self.b.inst_results(call)[0];
        self.b.ins().jump(join, &[n.into()]);
        self.b.switch_to_block(join);
        let n = self.b.block_params(join)[0];
        self.set(f, dest, n);
    }

    /// `v`'s word view, from the runtime ([`coil_native_view`]),
    /// or read in place for a load's view ([`Self::inline_view`]).
    /// At `v`'s definition (`at_def`) an eager word view of an array a
    /// loop indexes comes from the runtime call: its in-place blocks before
    /// the loop cost the loop registers (#3115). A view taken again after
    /// it was dropped, or a lazy or byte read's, is read in place.
    fn fill_view(&mut self, f: &MirFunc, v: ValueId, at_def: bool) {
        let Some(&vars) = self.views.get(&v) else {
            return;
        };
        self.fresh_views.remove(&v);
        if !self.stored.contains(&v) && (!at_def || self.byte_read.contains(&v) || self.lazy_views.contains(&v)) {
            let a = self.get(f, v);
            let a = self.coerce(a, types::I64);
            let [st, p, words, bytes, singles] = self.inline_view(a);
            self.b.def_var(vars.ok, st);
            self.b.def_var(vars.ptr, p);
            self.b.def_var(vars.words, words);
            self.b.def_var(vars.bytes, bytes);
            self.b.def_var(vars.singles, singles);
            return;
        }
        let a = self.get(f, v);
        // No array (a string, an instance, a tuple): no view, as
        // `coil_native_view` answers, without the call. Not at the
        // definition of a value the body takes an element of: that is an
        // array, and the test's blocks before its loop cost the loop
        // registers (#3290, as #3115). The two ways meet in the state word
        // alone, the pointer and length read from the view slot after.
        let l = ARRAY_SLOTS;
        let not_array = ty_of(f, v) == MirTy::HeapRef && !(at_def && self.indexed.contains(&v));
        let out = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
        let r = if not_array {
            let a = self.coerce(a, types::I64);
            let (kind_b, call_b, none_b, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
            self.b.append_block_param(join, types::I64);
            self.b.ins().brif(a, kind_b, &[], none_b, &[]);
            self.b.switch_to_block(kind_b);
            let kd = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), a, l.kind_at as i32);
            let is = self.b.ins().icmp_imm_s(IntCC::Equal, kd, i64::from(l.kind));
            self.b.ins().brif(is, call_b, &[], none_b, &[]);
            self.b.switch_to_block(none_b);
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.ins().stack_store(types::I64, zero, self.view_slot, 0);
            self.b.ins().stack_store(types::I64, zero, self.view_slot, 8);
            self.b.ins().jump(join, &[zero.into()]);
            self.b.switch_to_block(call_b);
            let store = self.b.ins().iconst(types::I64, i64::from(self.stored.contains(&v)));
            let call = self.b.ins().call(self.view, &[a, store, out]);
            let r = self.b.inst_results(call)[0];
            self.b.ins().jump(join, &[r.into()]);
            self.b.switch_to_block(join);
            self.b.block_params(join)[0]
        } else {
            let store = self.b.ins().iconst(types::I64, i64::from(self.stored.contains(&v)));
            let call = self.b.ins().call(self.view, &[a, store, out]);
            self.b.inst_results(call)[0]
        };
        let p = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 0);
        let n = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 8);
        self.def_view_state(vars, r, p, n);
    }

    /// Whether `v` may be read in the block being lowered or after it
    /// before it is defined again: its definition dominates the block (a
    /// parameter's always does). A push need not drop the view of any
    /// other value: its variables would only be carried through a loop
    /// (#3253).
    fn may_read_here(&self, v: ValueId) -> bool {
        match (self.def_blocks.get(&v), self.mir_block, &self.mir_dom) {
            (Some(&d), Some(at), Some(dom)) => dom.dominates(d, at),
            _ => true,
        }
    }

    /// The [`Self::fixed_views`] objects whose slots need no test in block
    /// `b`: a block lowered before it that dominates it read one, and the
    /// object is a parameter or defined in that block or where the way
    /// from that block cannot lead (so it is not defined again between).
    fn fixed_proven(&self, f: &MirFunc, b: BlockId) -> HashSet<ValueId> {
        let Some(dom) = &self.mir_dom else { return HashSet::default() };
        let mut out = HashSet::default();
        for (&o, reads) in &self.fixed_reads {
            let def = self.def_blocks.get(&o).copied().filter(|_| !f.params.contains(&o));
            if reads.iter().any(|&a| a != b && dom.dominates(a, b) && def.is_none_or(|d| d == a || !reaches(f, a, d))) {
                out.insert(o);
            }
        }
        out
    }

    /// Fresh variables for an array's view.
    fn declare_view(&mut self) -> ViewVars {
        ViewVars {
            ok: self.b.declare_var(types::I64),
            ptr: self.b.declare_var(types::I64),
            words: self.b.declare_var(types::I64),
            bytes: self.b.declare_var(types::I64),
            singles: self.b.declare_var(types::I64),
        }
    }

    /// Define view `v` as state `st` with pointer `p` and length `n`: `n`
    /// goes in the length of `st`'s kind, `0` in the others.
    fn def_view_state(&mut self, v: ViewVars, st: cranelift_codegen::ir::Value, p: cranelift_codegen::ir::Value, n: cranelift_codegen::ir::Value) {
        let zero = self.b.ins().iconst(types::I64, 0);
        let plain = self.b.ins().icmp_imm_s(IntCC::Equal, st, VIEW_PLAIN as i64);
        let words = self.b.ins().select(plain, n, zero);
        let is_bytes = self.b.ins().icmp_imm_s(IntCC::Equal, st, VIEW_BYTES as i64);
        let bytes = self.b.ins().select(is_bytes, n, zero);
        let is_singles = self.b.ins().icmp_imm_s(IntCC::Equal, st, VIEW_SINGLES as i64);
        let singles = self.b.ins().select(is_singles, n, zero);
        self.b.def_var(v.ok, st);
        self.b.def_var(v.ptr, p);
        self.b.def_var(v.words, words);
        self.b.def_var(v.bytes, bytes);
        self.b.def_var(v.singles, singles);
    }

    /// Drop view `v` when `cond` holds: state [`VIEW_UNKNOWN`] (taken
    /// again at its next access) and no length. `len` is the one length
    /// it can have then: a view whose pointer is a push's storage is of
    /// that storage's kind, and the other two lengths are `0` already.
    fn drop_view_if(&mut self, v: ViewVars, len: Variable, cond: cranelift_codegen::ir::Value) {
        let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
        let zero = self.b.ins().iconst(types::I64, 0);
        let st = self.b.use_var(v.ok);
        let st = self.b.ins().select(cond, unknown, st);
        self.b.def_var(v.ok, st);
        let n = self.b.use_var(len);
        let n = self.b.ins().select(cond, zero, n);
        self.b.def_var(len, n);
    }

    /// The length of view `v`: the one of its kind (the others are `0`).
    fn view_len(&mut self, v: ViewVars) -> cranelift_codegen::ir::Value {
        let w = self.b.use_var(v.words);
        let b = self.b.use_var(v.bytes);
        let s = self.b.use_var(v.singles);
        let n = self.b.ins().bor(w, b);
        self.b.ins().bor(n, s)
    }

    /// Array `a`'s load view in place, as `coil_native_view` takes it:
    /// `[state, pointer, words, bytes, singles]` for its words
    /// ([`VIEW_PLAIN`]), its packed bytes ([`VIEW_BYTES`])
    /// or its singles ([`VIEW_SINGLES`]), with the length in its
    /// kind's slot and `0` in the others; else state `0` and no length.
    fn inline_view(&mut self, a: cranelift_codegen::ir::Value) -> [cranelift_codegen::ir::Value; 5] {
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let (kind_b, tag_b, words_b, bytes_test, bytes_b, join) =
            (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        for _ in 0..5 {
            self.b.append_block_param(join, types::I64);
        }
        let zero = self.b.ins().iconst(types::I64, 0);
        let none = [zero.into(); 5];
        self.b.ins().brif(a, kind_b, &[], join, &none);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        self.b.ins().brif(is, tag_b, &[], join, &none);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        self.b.ins().brif(is, words_b, &[], bytes_test, &[]);
        self.b.switch_to_block(words_b);
        let p = self.b.ins().load(types::I64, t, a, l.ptr_at as i32);
        let n = self.b.ins().load(types::I64, t, a, l.len_at as i32);
        let plain = self.b.ins().iconst(types::I64, VIEW_PLAIN as i64);
        self.b.ins().jump(join, &[plain.into(), p.into(), n.into(), zero.into(), zero.into()]);
        self.b.switch_to_block(bytes_test);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
        let (singles_test, singles_b) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(is, bytes_b, &[], singles_test, &[]);
        self.b.switch_to_block(bytes_b);
        let p = self.b.ins().load(types::I64, t, a, l.bytes_ptr_at as i32);
        let n = self.b.ins().load(types::I64, t, a, l.bytes_len_at as i32);
        let bytes = self.b.ins().iconst(types::I64, VIEW_BYTES as i64);
        self.b.ins().jump(join, &[bytes.into(), p.into(), zero.into(), n.into(), zero.into()]);
        self.b.switch_to_block(singles_test);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.singles_tag));
        self.b.ins().brif(is, singles_b, &[], join, &none);
        self.b.switch_to_block(singles_b);
        let p = self.b.ins().load(types::I64, t, a, l.singles_ptr_at as i32);
        let n = self.b.ins().load(types::I64, t, a, l.singles_len_at as i32);
        let singles = self.b.ins().iconst(types::I64, VIEW_SINGLES as i64);
        self.b.ins().jump(join, &[singles.into(), p.into(), zero.into(), zero.into(), n.into()]);
        self.b.switch_to_block(join);
        let ps = self.b.block_params(join);
        [ps[0], ps[1], ps[2], ps[3], ps[4]]
    }

    /// After a helper stored into an array: a byte array's storage may have
    /// moved to words (a word that is not a byte), so each byte view is
    /// taken again at its next access.
    fn drop_byte_views(&mut self) {
        let views: Vec<_> = self.views.iter().filter(|(id, _)| self.byte_views.contains(id)).map(|(_, v)| *v).collect();
        if views.is_empty() {
            return;
        }
        let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
        let zero = self.b.ins().iconst(types::I64, 0);
        for v in views {
            let st = self.b.use_var(v.ok);
            let bytes = self.b.ins().icmp_imm_s(IntCC::Equal, st, VIEW_BYTES as i64);
            let st = self.b.ins().select(bytes, unknown, st);
            self.b.def_var(v.ok, st);
            // Only a byte view has a byte length.
            self.b.def_var(v.bytes, zero);
        }
    }

    /// The `F32` variable of `float32` value `v` (a `RoundF32` result or a
    /// φ of them, [`single_values`]), declared at its first use.
    fn single_var(&mut self, v: ValueId) -> Option<Variable> {
        if !self.singles.vars.contains(&v) {
            return None;
        }
        if let Some(&var) = self.singles.declared.get(&v) {
            return Some(var);
        }
        let var = self.b.declare_var(types::F32);
        self.singles.declared.insert(v, var);
        Some(var)
    }

    /// `v`, a double that is exactly a single, as that single: its `F32`
    /// variable, the constant, or a demotion (exact) of the double.
    fn single_of(&mut self, f: &MirFunc, v: ValueId) -> cranelift_codegen::ir::Value {
        if let Some(&bits) = self.singles.consts.get(&v) {
            return self.b.ins().f32const(f64::from_bits(bits) as f32);
        }
        if let Some(var) = self.single_var(v) {
            return self.b.use_var(var);
        }
        let d = self.get(f, v);
        self.b.ins().fdemote(types::F32, d)
    }

    /// `RoundF32` of `src` (its double `a`) as a single: a `+ - * /` of
    /// two singles runs on singles, which rounds as the double operation
    /// rounded once does (a double has more than `2 * 24 + 2` significand
    /// bits); anything else is demoted.
    fn round_single(&mut self, f: &MirFunc, src: ValueId, a: cranelift_codegen::ir::Value) -> Result<cranelift_codegen::ir::Value, String> {
        if let Some(&Some(var)) = self.singles.loads.get(&src) {
            return Ok(self.b.use_var(var));
        }
        if let Some(&(op, lhs, rhs)) = self.singles.bins.get(&src) {
            let (x, y) = (self.single_of(f, lhs), self.single_of(f, rhs));
            return Ok(match op {
                MirBinOp::Add => self.b.ins().fadd(x, y),
                MirBinOp::Sub => self.b.ins().fsub(x, y),
                MirBinOp::Mul => self.b.ins().fmul(x, y),
                _ => self.b.ins().fdiv(x, y),
            });
        }
        Ok(self.b.ins().fdemote(types::F32, a))
    }

    /// The `F32` variable of read `dest` ([`SingleValues::loads`]): one
    /// for every copy of the read, so a use past copies that join reads
    /// the one that ran, not one only the other copy defines.
    fn load_var(&mut self, dest: ValueId) -> Variable {
        if let Some(&Some(var)) = self.singles.loads.get(&dest) {
            return var;
        }
        let var = self.b.declare_var(types::F32);
        self.singles.loads.insert(dest, Some(var));
        var
    }

    /// An `Index` read of a `float32` element ([`SingleValues::loads`]):
    /// its singles view first, then its word view, then the helper. Each
    /// path leaves the rounded single in the read's `F32` variable as well
    /// as the word: a single read as it is, a word demoted.
    fn single_index(&mut self, f: &MirFunc, dest: ValueId, array: ValueId, index: ValueId) {
        let a = self.get(f, array);
        let i = self.get(f, index);
        let var = self.load_var(dest);
        // Nothing reads the word: the `RoundF32`s read the single, so no
        // path carries a word to the join (a zero there was an instruction
        // after every load).
        let word = !self.singles.only_rounded.contains(&dest);
        let join = self.b.create_block();
        if word {
            self.b.append_block_param(join, types::I64);
        }
        let (sfast, words) = self.in_singles_view(array, i);
        self.b.switch_to_block(sfast);
        let at = self.b.block_params(sfast)[0];
        let s = self.b.ins().load(types::F32, MemFlagsData::trusted(), at, 0);
        self.b.def_var(var, s);
        if word {
            let d = self.b.ins().fpromote(types::F64, s);
            let w = self.b.ins().bitcast(types::I64, MemFlagsData::new(), d);
            self.b.ins().jump(join, &[w.into()]);
        } else {
            self.b.ins().jump(join, &[]);
        }
        self.b.switch_to_block(words);
        let (fast, slow, wjoin) = self.in_view(f, array, i, true);
        self.b.switch_to_block(fast);
        let at = self.element(array, i);
        let w = self.b.ins().load(types::I64, MemFlagsData::trusted(), at, 0);
        self.b.ins().jump(wjoin, &[w.into()]);
        self.b.switch_to_block(slow);
        let w = self.index_helper(a, i);
        self.b.ins().jump(wjoin, &[w.into()]);
        self.b.switch_to_block(wjoin);
        let w = self.b.block_params(wjoin)[0];
        let d = self.b.ins().bitcast(types::F64, MemFlagsData::new(), w);
        let s = self.b.ins().fdemote(types::F32, d);
        self.b.def_var(var, s);
        if word {
            self.b.ins().jump(join, &[w.into()]);
        } else {
            self.b.ins().jump(join, &[]);
        }
        self.b.switch_to_block(join);
        let w = if word { self.b.block_params(join)[0] } else { self.b.ins().iconst(types::I64, 0) };
        self.set_word(f, dest, w);
        self.view_of(f, dest);
    }

    /// A `StoreIndex` of a `float32` value ([`SingleValues::vars`]): its
    /// single into the array's singles view first (it fits), then its word
    /// into the word view, then the helper.
    fn single_store_index(&mut self, f: &MirFunc, dest: ValueId, array: ValueId, index: ValueId, value: ValueId) {
        let a = self.get(f, array);
        let i = self.get(f, index);
        let v = self.get(f, value);
        let v = self.coerce(v, types::I64);
        let join = self.b.create_block();
        let words = self.b.create_block();
        // The singles view's store runs here, before the branch: into the
        // element in view, into scratch otherwise (the word view or the
        // helper then stores it). Cranelift computes a pure value where it
        // is first used, and again in each later block that use's block
        // does not dominate: stored in the in-view arm, the single's
        // arithmetic ran again for the next store and the loop's back edge.
        let view = self.views[&array];
        let c = self.singles_has(array, i);
        let p = self.b.use_var(view.ptr);
        let off = self.b.ins().ishl_imm_u(i, 2);
        let at = self.b.ins().iadd(p, off);
        let scratch = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
        let at = self.b.ins().select(c, at, scratch);
        let s = self.single_of(f, value);
        self.b.ins().store(MemFlagsData::trusted(), s, at, 0);
        self.b.ins().brif(c, join, &[], words, &[]);
        self.b.switch_to_block(words);
        let (fast, slow, wjoin) = self.in_view_as(f, array, i, false, true);
        self.b.switch_to_block(fast);
        let at = self.element(array, i);
        self.b.ins().store(MemFlagsData::trusted(), v, at, 0);
        self.b.ins().jump(wjoin, &[]);
        self.b.switch_to_block(slow);
        self.store_helper(a, i, v);
        // Any word may move `f32` storage to words.
        self.drop_singles_views();
        self.b.ins().jump(wjoin, &[]);
        self.b.switch_to_block(wjoin);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        let v = self.get(f, value);
        self.set(f, dest, v);
    }

    /// `array[i]` through the runtime's helper (`coil_native_index`); in a
    /// loop through [`define_quiet_helpers`]' wrapper, which clobbers no
    /// register.
    fn index_helper(&mut self, a: cranelift_codegen::ir::Value, i: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let cx = self.cx();
        if !self.in_loop {
            let call = self.call_checked(self.index, &[cx, a, i]);
            return self.b.inst_results(call)[0];
        }
        let out = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
        self.b.ins().call(self.quiet_index, &[cx, a, i, out]);
        self.bail_on_helper();
        self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 0)
    }

    /// `array[i] = v` through the runtime's helper
    /// (`coil_native_store_index`), in a loop as [`Self::index_helper`].
    fn store_helper(&mut self, a: cranelift_codegen::ir::Value, i: cranelift_codegen::ir::Value, v: cranelift_codegen::ir::Value) {
        let cx = self.cx();
        let f = if self.in_loop { self.quiet_store_index } else { self.store_index };
        self.call_checked(f, &[cx, a, i, v]);
    }

    /// After a helper stored into an array: an `f32` array's storage may
    /// have moved to words (a word that is not a single), so each singles
    /// view is taken again at its next access.
    fn drop_singles_views(&mut self) {
        let views: Vec<_> = self.views.values().copied().collect();
        if views.is_empty() {
            return;
        }
        let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
        let zero = self.b.ins().iconst(types::I64, 0);
        for v in views {
            let st = self.b.use_var(v.ok);
            let singles = self.b.ins().icmp_imm_s(IntCC::Equal, st, VIEW_SINGLES as i64);
            let st = self.b.ins().select(singles, unknown, st);
            self.b.def_var(v.ok, st);
            // Only a singles view has a singles length.
            self.b.def_var(v.singles, zero);
        }
    }

    /// Branch on whether element `i` of `array` is in its singles view
    /// ([`VIEW_SINGLES`]): `(in view, otherwise)`, with the
    /// single's address as the first block's parameter.
    fn in_singles_view(&mut self, array: ValueId, i: cranelift_codegen::ir::Value) -> (Block, Block) {
        let v = self.views[&array];
        let c = self.singles_has(array, i);
        let (fast, slow) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(fast, types::I64);
        let p = self.b.use_var(v.ptr);
        let off = self.b.ins().ishl_imm_u(i, 2);
        let at = self.b.ins().iadd(p, off);
        self.b.ins().brif(c, fast, &[at.into()], slow, &[]);
        (fast, slow)
    }

    /// Whether element `i` of `array` is in its singles view: below its
    /// singles length, which is `0` unless its storage is `f32`.
    fn singles_has(&mut self, array: ValueId, i: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        if self.guarded_now == Some(array) {
            return self.b.ins().iconst(types::I8, 1);
        }
        let n = self.b.use_var(self.views[&array].singles);
        self.b.ins().icmp(IntCC::UnsignedLessThan, i, n)
    }

    /// Branch on whether byte `i` of `array` is in its byte view
    /// ([`VIEW_BYTES`]): `(in view, otherwise)`.
    fn in_byte_view(&mut self, array: ValueId, i: cranelift_codegen::ir::Value) -> (Block, Block) {
        let n = self.b.use_var(self.views[&array].bytes);
        let c = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
        let (fast, slow) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(c, fast, &[], slow, &[]);
        (fast, slow)
    }

    /// Fill `v`'s lane view right after `v` is defined, when the body
    /// reads or writes its elements in place ([`Self::view_of`]).
    fn lane_view_of(&mut self, f: &MirFunc, v: ValueId) {
        let Some(&(ok, ptr, len)) = self.lane_views.get(&v) else {
            return;
        };
        let a = self.get(f, v);
        let a = self.coerce(a, types::I64);
        let store = self.b.ins().iconst(types::I64, i64::from(self.stored.contains(&v)));
        let k = self.b.ins().iconst(types::I64, i64::from(self.lane_words.get(&v).copied().unwrap_or(2)));
        let out = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
        let call = self.b.ins().call(self.lane_view, &[a, store, k, out]);
        let r = self.b.inst_results(call)[0];
        let p = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 0);
        let n = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 8);
        // 1: in lanes; 2: one word per element.
        let two = self.b.ins().iconst(types::I64, 2);
        let state = self.b.ins().isub(two, r);
        self.b.def_var(ok, state);
        self.b.def_var(ptr, p);
        self.b.def_var(len, n);
    }

    /// Branch on whether element `i` of lane array `array` is in its lane
    /// view: `(in view, otherwise)`; with no lane view, always otherwise.
    /// A view not known (dropped after a call or a push) is filled first.
    fn in_lane_view(&mut self, f: &MirFunc, array: ValueId, i: cranelift_codegen::ir::Value) -> (Block, Block) {
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        match self.lane_views.get(&array).copied() {
            Some((ok, _, len)) => {
                let (fill, have) = (self.b.create_block(), self.b.create_block());
                let state = self.b.use_var(ok);
                self.b.ins().brif(state, have, &[], fill, &[]);
                self.b.set_cold_block(fill);
                self.b.switch_to_block(fill);
                self.lane_view_of(f, array);
                self.b.ins().jump(have, &[]);
                self.b.switch_to_block(have);
                let ok = self.b.use_var(ok);
                let len = self.b.use_var(len);
                let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
                let has = self.b.ins().icmp_imm_s(IntCC::Equal, ok, 1);
                let c = self.b.ins().band(inb, has);
                self.b.ins().brif(c, fast, &[], slow, &[]);
            }
            None => {
                self.b.ins().jump(slow, &[]);
            }
        }
        (fast, slow)
    }

    /// Address of element `i`'s first word in `array`'s lane view (two
    /// words per element, or a wide element's three or four).
    fn lane_element(&mut self, array: ValueId, i: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let (_, ptr, _) = self.lane_views[&array];
        let p = self.b.use_var(ptr);
        let off = match self.lane_words.get(&array).copied().unwrap_or(2) {
            2 => self.b.ins().ishl_imm_u(i, 4),
            4 => self.b.ins().ishl_imm_u(i, 5),
            k => self.b.ins().imul_imm_s(i, 8 * i64::from(k)),
        };
        self.b.ins().iadd(p, off)
    }

    /// `words` written to the stack buffer for a wide lane helper; its
    /// address.
    fn lane_buffer(&mut self, words: &[cranelift_codegen::ir::Value]) -> cranelift_codegen::ir::Value {
        for (n, &w) in words.iter().enumerate() {
            self.b.ins().stack_store(types::I64, w, self.view_slot, 8 * n as i32);
        }
        self.b.ins().stack_addr(types::I64, self.view_slot, 0)
    }

    /// The string object `s`'s length, read in place
    /// (`StringSlots`), as `coil_native_len` does: each
    /// variant's length loaded from inside the object and chosen by its
    /// content's tag, no branch.
    fn inline_str_len(&mut self, s: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let sl = STRING_SLOTS;
        let t = MemFlagsData::trusted();
        let tag = self.b.ins().uload8(types::I64, t, s, sl.data_tag_at as i32);
        let in_len = self.b.ins().uload8(types::I64, t, s, sl.inline_len_at as i32);
        let own_len = self.b.ins().load(types::I64, t, s, sl.owned_len_at as i32);
        let sh_len = self.b.ins().uload32(t, s, sl.shared_len_at as i32);
        let is_inline = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(sl.inline_tag));
        let is_owned = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(sl.owned_tag));
        let n = self.b.ins().select(is_owned, own_len, sh_len);
        self.b.ins().select(is_inline, in_len, n)
    }

    /// `(pointer, length)` of the string object `s`'s bytes, read in place,
    /// as `coil_native_str_view` does ([`Self::inline_str_len`]).
    fn inline_str_view(&mut self, s: cranelift_codegen::ir::Value) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let sl = STRING_SLOTS;
        let t = MemFlagsData::trusted();
        let tag = self.b.ins().uload8(types::I64, t, s, sl.data_tag_at as i32);
        let in_len = self.b.ins().uload8(types::I64, t, s, sl.inline_len_at as i32);
        let own_ptr = self.b.ins().load(types::I64, t, s, sl.owned_ptr_at as i32);
        let own_len = self.b.ins().load(types::I64, t, s, sl.owned_len_at as i32);
        let buf = self.b.ins().load(types::I64, t, s, sl.shared_buf_at as i32);
        let start = self.b.ins().load(types::I64, t, s, sl.shared_start_at as i32);
        let sh_len = self.b.ins().uload32(t, s, sl.shared_len_at as i32);
        let sh_ptr = self.b.ins().iadd(buf, start);
        let sh_ptr = self.b.ins().iadd_imm_s(sh_ptr, i64::from(sl.shared_bytes_at));
        let in_ptr = self.b.ins().iadd_imm_s(s, i64::from(sl.inline_bytes_at));
        let is_inline = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(sl.inline_tag));
        let is_owned = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(sl.owned_tag));
        let p = self.b.ins().select(is_owned, own_ptr, sh_ptr);
        let n = self.b.ins().select(is_owned, own_len, sh_len);
        let p = self.b.ins().select(is_inline, in_ptr, p);
        let n = self.b.ins().select(is_inline, in_len, n);
        (p, n)
    }

    /// Whether the string objects `a` and `b` (a string-keyed map's key
    /// and a probe key) hold equal strings, as `coil_native_map_str_eq`
    /// answers. Two inline strings (a map's short keys) compare their 32
    /// content bytes as four words in place: tag, length and bytes, the
    /// bytes past the length being zero (`StrData::Inline`). Anything else
    /// (a longer string, a debug or rc-check runtime) calls the helper.
    fn str_eq(&mut self, a: cranelift_codegen::ir::Value, b: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        self.inline_str_eq(a, b, false, |this| {
            let call = this.b.ins().call(this.map_str_eq, &[a, b]);
            this.b.inst_results(call)[0]
        })
    }

    /// Whether `a` and `b` hold equal strings: two inline strings compare
    /// their 32 content bytes as four words in place (see [`Self::str_eq`]);
    /// anything else takes `slow`. With `check_kinds`, the same word, or
    /// a word that is no string object (`0`, a boxed string), is decided
    /// first: the same word is equal, the other goes to `slow`.
    fn inline_str_eq(
        &mut self,
        a: cranelift_codegen::ir::Value,
        b: cranelift_codegen::ir::Value,
        check_kinds: bool,
        slow: impl FnOnce(&mut Self) -> cranelift_codegen::ir::Value,
    ) -> cranelift_codegen::ir::Value {
        let sl = STRING_SLOTS;
        let packed = sl.inline_len_at == sl.data_tag_at + 1 && sl.inline_bytes_at == sl.data_tag_at + 2;
        if !packed || cfg!(target_endian = "big") {
            return slow(self);
        }
        let t = MemFlagsData::trusted();
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I64);
        let (call_b, words_b, tags_b) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(call_b);
        if check_kinds {
            let one = self.b.ins().iconst(types::I64, 1);
            let (diff_b, kinds_b) = (self.b.create_block(), self.b.create_block());
            let same = self.b.ins().icmp(IntCC::Equal, a, b);
            self.b.ins().brif(same, join, &[one.into()], diff_b, &[]);
            self.b.switch_to_block(diff_b);
            let za = self.b.ins().icmp_imm_s(IntCC::Equal, a, 0);
            let zb = self.b.ins().icmp_imm_s(IntCC::Equal, b, 0);
            let tagged = self.b.ins().bor(a, b);
            let tagged = self.b.ins().band_imm_u(tagged, 7);
            let tagged = self.b.ins().icmp_imm_s(IntCC::NotEqual, tagged, 0);
            let odd = self.b.ins().bor(za, zb);
            let odd = self.b.ins().bor(odd, tagged);
            self.b.ins().brif(odd, call_b, &[], kinds_b, &[]);
            self.b.switch_to_block(kinds_b);
            let ka = self.b.ins().uload8(types::I64, t, a, sl.kind_at as i32);
            let kb = self.b.ins().uload8(types::I64, t, b, sl.kind_at as i32);
            let is_a = self.b.ins().icmp_imm_s(IntCC::Equal, ka, i64::from(sl.kind));
            let is_b = self.b.ins().icmp_imm_s(IntCC::Equal, kb, i64::from(sl.kind));
            let both = self.b.ins().band(is_a, is_b);
            self.b.ins().brif(both, tags_b, &[], call_b, &[]);
        } else {
            self.b.ins().jump(tags_b, &[]);
        }
        self.b.switch_to_block(tags_b);
        let at = sl.data_tag_at as i32;
        let a0 = self.b.ins().load(types::I64, t, a, at);
        let b0 = self.b.ins().load(types::I64, t, b, at);
        let ta = self.b.ins().band_imm_u(a0, 0xFF);
        let tb = self.b.ins().band_imm_u(b0, 0xFF);
        let ia = self.b.ins().icmp_imm_s(IntCC::Equal, ta, i64::from(sl.inline_tag));
        let ib = self.b.ins().icmp_imm_s(IntCC::Equal, tb, i64::from(sl.inline_tag));
        let inline = self.b.ins().band(ia, ib);
        self.b.ins().brif(inline, words_b, &[], call_b, &[]);
        self.b.switch_to_block(words_b);
        let mut diff = self.b.ins().bxor(a0, b0);
        for k in 1..4 {
            let wa = self.b.ins().load(types::I64, t, a, at + 8 * k);
            let wb = self.b.ins().load(types::I64, t, b, at + 8 * k);
            let d = self.b.ins().bxor(wa, wb);
            diff = self.b.ins().bor(diff, d);
        }
        let same = self.b.ins().icmp_imm_s(IntCC::Equal, diff, 0);
        let same = self.b.ins().uextend(types::I64, same);
        self.b.ins().jump(join, &[same.into()]);
        self.b.switch_to_block(call_b);
        let r = slow(self);
        self.b.ins().jump(join, &[r.into()]);
        self.b.switch_to_block(join);
        self.b.block_params(join)[0]
    }

    /// `(pointer, length)` of string `s`'s bytes from its view, filled
    /// first when it is not known (length 0: not a string object itself).
    fn str_bytes(&mut self, f: &MirFunc, s: ValueId) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let (known, ptr, len) = self.str_views[&s];
        let (fetch, have) = (self.b.create_block(), self.b.create_block());
        let k = self.b.use_var(known);
        self.b.ins().brif(k, have, &[], fetch, &[]);
        self.b.set_cold_block(fetch);
        self.b.switch_to_block(fetch);
        let sw = self.get(f, s);
        let sw = self.coerce(sw, types::I64);
        // An array (a scan's byte array) is no string: known, no bytes,
        // without the call.
        let l = ARRAY_SLOTS;
        let (kind_b, call_b) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(kind_b);
        self.b.set_cold_block(call_b);
        self.b.ins().brif(sw, kind_b, &[], call_b, &[]);
        self.b.switch_to_block(kind_b);
        let kd = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), sw, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, kd, i64::from(l.kind));
        let not_str = self.b.create_block();
        self.b.set_cold_block(not_str);
        self.b.ins().brif(is, not_str, &[], call_b, &[]);
        self.b.switch_to_block(not_str);
        let (one, zero) = (self.b.ins().iconst(types::I64, 1), self.b.ins().iconst(types::I64, 0));
        self.b.def_var(known, one);
        self.b.def_var(ptr, zero);
        self.b.def_var(len, zero);
        self.b.ins().jump(have, &[]);
        self.b.switch_to_block(call_b);
        // A string object: its bytes in place, no call.
        let sl = STRING_SLOTS;
        let (str_b, helper_b) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(str_b);
        self.b.set_cold_block(helper_b);
        let k = self.b.ins().iconst(types::I64, 0);
        let nonzero = self.b.ins().icmp(IntCC::NotEqual, sw, k);
        let kd_b = self.b.create_block();
        self.b.set_cold_block(kd_b);
        self.b.ins().brif(nonzero, kd_b, &[], helper_b, &[]);
        self.b.switch_to_block(kd_b);
        let kd = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), sw, sl.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, kd, i64::from(sl.kind));
        self.b.ins().brif(is, str_b, &[], helper_b, &[]);
        self.b.switch_to_block(str_b);
        let (p, n) = self.inline_str_view(sw);
        let one = self.b.ins().iconst(types::I64, 1);
        self.b.def_var(known, one);
        self.b.def_var(ptr, p);
        self.b.def_var(len, n);
        self.b.ins().jump(have, &[]);
        self.b.switch_to_block(helper_b);
        let out = self.b.ins().stack_addr(types::I64, self.view_slot, 0);
        let call = self.b.ins().call(self.str_view, &[sw, out]);
        let r = self.b.inst_results(call)[0];
        let p = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 0);
        let n = self.b.ins().stack_load(types::I64, types::I64, self.view_slot, 8);
        self.b.def_var(known, r);
        self.b.def_var(ptr, p);
        self.b.def_var(len, n);
        self.b.ins().jump(have, &[]);
        self.b.switch_to_block(have);
        (self.b.use_var(ptr), self.b.use_var(len))
    }

    /// A forward `ByteScan` over strings and byte arrays: test 16 lanes at a
    /// time in place for up to one kernel's width
    /// ([`common::simd::BYTE_LANES`]), so a scan whose next hit is near ends
    /// without entering the lane kernel. Past that width, or where a scalar
    /// is no byte or a stream is neither, the kernel goes on from the lane
    /// reached. Where 16 lanes would leave the bound or a stream, the scan
    /// stops at the lane reached: fewer than 16 iterations are left to the
    /// loop, cheaper than a kernel call. Stopping at a lane the kernel would
    /// pass is never wrong: the loop after the scan runs it. `None`: not
    /// such a scan (nothing emitted).
    fn scan_in_place(&mut self, f: &MirFunc, inst: &MirInst) -> Option<cranelift_codegen::ir::Value> {
        const WIDE: i64 = 16;
        let MirInst::ByteScan { from, bound, inclusive, backward: false, streams, scalars, expr, .. } = inst else {
            return None;
        };
        if streams.is_empty() || !streams.iter().all(|(s, _)| self.str_views.contains_key(s)) || !lane_expr_fits(expr, streams.len(), scalars.len()) {
            return None;
        }
        let mut bytes = Vec::with_capacity(streams.len());
        let mut kinds = Vec::with_capacity(streams.len());
        for &(st, off) in streams {
            let (p, n, known) = self.stream_bytes(f, st);
            let o = self.get(f, off);
            let o = self.coerce(o, types::I64);
            bytes.push((p, n, o));
            kinds.push(known);
        }
        let scal: Vec<_> = scalars
            .iter()
            .map(|&v| {
                let x = self.get(f, v);
                self.coerce(x, types::I64)
            })
            .collect();
        let from = self.get(f, *from);
        let from = self.coerce(from, types::I64);
        let bound = self.get(f, *bound);
        let bound = self.coerce(bound, types::I64);
        let (head, test, found, step, kern, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        for blk in [head, found] {
            self.b.append_block_param(blk, types::I64);
        }
        // The lane mask: bit `k` is lane `p + k`.
        self.b.append_block_param(found, types::I64);
        self.b.append_block_param(step, types::I64);
        self.b.append_block_param(step, types::I64);
        self.b.append_block_param(kern, types::I64);
        self.b.append_block_param(done, types::I64);
        // Lane compares are on bytes: a scalar outside `0..=255` leaves it to the kernel.
        // So does a stream that is neither a string nor a byte array.
        let mut bytes_ok = self.b.ins().iconst(types::I8, 1);
        for &x in &scal {
            let ok = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, x, 255);
            bytes_ok = self.b.ins().band(bytes_ok, ok);
        }
        for &k in &kinds {
            let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, k, 0);
            bytes_ok = self.b.ins().band(bytes_ok, ok);
        }
        // The scan runs here to its end: the kernel costs a runtime call
        // and a lane frame (about 600 instructions) before its first byte,
        // and at 64 bytes a trip this loop is as fast as it past that.
        // A scan starts on one group of 16 lanes, which is where a short
        // one (a field, a word) ends, and takes the 64-byte trip from its
        // first miss.
        let (quad, one16) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(one16, types::I64);
        // `qend` (below) not found yet.
        self.b.append_block_param(one16, types::I64);
        let unknown = self.b.ins().iconst(types::I64, i64::MAX);
        let cc = if *inclusive { IntCC::SignedLessThanOrEqual } else { IntCC::SignedLessThan };
        let bases: Vec<_> = bytes.iter().map(|&(ptr, _, o)| self.b.ins().iadd(ptr, o)).collect();
        self.b.ins().brif(bytes_ok, one16, &[from.into(), unknown.into()], kern, &[from.into()]);
        // setup(p), on a scan's first miss: one past the last `p` that has
        // four groups of 16 lanes before the bound and in every stream,
        // found once, so the 64-byte trip tests only that. A stream that
        // starts before its bytes (`p + o < 0`) never takes it; an
        // overflow anywhere leaves `i64::MIN`, past every `p`.
        let setup = self.b.create_block();
        self.b.append_block_param(setup, types::I64);
        self.b.append_block_param(head, types::I64);
        self.b.switch_to_block(setup);
        let p = self.b.block_params(setup)[0];
        let never = self.b.ins().iconst(types::I64, i64::MIN);
        let room = self.b.ins().iconst(types::I64, if *inclusive { 4 * WIDE - 1 } else { 4 * WIDE });
        let (lim, of) = self.b.ins().ssub_overflow(bound, room);
        let mut qlimit = self.b.ins().select(of, never, lim);
        let quad_room = self.b.ins().iconst(types::I64, 4 * WIDE);
        for &(_, n, o) in &bytes {
            let (left, of1) = self.b.ins().ssub_overflow(n, o);
            let (lim, of2) = self.b.ins().ssub_overflow(left, quad_room);
            let (start, of3) = self.b.ins().sadd_overflow(p, o);
            let before = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, start, 0);
            let bad = self.b.ins().bor(of1, of2);
            let bad = self.b.ins().bor(bad, of3);
            let bad = self.b.ins().bor(bad, before);
            let lim = self.b.ins().select(bad, never, lim);
            qlimit = self.b.ins().smin(qlimit, lim);
        }
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, qlimit, i64::MIN);
        let next = self.b.ins().iadd_imm_s(qlimit, 1);
        let qend = self.b.ins().select(none, never, next);
        self.b.ins().jump(head, &[p.into(), qend.into()]);
        self.b.switch_to_block(head);
        let (p, qend) = (self.b.block_params(head)[0], self.b.block_params(head)[1]);
        // Four groups of 16 lanes a trip while they all fit, one branch on
        // the or of their masks: a long scan runs at the kernel's stride.
        let fits4 = self.b.ins().icmp(IntCC::SignedLessThan, p, qend);
        self.b.ins().brif(fits4, quad, &[], one16, &[p.into(), qend.into()]);
        self.b.switch_to_block(quad);
        let mut groups: Vec<Vec<cranelift_codegen::ir::Value>> = (0..4).map(|_| Vec::with_capacity(bytes.len())).collect();
        for &base in &bases {
            let a = self.b.ins().iadd(base, p);
            for (g, lanes) in groups.iter_mut().enumerate() {
                lanes.push(self.b.ins().load(types::I8X16, MemFlagsData::new().with_notrap(), a, (g as i64 * WIDE) as i32));
            }
        }
        let masks: Vec<_> = groups.iter().map(|lanes| self.lane_test(expr, lanes, &scal)).collect();
        let any = masks[1..].iter().fold(masks[0], |m, &x| self.b.ins().bor(m, x));
        let any = self.b.ins().vhigh_bits(types::I32, any);
        let (hit4, step4) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(any, hit4, &[], step4, &[]);
        self.b.switch_to_block(hit4);
        let mut bits = self.b.ins().iconst(types::I64, 0);
        for (g, &m) in masks.iter().enumerate() {
            let b = self.b.ins().vhigh_bits(types::I64, m);
            let b = if g == 0 { b } else { self.b.ins().ishl_imm_u(b, g as i64 * WIDE) };
            bits = self.b.ins().bor(bits, b);
        }
        self.b.ins().jump(found, &[p.into(), bits.into()]);
        self.b.switch_to_block(step4);
        let next = self.b.ins().iadd_imm_s(p, 4 * WIDE);
        self.b.ins().jump(head, &[next.into(), qend.into()]);
        self.b.switch_to_block(one16);
        let (p, qend) = (self.b.block_params(one16)[0], self.b.block_params(one16)[1]);
        // The last of the 16 lanes against the bound; past `MAX` it is
        // past any bound (#2522).
        let wide = self.b.ins().iconst(types::I64, WIDE - 1);
        let (last, past) = self.b.ins().sadd_overflow(p, wide);
        let below = self.b.ins().icmp(cc, last, bound);
        let fits = self.b.ins().bxor_imm_u(past, 1);
        let inb = self.b.ins().band(below, fits);
        let tail = self.b.create_block();
        self.b.append_block_param(tail, types::I64);
        let to_tail = if *inclusive { done } else { tail };
        self.b.ins().brif(inb, test, &[], to_tail, &[p.into()]);
        self.b.switch_to_block(test);
        let bits = self.lanes_at(expr, &bytes, &scal, p, done);
        let wbits = self.b.ins().uextend(types::I64, bits);
        self.b.ins().brif(bits, found, &[p.into(), wbits.into()], step, &[p.into(), qend.into()]);
        // tail(q): fewer than 16 lanes left to the bound. Test them one at a
        // time here, so a short scan (a field's few bytes) ends at its hit
        // or at the bound rather than taking one lane per trip through the
        // loop and coming back here. A stream that ends first stops it.
        self.b.switch_to_block(tail);
        let q = self.b.block_params(tail)[0];
        let inside = self.b.ins().icmp(IntCC::SignedLessThan, q, bound);
        let lane = self.b.create_block();
        self.b.ins().brif(inside, lane, &[], done, &[q.into()]);
        self.b.switch_to_block(lane);
        let mut one = Vec::with_capacity(bytes.len());
        for &(ptr, n, o) in &bytes {
            let at = self.b.ins().iadd(q, o);
            let ok = self.b.ins().icmp(IntCC::UnsignedLessThan, at, n);
            let read = self.b.create_block();
            self.b.ins().brif(ok, read, &[], done, &[q.into()]);
            self.b.switch_to_block(read);
            let a = self.b.ins().iadd(ptr, at);
            let x = self.b.ins().load(types::I8, MemFlagsData::new().with_notrap(), a, 0);
            one.push(self.b.ins().splat(types::I8X16, x));
        }
        let mask = self.lane_test(expr, &one, &scal);
        let bits = self.b.ins().vhigh_bits(types::I32, mask);
        let hit = self.b.ins().band_imm_u(bits, 1);
        let next = self.b.ins().iadd_imm_s(q, 1);
        self.b.ins().brif(hit, done, &[q.into()], tail, &[next.into()]);
        self.b.switch_to_block(found);
        let (p, bits) = (self.b.block_params(found)[0], self.b.block_params(found)[1]);
        let k = self.b.ins().ctz(bits);
        let at = self.b.ins().iadd(p, k);
        self.b.ins().jump(done, &[at.into()]);
        self.b.switch_to_block(step);
        let (p, qend) = (self.b.block_params(step)[0], self.b.block_params(step)[1]);
        let next = self.b.ins().iadd_imm_s(p, WIDE);
        let known = self.b.ins().icmp_imm_s(IntCC::NotEqual, qend, i64::MAX);
        self.b.ins().brif(known, head, &[next.into(), qend.into()], setup, &[next.into()]);
        self.b.set_cold_block(kern);
        self.b.switch_to_block(kern);
        let at = self.b.block_params(kern)[0];
        let (w, _) = self.vector_lanes_at(f, inst, Some(at));
        self.b.ins().jump(done, &[w.into()]);
        self.b.switch_to_block(done);
        Some(self.b.block_params(done)[0])
    }

    /// The lane mask (`vhigh_bits`) of scan predicate `expr` on the 16
    /// lanes from `p`, each stream's bytes loaded in place; a stream that
    /// does not hold them goes to `done` with `p`.
    fn lanes_at(
        &mut self,
        expr: &compiler::native_mir::LaneExpr,
        bytes: &[(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)],
        scal: &[cranelift_codegen::ir::Value],
        p: cranelift_codegen::ir::Value,
        done: Block,
    ) -> cranelift_codegen::ir::Value {
        const WIDE: i64 = 16;
        let mut lanes = Vec::with_capacity(bytes.len());
        for &(ptr, n, o) in bytes {
            let at = self.b.ins().iadd(p, o);
            let end = self.b.ins().iadd_imm_s(at, WIDE);
            let lo = self.b.ins().icmp(IntCC::UnsignedLessThan, at, n);
            let hi = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, n);
            let ok = self.b.ins().band(lo, hi);
            let read = self.b.create_block();
            self.b.ins().brif(ok, read, &[], done, &[p.into()]);
            self.b.switch_to_block(read);
            let a = self.b.ins().iadd(ptr, at);
            lanes.push(self.b.ins().load(types::I8X16, MemFlagsData::new().with_notrap(), a, 0));
        }
        let mask = self.lane_test(expr, &lanes, scal);
        self.b.ins().vhigh_bits(types::I32, mask)
    }

    /// `(pointer, length)` of the bytes of scan stream `s`: a string's from
    /// its view, else a byte array's packed storage, read at this scan (a
    /// byte array may change between scans), and whether it is either (the
    /// lane kernel reads anything else).
    fn stream_bytes(&mut self, f: &MirFunc, s: ValueId) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let (p, n) = self.str_bytes(f, s);
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let (arr, kind_b, tag_b, bytes_b, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        for _ in 0..3 {
            self.b.append_block_param(join, types::I64);
        }
        let (zero, one) = (self.b.ins().iconst(types::I64, 0), self.b.ins().iconst(types::I64, 1));
        let neither = [zero.into(), zero.into(), zero.into()];
        // A string with bytes. An empty one, or not a string, takes the array test.
        self.b.ins().brif(n, join, &[p.into(), n.into(), one.into()], arr, &[]);
        self.b.switch_to_block(arr);
        let a = self.get(f, s);
        let a = self.coerce(a, types::I64);
        self.b.ins().brif(a, kind_b, &[], join, &neither);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        self.b.ins().brif(is, tag_b, &[], join, &neither);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
        self.b.ins().brif(is, bytes_b, &[], join, &neither);
        self.b.switch_to_block(bytes_b);
        let bp = self.b.ins().load(types::I64, t, a, l.bytes_ptr_at as i32);
        let bn = self.b.ins().load(types::I64, t, a, l.bytes_len_at as i32);
        self.b.ins().jump(join, &[bp.into(), bn.into(), one.into()]);
        self.b.switch_to_block(join);
        let ps = self.b.block_params(join);
        (ps[0], ps[1], ps[2])
    }

    /// A scan predicate on 16 lanes of bytes (`lanes[k]`, stream `k`) and
    /// the scan's scalars (each in `0..=255`): a lane mask, all ones where
    /// the lane does something.
    fn lane_test(&mut self, e: &compiler::native_mir::LaneExpr, lanes: &[cranelift_codegen::ir::Value], scal: &[cranelift_codegen::ir::Value]) -> cranelift_codegen::ir::Value {
        use compiler::native_mir::{LaneExpr, LaneVal};
        match e {
            LaneExpr::Const(b) => {
                let x = self.b.ins().iconst(types::I8, if *b { -1 } else { 0 });
                self.b.ins().splat(types::I8X16, x)
            }
            LaneExpr::Cmp { op, lhs: LaneVal::Scalar(a), rhs: LaneVal::Scalar(c) } => {
                // The same in every lane.
                let t = self.b.ins().icmp(int_cc(*op), scal[usize::from(*a)], scal[usize::from(*c)]);
                let m = self.b.ins().ineg(t);
                self.b.ins().splat(types::I8X16, m)
            }
            LaneExpr::Cmp { op, lhs, rhs } => {
                // Bytes and byte scalars are `0..=255`: their `i64` order is the unsigned byte order.
                let mut val = |v: &LaneVal| match *v {
                    LaneVal::Stream(k) => lanes[usize::from(k)],
                    LaneVal::Scalar(k) => {
                        let x = self.b.ins().ireduce(types::I8, scal[usize::from(k)]);
                        self.b.ins().splat(types::I8X16, x)
                    }
                };
                let (a, c) = (val(lhs), val(rhs));
                let cc = match op {
                    MirCmpOp::Lt | MirCmpOp::ULt => IntCC::UnsignedLessThan,
                    MirCmpOp::Le | MirCmpOp::ULe => IntCC::UnsignedLessThanOrEqual,
                    MirCmpOp::Gt | MirCmpOp::UGt => IntCC::UnsignedGreaterThan,
                    MirCmpOp::Ge | MirCmpOp::UGe => IntCC::UnsignedGreaterThanOrEqual,
                    MirCmpOp::Eq => IntCC::Equal,
                    MirCmpOp::Ne => IntCC::NotEqual,
                };
                self.b.ins().icmp(cc, a, c)
            }
            LaneExpr::And(a, c) => {
                let (a, c) = (self.lane_test(a, lanes, scal), self.lane_test(c, lanes, scal));
                self.b.ins().band(a, c)
            }
            LaneExpr::Or(a, c) => {
                let (a, c) = (self.lane_test(a, lanes, scal), self.lane_test(c, lanes, scal));
                self.b.ins().bor(a, c)
            }
            LaneExpr::Not(a) => {
                let a = self.lane_test(a, lanes, scal);
                self.b.ins().bnot(a)
            }
        }
    }

    /// A host call through the runtime's dispatcher (`coil_native_host`),
    /// or straight to its routine ([`DIRECT_HOSTS`]): its result word. The second word of a pair result is left in the
    /// context for the caller to read.
    fn host_call(&mut self, f: &MirFunc, native_id: u16, layout: u8, args: &[ValueId]) -> cranelift_codegen::ir::Value {
        self.host_call_with_wait(f, native_id, layout, args, None)
    }

    fn host_call_with_wait(&mut self, f: &MirFunc, native_id: u16, layout: u8, args: &[ValueId],
        wait: Option<WaitRecord>) -> cranelift_codegen::ir::Value {
        if !self.plan.rt_funcs.is_empty() {
            self.plan.rt_host_calls.borrow_mut().entry(native_id).or_insert_with(|| f.name.clone());
        }
        // `gc_collect` collects, and a host call through the runtime may:
        // this frame's words are roots.
        let collect = common::host_enters_runtime(u64::from(native_id));
        let roots = if collect { self.epoch_mark() } else { None };
        let prev = if collect { Some(self.push_record(wait)) } else { None };
        let cx = self.cx();
        let call = match self.host_direct.get(&native_id).copied() {
            // Its routine, the words in registers (#3722).
            Some((direct, leading)) => {
                let mut words = Vec::with_capacity(args.len() + 2);
                if leading != Leading::Nothing {
                    words.push(cx);
                }
                if leading == Leading::CtxHow {
                    words.push(self.b.ins().iconst(types::I64, i64::from(layout)));
                }
                for &v in args {
                    let x = self.get(f, v);
                    words.push(self.coerce(x, types::I64));
                }
                self.b.ins().call(direct, &words)
            }
            None => {
                let fp = self.b.ins().iconst(types::I64, i64::from(native_id));
                let lay = self.b.ins().iconst(types::I64, i64::from(layout));
                let p = self.words_slot(f, args);
                let n = self.b.ins().iconst(types::I64, args.len() as i64);
                let host = self.host_families.get(&native_id).copied().unwrap_or(self.host);
                self.b.ins().call(host, &[cx, fp, lay, p, n])
            }
        };
        let w = self.b.inst_results(call)[0];
        if let Some(prev) = prev {
            self.pop_call(prev);
        }
        self.epoch_check(roots);
        self.bail_on_helper();
        w
    }

    /// The lane views of storage `ptr` are taken again at their next access.
    fn drop_lane_views_at(&mut self, ptr: cranelift_codegen::ir::Value) {
        let lanes: Vec<_> = self.lane_views.values().map(|v| (v.0, v.1)).collect();
        for (ok, vp) in lanes {
            let p = self.b.use_var(vp);
            let st = self.b.use_var(ok);
            let same = self.b.ins().icmp(IntCC::Equal, p, ptr);
            let zero = self.b.ins().iconst(types::I64, 0);
            let st = self.b.ins().select(same, zero, st);
            self.b.def_var(ok, st);
        }
    }

    /// The views after storage `ptr` (of view state `state`) of `array`
    /// lost its last element: this array's has the new length `n` in hand,
    /// and another name of the storage takes its view again.
    fn popped_view(&mut self, array: ValueId, ptr: cranelift_codegen::ir::Value, state: i64, n: cranelift_codegen::ir::Value) {
        let bytes = state == VIEW_BYTES as i64;
        let others: Vec<_> = self.views.iter().filter(|(id, _)| **id != array && self.may_read_here(**id)).map(|(_, v)| *v).collect();
        for v in others {
            let p = self.b.use_var(v.ptr);
            let same = self.b.ins().icmp(IntCC::Equal, p, ptr);
            self.drop_view_if(v, if bytes { v.bytes } else { v.words }, same);
        }
        if !bytes {
            self.drop_lane_views_at(ptr);
        }
        if let Some(&v) = self.views.get(&array) {
            let st = self.b.ins().iconst(types::I64, state);
            let zero = self.b.ins().iconst(types::I64, 0);
            self.b.def_var(v.ok, st);
            self.b.def_var(v.ptr, ptr);
            self.b.def_var(v.words, if bytes { zero } else { n });
            self.b.def_var(v.bytes, if bytes { n } else { zero });
            self.b.def_var(v.singles, zero);
        }
    }

    /// `vec_drain(a, i, i + 1)` when `i` is the last element: the length
    /// goes down by one in place, and an element the array owns loses it.
    /// Handles word storage, packed bytes and lanes that hold no
    /// references. The current block is then the one for the host call; the
    /// returned block follows both, the call's result set in each.
    fn pop_in_place(&mut self, f: &MirFunc, args: &[ValueId]) -> Block {
        use common::memory_layout as r;
        let at = |v: i64| layout_value(v) as i32;
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let array = args[0];
        let a = self.get(f, array);
        let i = self.get(f, args[1]);
        let i = self.coerce(i, types::I64);
        let n = self.get(f, args[2]);
        let n = self.coerce(n, types::I64);
        let (kind_b, tag_b, words_b, last_b, other_b, bytes_b, bytes_last) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let (lanes_b, lanes_last, scalar_b, words_done, slow, join) =
            (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        // A negative `i` is no element: the length is never below 1 here.
        self.b.ins().brif(a, kind_b, &[], slow, &[]);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        let some = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, n, 0);
        let is = self.b.ins().band(is, some);
        self.b.ins().brif(is, tag_b, &[], slow, &[]);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        self.b.ins().brif(is, words_b, &[], other_b, &[]);

        self.b.switch_to_block(words_b);
        let len = self.b.ins().load(types::I64, t, a, l.len_at as i32);
        let is = self.b.ins().icmp(IntCC::Equal, len, n);
        self.b.ins().brif(is, last_b, &[], slow, &[]);
        self.b.switch_to_block(last_b);
        let ptr = self.b.ins().load(types::I64, t, a, l.ptr_at as i32);
        // What the element was, when the array owned it (`owns_elements`).
        let refs = self.b.ins().uload8(types::I64, t, a, l.refs_at as i32);
        let ek = self.b.ins().uload8(types::I64, t, a, at(r::ARRAY_ELEM_KIND_AT));
        let named = self.b.ins().icmp_imm_s(IntCC::NotEqual, ek, i64::from(common::WORD_SCALAR));
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, refs, 0);
        let owns = self.b.ins().band(named, some);
        let counted = f.blocks.iter().flat_map(|b| &b.insts).any(
            |x| matches!(x, MirInst::Index { dest, array: from, index, .. } if *from == array && *index == args[1] && counted_inline(ty_of(f, *dest))),
        );
        let owned_b = if counted { self.b.create_block() } else { slow };
        self.b.ins().brif(owns, owned_b, &[], scalar_b, &[]);
        self.b.switch_to_block(scalar_b);
        self.b.ins().store(t, i, a, l.len_at as i32);
        self.b.ins().jump(words_done, &[]);
        if counted {
            self.b.switch_to_block(owned_b);
            let off = self.b.ins().ishl_imm_u(i, 3);
            let at = self.b.ins().iadd(ptr, off);
            let was = self.b.ins().load(types::I64, t, at, 0);
            // Out of the array first: a `drop` its release runs may look.
            self.b.ins().store(t, i, a, l.len_at as i32);
            self.emit_hook(RELEASE, was);
            self.b.ins().jump(words_done, &[]);
        }
        self.b.switch_to_block(words_done);
        self.popped_view(array, ptr, VIEW_PLAIN as i64, i);
        self.b.ins().jump(join, &[]);

        self.b.switch_to_block(other_b);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
        self.b.ins().brif(is, bytes_b, &[], lanes_b, &[]);
        self.b.switch_to_block(bytes_b);
        let len = self.b.ins().load(types::I64, t, a, l.bytes_len_at as i32);
        let is = self.b.ins().icmp(IntCC::Equal, len, n);
        self.b.ins().brif(is, bytes_last, &[], slow, &[]);
        self.b.switch_to_block(bytes_last);
        let ptr = self.b.ins().load(types::I64, t, a, l.bytes_ptr_at as i32);
        self.b.ins().store(t, i, a, l.bytes_len_at as i32);
        self.popped_view(array, ptr, VIEW_BYTES as i64, i);
        self.b.ins().jump(join, &[]);

        self.b.switch_to_block(lanes_b);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, layout_value(r::ARRAY_LANES_TAG));
        let mask = self.b.ins().load(types::I64, t, a, at(r::ARRAY_TAG_MASK_AT));
        let plain = self.b.ins().icmp_imm_s(IntCC::Equal, mask, 0);
        let is = self.b.ins().band(is, plain);
        let stride = self.b.ins().uload8(types::I64, t, a, at(r::ARRAY_STRIDE_AT));
        let len = self.b.ins().load(types::I64, t, a, at(r::ARRAY_LANES_LEN_AT));
        let all = self.b.ins().imul(n, stride);
        let last = self.b.ins().icmp(IntCC::Equal, all, len);
        let is = self.b.ins().band(is, last);
        self.b.ins().brif(is, lanes_last, &[], slow, &[]);
        self.b.switch_to_block(lanes_last);
        let left = self.b.ins().isub(len, stride);
        self.b.ins().store(t, left, a, at(r::ARRAY_LANES_LEN_AT));
        let ptr = self.b.ins().load(types::I64, t, a, at(r::ARRAY_LANES_PTR_AT));
        self.drop_lane_views_at(ptr);
        if let Some(&(ok, vp, vn)) = self.lane_views.get(&array) {
            let one = self.b.ins().iconst(types::I64, 1);
            self.b.def_var(ok, one);
            self.b.def_var(vp, ptr);
            self.b.def_var(vn, i);
        }
        self.b.ins().jump(join, &[]);

        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        join
    }

    /// The word storage of array `a`: `(pointer, length, capacity)` in the
    /// current block, which is reached only when `a` is a non-null array
    /// holding words; anything else branches to `slow`.
    fn array_words(&mut self, a: cranelift_codegen::ir::Value, slow: Block) -> [cranelift_codegen::ir::Value; 3] {
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let (kind_b, tag_b, words_b) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().brif(a, kind_b, &[], slow, &[]);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, a, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        self.b.ins().brif(is, tag_b, &[], slow, &[]);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        self.b.ins().brif(is, words_b, &[], slow, &[]);
        self.b.switch_to_block(words_b);
        let ptr = self.b.ins().load(types::I64, t, a, l.ptr_at as i32);
        let len = self.b.ins().load(types::I64, t, a, l.len_at as i32);
        let cap = self.b.ins().load(types::I64, t, a, l.cap_at as i32);
        [ptr, len, cap]
    }

    /// [`Self::array_words`] of a word its type says is an array (a `Vec`
    /// field of a map object): only the storage's kind is tested. One a
    /// field shares with another field is marked shared, which the caller
    /// tests next.
    fn vec_words(&mut self, a: cranelift_codegen::ir::Value, slow: Block) -> [cranelift_codegen::ir::Value; 3] {
        let l = ARRAY_SLOTS;
        let t = MemFlagsData::trusted();
        let words_b = self.b.create_block();
        let tag = self.b.ins().uload8(types::I64, t, a, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.words_tag));
        self.b.ins().brif(is, words_b, &[], slow, &[]);
        self.b.switch_to_block(words_b);
        let ptr = self.b.ins().load(types::I64, t, a, l.ptr_at as i32);
        let len = self.b.ins().load(types::I64, t, a, l.len_at as i32);
        let cap = self.b.ins().load(types::I64, t, a, l.cap_at as i32);
        [ptr, len, cap]
    }

    /// A well-formed map table `ix` (`map_table::table_cap`):
    /// `(pointer, length, capacity, mask)` of its words in the current
    /// block; a malformed one, or anything but a word array, goes to `slow`.
    fn map_table_words(&mut self, ix: cranelift_codegen::ir::Value, slow: Block) -> [cranelift_codegen::ir::Value; 4] {
        let t = MemFlagsData::trusted();
        let [ptr, len, cap] = self.array_words(ix, slow);
        let (has_mask, ok) = (self.b.create_block(), self.b.create_block());
        let hdr = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, len, map_table::HEADER as i64);
        self.b.ins().brif(hdr, has_mask, &[], slow, &[]);
        self.b.switch_to_block(has_mask);
        let mask = self.b.ins().load(types::I64, t, ptr, 0);
        // `mask + 1` a power of two (and small enough that the cells'
        // size cannot wrap), the words long enough for the cells.
        let small = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, mask, map_table::MAX_CAP as i64);
        let cells = self.b.ins().iadd_imm_s(mask, 1);
        let pow = self.b.ins().band(mask, cells);
        let pow = self.b.ins().icmp_imm_s(IntCC::Equal, pow, 0);
        let need = self.b.ins().iadd_imm_s(cells, map_table::HEADER as i64);
        let fits = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, len, need);
        let good = self.b.ins().band(small, pow);
        let good = self.b.ins().band(good, fits);
        self.b.ins().brif(good, ok, &[], slow, &[]);
        self.b.switch_to_block(ok);
        [ptr, len, cap, mask]
    }

    /// `map_table::tag(h, seed)` from the seed in the table's header at
    /// `p` (`common::hash_seed::mix`: the folded 128-bit product of
    /// `h ^ seed` and `MIX_K`, xored with `rotl(seed, 32)` and folded with
    /// `COMBINE_K`, its high 32 bits), and the probe start, the tag's low
    /// bits.
    fn map_home(
        &mut self,
        p: cranelift_codegen::ir::Value,
        h: cranelift_codegen::ir::Value,
        mask: cranelift_codegen::ir::Value,
    ) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
        let t = MemFlagsData::trusted();
        let seed = self.b.ins().load(types::I64, t, p, map_table::SEED as i32 * 8);
        let x = self.b.ins().bxor(h, seed);
        let k = self.b.ins().iconst(types::I64, common::hash_seed::MIX_K as i64);
        let lo = self.b.ins().imul(x, k);
        let hi = self.b.ins().umulhi(x, k);
        let m = self.b.ins().bxor(lo, hi);
        let turned = self.b.ins().rotl_imm_u(seed, 32);
        let x = self.b.ins().bxor(m, turned);
        let k = self.b.ins().iconst(types::I64, common::hash_seed::COMBINE_K as i64);
        let lo = self.b.ins().imul(x, k);
        let hi = self.b.ins().umulhi(x, k);
        let m = self.b.ins().bxor(lo, hi);
        let tag = self.b.ins().ushr_imm_u(m, 32);
        (tag, self.b.ins().band(tag, mask))
    }

    /// `common::hash_seed::hash_bytes` of the string `s` (a string object)
    /// under the context's seed, as an `i64` in `0..2^32`: full 8-byte
    /// chunks folded in a loop, then the last 1 to 8 bytes as one word
    /// (unaligned loads inside the string's bytes only).
    fn inline_hash_bytes(&mut self, s: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let t = MemFlagsData::trusted();
        let (p, n) = self.inline_str_view(s);
        let cx = self.cx();
        let seed = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_HASH_SEED);
        emit_string_hash(&mut self.b, p, n, seed)
    }

    /// `hash_combine(acc, h)` in place, as `common::hash_seed::combine`
    /// under the seed in the context: no runtime call.
    /// A `prelude::num` op ([`num_op`]) as its instruction: `sqrt`, or a
    /// plain (wrapping) `iadd` / `isub` / `imul` / `ineg`, or the overflow
    /// flag of one multiply.
    fn lower_num_op(&mut self, f: &MirFunc, native_id: u16, dest: ValueId, args: &[ValueId]) {
        let ty = if native_id == common::NUM_SQRT_ID { types::F64 } else { types::I64 };
        let ops: Vec<_> = args
            .iter()
            .map(|&a| {
                let v = self.get(f, a);
                self.coerce(v, ty)
            })
            .collect();
        let out = match native_id {
            common::NUM_SQRT_ID => self.b.ins().sqrt(ops[0]),
            common::NUM_WRAPPING_ADD_ID => self.b.ins().iadd(ops[0], ops[1]),
            common::NUM_WRAPPING_SUB_ID => self.b.ins().isub(ops[0], ops[1]),
            common::NUM_WRAPPING_MUL_ID => self.b.ins().imul(ops[0], ops[1]),
            common::NUM_WRAPPING_NEG_ID => self.b.ins().ineg(ops[0]),
            common::NUM_MUL_FITS_ID => {
                let (_, over) = self.b.ins().smul_overflow(ops[0], ops[1]);
                let fits = self.b.ins().icmp_imm_s(IntCC::Equal, over, 0);
                self.b.ins().uextend(types::I64, fits)
            }
            _ => unreachable!("not a prelude::num op"),
        };
        self.set(f, dest, out);
    }

    fn lower_hash_combine(&mut self, f: &MirFunc, dest: ValueId, args: &[ValueId]) {
        use common::hash_seed::{COMBINE_K, COMBINE_SHIFT, MIX_K};
        let t = MemFlagsData::trusted();
        let acc = self.get(f, args[0]);
        let acc = self.coerce(acc, types::I64);
        let h = self.get(f, args[1]);
        let h = self.coerce(h, types::I64);
        let cx = self.cx();
        let seed = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_HASH_SEED);
        let a = self.b.ins().bxor(acc, seed);
        let a = self.b.ins().bxor_imm_s(a, MIX_K as i64);
        let key = self.b.ins().rotl_imm_u(seed, 32);
        let key = self.b.ins().bxor_imm_s(key, COMBINE_K as i64);
        let b = self.b.ins().bxor(h, key);
        let lo = self.b.ins().imul(a, b);
        let hi = self.b.ins().umulhi(a, b);
        let m = self.b.ins().bxor(lo, hi);
        let out = self.b.ins().ushr_imm_u(m, i64::from(COMBINE_SHIFT));
        self.set(f, dest, out);
    }

    /// A map table op, a string hash, in place, with the host call as its
    /// slow path (`docs/internals/native.md`, "Map table ops"). Each reads
    /// what the native reads and gives the same result; `map_upsert` also
    /// writes what the native writes when no growth is due and the table's
    /// storage has room, else leaves everything to the native.
    /// [`CellsOp`] in place: the lock object's cells address, then a plain
    /// load or store of the element (a relaxed access: the prelude checked
    /// the index), or a sequentially consistent atomic on the cell. Nothing
    /// here reaches the runtime, so views and counts are untouched. The
    /// cells address never changes while the object lives, so its load may
    /// move out of a loop (#3204). A `float32` element is its `f32` in the
    /// cells and its `f64` word in a register.
    /// A `mem::raw` op ([`raw_mem_op`]) as its instruction: a load
    /// (zero-extended), a store of the low bytes, or a sequentially
    /// consistent compare-and-swap or add of the word. The address is the
    /// program's: nothing says what it aliases, so the flags are plain.
    fn lower_raw_mem(&mut self, f: &MirFunc, native_id: u16, dest: ValueId, args: &[ValueId]) {
        let m = MemFlagsData::new();
        let ops: Vec<_> = args
            .iter()
            .map(|&a| {
                let v = self.get(f, a);
                self.coerce(v, types::I64)
            })
            .collect();
        let unit = |this: &mut Self| this.b.ins().iconst(types::I64, 0);
        // The strategy natives (step 3): the heap, a constant of the
        // program, and the counting strategy's slow paths, called as an
        // inline count calls them.
        match native_id {
            common::MEM_HEAP_ID => {
                let cx = self.cx();
                let heap = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, NATIVE_CTX_HEAP);
                self.set(f, dest, heap);
                return;
            }
            common::MEM_SHARES_ID => {
                let shares = self.b.ins().iconst(types::I64, i64::from(self.plan.shares));
                self.set(f, dest, shares);
                return;
            }
            common::MEM_CYCLIC_ID => {
                let cycles = self.b.ins().iconst(types::I64, i64::from(self.plan.cycles));
                self.set(f, dest, cycles);
                return;
            }
            common::MEM_COUNTERS_ID | common::MEM_BUMPS_ID => {
                let at = if native_id == common::MEM_COUNTERS_ID { NATIVE_CTX_ALLOC_COUNTS } else { NATIVE_CTX_ALLOC_BUMPS };
                let cx = self.cx();
                let x = self.b.ins().load(types::I64, MemFlagsData::trusted(), cx, at);
                self.set(f, dest, x);
                return;
            }
            common::MEM_COUNT_SHARED_ID => {
                let cx = self.cx();
                self.b.ins().call(self.rc, &[cx, ops[0], ops[1]]);
                let u = unit(self);
                self.set(f, dest, u);
                return;
            }
            common::MEM_RELEASE_LAST_ID => {
                let cx = self.cx();
                self.b.ins().call(self.rc_last, &[cx, ops[0]]);
                let u = unit(self);
                self.set(f, dest, u);
                return;
            }
            _ => {}
        }
        let at = ops[0];
        let out = match native_id {
            common::MEM_LOAD8_ID => self.b.ins().uload8(types::I64, m, at, 0),
            common::MEM_LOAD16_ID => self.b.ins().uload16(types::I64, m, at, 0),
            common::MEM_LOAD32_ID => self.b.ins().uload32(m, at, 0),
            common::MEM_LOAD64_ID => self.b.ins().load(types::I64, m, at, 0),
            common::MEM_STORE8_ID => {
                self.b.ins().istore8(m, ops[1], at, 0);
                unit(self)
            }
            common::MEM_STORE16_ID => {
                self.b.ins().istore16(m, ops[1], at, 0);
                unit(self)
            }
            common::MEM_STORE32_ID => {
                self.b.ins().istore32(m, ops[1], at, 0);
                unit(self)
            }
            common::MEM_STORE64_ID => {
                self.b.ins().store(m, ops[1], at, 0);
                unit(self)
            }
            common::MEM_CAS64_ID => self.b.ins().atomic_cas(m, at, ops[1], ops[2]),
            common::MEM_FETCH_ADD64_ID => self.b.ins().atomic_rmw(types::I64, m, AtomicRmwOp::Add, at, ops[1]),
            _ => unreachable!("not a mem::raw op"),
        };
        self.set(f, dest, out);
    }

    fn lower_cells_op(&mut self, f: &MirFunc, op: CellsOp, dest: ValueId, args: &[ValueId]) {
        let t = MemFlagsData::trusted();
        let arg = |this: &mut Self, i: usize| {
            let v = this.get(f, args[i]);
            this.coerce(v, types::I64)
        };
        let obj = arg(self, 0);
        let fixed = t.with_readonly(true).with_can_move(true);
        let cells = self.b.ins().load(types::I64, fixed, obj, MUTEX_CELLS);
        let element = |this: &mut Self, kind: CellKind| {
            let i = arg(this, 1);
            let off = match kind {
                CellKind::Byte => i,
                CellKind::Single => this.b.ins().ishl_imm_u(i, 2),
                CellKind::Word => this.b.ins().ishl_imm_u(i, 3),
            };
            this.b.ins().iadd(cells, off)
        };
        let w = match op {
            // A `float` or `float32` element loads straight into a float
            // register, where the MIR value lives.
            CellsOp::Get(kind) => {
                let at = element(self, kind);
                let float = ty_of(f, dest) == MirTy::F64;
                match kind {
                    CellKind::Byte => self.b.ins().uload8(types::I64, t, at, 0),
                    CellKind::Word => self.b.ins().load(if float { types::F64 } else { types::I64 }, t, at, 0),
                    CellKind::Single => {
                        let s = self.b.ins().load(types::F32, t, at, 0);
                        // A read a `RoundF32` rounds keeps the single in an
                        // `F32` variable too ([`SingleValues::loads`]).
                        if self.singles.loads.contains_key(&dest) {
                            let var = self.load_var(dest);
                            self.b.def_var(var, s);
                            if self.singles.only_rounded.contains(&dest) {
                                let w = self.b.ins().iconst(types::I64, 0);
                                self.set(f, dest, w);
                                return;
                            }
                        }
                        self.b.ins().fpromote(types::F64, s)
                    }
                }
            }
            CellsOp::Set(kind) => {
                let at = element(self, kind);
                let v = self.get(f, args[2]);
                match kind {
                    CellKind::Byte => {
                        let v = self.coerce(v, types::I64);
                        self.b.ins().istore8(t, v, at, 0);
                    }
                    CellKind::Word => {
                        self.b.ins().store(t, v, at, 0);
                    }
                    CellKind::Single => {
                        // A `float32` value stores its single as it is.
                        let s = if self.singles.vars.contains(&args[2]) || self.singles.consts.contains_key(&args[2]) {
                            self.single_of(f, args[2])
                        } else {
                            let d = self.coerce(v, types::F64);
                            self.b.ins().fdemote(types::F32, d)
                        };
                        self.b.ins().store(t, s, at, 0);
                    }
                }
                self.b.ins().iconst(types::I64, 0)
            }
            CellsOp::Load => self.b.ins().atomic_load(types::I64, t, cells),
            CellsOp::Store => {
                let v = arg(self, 1);
                self.b.ins().atomic_store(t, v, cells);
                self.b.ins().iconst(types::I64, 0)
            }
            CellsOp::Add | CellsOp::Swap => {
                let v = arg(self, 1);
                let rmw = if matches!(op, CellsOp::Add) { AtomicRmwOp::Add } else { AtomicRmwOp::Xchg };
                self.b.ins().atomic_rmw(types::I64, t, rmw, cells, v)
            }
            CellsOp::Cas => {
                let (expected, new) = (arg(self, 1), arg(self, 2));
                self.b.ins().atomic_cas(t, cells, expected, new)
            }
        };
        self.set(f, dest, w);
    }

    fn lower_map_op(&mut self, f: &MirFunc, op: MapOp, dest: ValueId, native_id: u16, layout: u8, args: &[ValueId]) {
        let t = MemFlagsData::trusted();
        let (slow, join) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(join, types::I64);
        let arg = |this: &mut Self, i: usize| {
            let v = this.get(f, args[i]);
            this.coerce(v, types::I64)
        };
        let hdr = map_table::HEADER as i32 * 8;
        match op {
            MapOp::StrHash => {
                let sl = STRING_SLOTS;
                let s = arg(self, 0);
                let (kind_b, str_b, have) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(s, kind_b, &[], slow, &[]);
                self.b.switch_to_block(kind_b);
                let k = self.b.ins().uload8(types::I64, t, s, sl.kind_at as i32);
                let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(sl.kind));
                self.b.ins().brif(is, str_b, &[], slow, &[]);
                self.b.switch_to_block(str_b);
                let w = self.b.ins().load(types::I64, t, s, sl.hash_at as i32);
                let set = self.b.ins().band_imm_u(w, sl.hash_set as i64);
                let compute = self.b.create_block();
                self.b.ins().brif(set, have, &[], compute, &[]);
                self.b.switch_to_block(have);
                let h = self.b.ins().band_imm_u(w, 0xFFFF_FFFF);
                self.b.ins().jump(join, &[h.into()]);
                // Not cached yet (a string just built or sliced): hash the
                // bytes here as `common::hash_seed::hash_bytes` does, under
                // the seed in the context, then cache `HASH_SET | h` as
                // `ObjString::hash_code` does (the interned bit is only ever
                // set after `HASH_SET`). The bytes come from the leaf view
                // helper, no host call.
                self.b.switch_to_block(compute);
                let h = self.inline_hash_bytes(s);
                let cached = self.b.ins().bor_imm_u(h, sl.hash_set as i64);
                self.b.ins().store(t, cached, s, sl.hash_at as i32);
                self.b.ins().jump(join, &[h.into()]);
            }
            MapOp::Len => {
                let ix = arg(self, 0);
                let [p, ..] = self.map_table_words(ix, slow);
                let n = self.b.ins().load(types::I64, t, p, 16);
                self.b.ins().jump(join, &[n.into()]);
            }
            MapOp::Live => {
                let ix = arg(self, 0);
                let s = arg(self, 1);
                let [p, len, _, mask] = self.map_table_words(ix, slow);
                // Slot `s`'s word in the tail: its cell, live while in `0..cap`.
                let cells = self.b.ins().iadd_imm_s(mask, 1);
                let tail = self.b.ins().iadd_imm_s(cells, map_table::HEADER as i64);
                let at = self.b.ins().iadd(tail, s);
                let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, at, len);
                let nonneg = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, s, 0);
                let inb = self.b.ins().band(inb, nonneg);
                let (read, no) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(inb, read, &[], no, &[]);
                self.b.switch_to_block(no);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().jump(join, &[zero.into()]);
                self.b.switch_to_block(read);
                let off = self.b.ins().ishl_imm_u(at, 3);
                let addr = self.b.ins().iadd(p, off);
                let c = self.b.ins().load(types::I64, t, addr, 0);
                let live = self.b.ins().icmp(IntCC::UnsignedLessThan, c, cells);
                let live = self.b.ins().uextend(types::I64, live);
                self.b.ins().jump(join, &[live.into()]);
            }
            MapOp::Probe => {
                // A probe resuming past a candidate (`after >= 0`, a tag
                // shared by two keys) is the native's.
                let (ix, h, after) = (arg(self, 0), arg(self, 1), arg(self, 2));
                let first = self.b.create_block();
                let fresh = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, after, 0);
                self.b.ins().brif(fresh, first, &[], slow, &[]);
                self.b.switch_to_block(first);
                let [p, _, _, mask] = self.map_table_words(ix, slow);
                let (tag, start) = self.map_home(p, h, mask);
                // `(cell, cells seen)`, as `host_map_probe` walks them.
                let (head, body, live, next, empty) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                for blk in [head, next] {
                    for _ in 0..2 {
                        self.b.append_block_param(blk, types::I64);
                    }
                }
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().jump(head, &[start.into(), zero.into()]);
                self.b.switch_to_block(head);
                let [i, seen] = [0, 1].map(|n| self.b.block_params(head)[n]);
                let cells = self.b.ins().iadd_imm_s(mask, 1);
                // Every cell seen: the native's answer (`-1`).
                let full = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, seen, cells);
                self.b.ins().brif(full, slow, &[], body, &[]);
                self.b.switch_to_block(body);
                let off = self.b.ins().ishl_imm_u(i, 3);
                let cell = self.b.ins().iadd(p, off);
                let c = self.b.ins().load(types::I64, t, cell, hdr);
                self.b.ins().brif(c, live, &[], empty, &[]);
                self.b.switch_to_block(live);
                // A live cell (not a tombstone) with the key's tag: its slot.
                let r = self.b.ins().band_imm_u(c, map_table::TOMB_REF as i64);
                let not_tomb = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, map_table::TOMB_REF as i64);
                let ct = self.b.ins().ushr_imm_u(c, 32);
                let same = self.b.ins().icmp(IntCC::Equal, ct, tag);
                let hit = self.b.ins().band(not_tomb, same);
                let (found, skip) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(hit, found, &[], skip, &[]);
                self.b.switch_to_block(found);
                let s = self.b.ins().iadd_imm_s(r, -1);
                self.b.ins().jump(join, &[s.into()]);
                self.b.switch_to_block(skip);
                self.b.ins().jump(next, &[i.into(), seen.into()]);
                self.b.switch_to_block(next);
                let [ni, nseen] = [0, 1].map(|n| self.b.block_params(next)[n]);
                let ni = self.b.ins().iadd_imm_s(ni, 1);
                let ni = self.b.ins().band(ni, mask);
                let nseen = self.b.ins().iadd_imm_s(nseen, 1);
                self.b.ins().jump(head, &[ni.into(), nseen.into()]);
                self.b.switch_to_block(empty);
                let none = self.b.ins().iconst(types::I64, -1);
                self.b.ins().jump(join, &[none.into()]);
            }
            MapOp::Find { key } | MapOp::Upsert { key } | MapOp::Put { key, .. } => {
                let upsert = !matches!(op, MapOp::Find { .. });
                let l = ARRAY_SLOTS;
                // `map_put`: the map object's three fields, each a word
                // array no other place shares (as `Cow`'s test reads the
                // shared mark: a field holding another field's array is
                // marked so too); else the native, which makes them unique.
                let (ix, keys, h, k, put) = if let MapOp::Put { object, replace, .. } = op {
                    let m = arg(self, 0);
                    let (fast, other, (sp, _)) = self.product_slot_view(m, 2, true);
                    self.b.switch_to_block(other);
                    self.b.ins().jump(slow, &[]);
                    self.b.switch_to_block(fast);
                    let ix = self.b.ins().load(types::I64, t, sp, 0);
                    let keys = self.b.ins().load(types::I64, t, sp, 8);
                    let vals = self.b.ins().load(types::I64, t, sp, 16);
                    (ix, keys, arg(self, 1), arg(self, 2), Some((vals, arg(self, 3), object, replace)))
                } else {
                    (arg(self, 0), arg(self, 1), arg(self, 2), arg(self, 3), None)
                };
                let [p, len, room, mask] = self.map_table_words(ix, slow);
                // A map object's fields are `Vec`s by their types: only
                // their storage is tested.
                let [kp, klen, kcap] = if put.is_some() { self.vec_words(keys, slow) } else { self.array_words(keys, slow) };
                let put = match put {
                    Some((vals, v, object, replace)) => {
                        let [vp, vlen, vcap] = self.vec_words(vals, slow);
                        let mut shared = None;
                        for a in [ix, keys, vals] {
                            let bits = self.b.ins().uload8(types::I64, t, a, HEADER_FLAGS_OFFSET);
                            let bit = self.b.ins().band_imm_u(bits, i64::from(FLAG_SHARED));
                            shared = Some(match shared {
                                Some(s) => self.b.ins().bor(s, bit),
                                None => bit,
                            });
                        }
                        let own = self.b.create_block();
                        self.b.ins().brif(shared.expect("three fields"), slow, &[], own, &[]);
                        self.b.switch_to_block(own);
                        Some((vals, v, object, replace, vp, vlen, vcap))
                    }
                    None => None,
                };
                let (tag, start) = self.map_home(p, h, mask);
                // The probe: `(cell, cells seen, first tombstone or -1)`.
                let (head, body, cand, next, empty) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                for blk in [head, next] {
                    for _ in 0..3 {
                        self.b.append_block_param(blk, types::I64);
                    }
                }
                let (zero, none) = (self.b.ins().iconst(types::I64, 0), self.b.ins().iconst(types::I64, -1));
                self.b.ins().jump(head, &[start.into(), zero.into(), none.into()]);
                self.b.switch_to_block(head);
                let [i, seen, tomb] = [0, 1, 2].map(|n| self.b.block_params(head)[n]);
                let cells = self.b.ins().iadd_imm_s(mask, 1);
                // A table full of tombstones and keys: the native's answer.
                let full = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, seen, cells);
                self.b.ins().brif(full, slow, &[], body, &[]);
                self.b.switch_to_block(body);
                // One word per cell: `tag << 32 | ref`, `0` empty.
                let off = self.b.ins().ishl_imm_u(i, 3);
                let cell = self.b.ins().iadd(p, off);
                let c = self.b.ins().load(types::I64, t, cell, hdr);
                let nonempty = self.b.create_block();
                self.b.ins().brif(c, nonempty, &[], empty, &[]);
                self.b.switch_to_block(nonempty);
                let r = self.b.ins().band_imm_u(c, map_table::TOMB_REF as i64);
                if upsert {
                    // A tombstone: remember the first, for an insert to reuse.
                    let (live_b, tomb_b) = (self.b.create_block(), self.b.create_block());
                    let is_tomb = self.b.ins().icmp_imm_s(IntCC::Equal, r, map_table::TOMB_REF as i64);
                    self.b.ins().brif(is_tomb, tomb_b, &[], live_b, &[]);
                    self.b.switch_to_block(tomb_b);
                    let first = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, tomb, 0);
                    let tomb2 = self.b.ins().select(first, i, tomb);
                    self.b.ins().jump(next, &[i.into(), seen.into(), tomb2.into()]);
                    self.b.switch_to_block(live_b);
                }
                // A find needs no tombstone test: a tombstone's `ref - 1`
                // is past any keys `Vec` a table numbers.
                let ct = self.b.ins().ushr_imm_u(c, 32);
                let same_h = self.b.ins().icmp(IntCC::Equal, ct, tag);
                let s = self.b.ins().iadd_imm_s(r, -1);
                let in_keys = self.b.ins().icmp(IntCC::UnsignedLessThan, s, klen);
                let try_key = self.b.ins().band(same_h, in_keys);
                self.b.ins().brif(try_key, cand, &[], next, &[i.into(), seen.into(), tomb.into()]);
                self.b.switch_to_block(cand);
                let koff = self.b.ins().ishl_imm_u(s, 3);
                let kaddr = self.b.ins().iadd(kp, koff);
                let kw = self.b.ins().load(types::I64, t, kaddr, 0);
                let eq = self.b.ins().icmp(IntCC::Equal, kw, k);
                let hit = self.b.create_block();
                self.b.append_block_param(hit, types::I64);
                if key != KeyCmp::Word {
                    // Another word: equal strings, or unit variants of
                    // the same tag from separate heaps.
                    let cmp = self.b.create_block();
                    if key == KeyCmp::Tag {
                        self.b.set_cold_block(cmp);
                    }
                    self.b.ins().brif(eq, hit, &[s.into()], cmp, &[]);
                    self.b.switch_to_block(cmp);
                    let same = if key == KeyCmp::String {
                        self.str_eq(kw, k)
                    } else {
                        let (a, b) = (self.enum_tag(kw), self.enum_tag(k));
                        self.b.ins().icmp(IntCC::Equal, a, b)
                    };
                    self.b.ins().brif(same, hit, &[s.into()], next, &[i.into(), seen.into(), tomb.into()]);
                } else {
                    self.b.ins().brif(eq, hit, &[s.into()], next, &[i.into(), seen.into(), tomb.into()]);
                }
                self.b.switch_to_block(hit);
                let found = self.b.block_params(hit)[0];
                if let Some((_, v, object, true, vp, vlen, _)) = put {
                    // A found key's value replaced in place, as `StoreIndex`
                    // stores it: the new word gains an owner, the old loses one.
                    let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, found, vlen);
                    let store = self.b.create_block();
                    self.b.ins().brif(inb, store, &[], slow, &[]);
                    self.b.switch_to_block(store);
                    let off = self.b.ins().ishl_imm_u(found, 3);
                    let at = self.b.ins().iadd(vp, off);
                    let old = self.b.ins().load(types::I64, t, at, 0);
                    self.b.ins().store(t, v, at, 0);
                    if object {
                        self.emit_hook(RETAIN, v);
                        self.emit_hook(RELEASE, old);
                    }
                }
                self.b.ins().jump(join, &[found.into()]);
                self.b.switch_to_block(next);
                let [ni, nseen, ntomb] = [0, 1, 2].map(|n| self.b.block_params(next)[n]);
                let ni = self.b.ins().iadd_imm_s(ni, 1);
                let ni = self.b.ins().band(ni, mask);
                let nseen = self.b.ins().iadd_imm_s(nseen, 1);
                self.b.ins().jump(head, &[ni.into(), nseen.into(), ntomb.into()]);
                // An empty cell: the key is absent.
                self.b.switch_to_block(empty);
                if !upsert {
                    let none = self.b.ins().iconst(types::I64, -1);
                    self.b.ins().jump(join, &[none.into()]);
                } else {
                    // Register slot `n` (the slot count) in the first
                    // tombstone or this empty cell, as `map_table::add`
                    // does, when that needs no growth and the storage has
                    // room for the slot's word; else the native.
                    let used = self.b.ins().load(types::I64, t, p, 8);
                    let reuse = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, tomb, 0);
                    let used1 = self.b.ins().iadd_imm_s(used, 1);
                    let twice = self.b.ins().ishl_imm_u(used1, i64::from(map_table::LOAD_SHIFT));
                    let no_grow = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, twice, cells);
                    let has_room = self.b.ins().icmp(IntCC::UnsignedLessThan, len, room);
                    let ok = self.b.ins().band(no_grow, has_room);
                    // `map_put` appends the key and the value too: both
                    // `Vec`s with room, and as long as the table's slots.
                    let ok = match put {
                        Some((_, _, _, _, _, vlen, vcap)) => {
                            let tail = self.b.ins().iadd_imm_s(cells, map_table::HEADER as i64);
                            let n = self.b.ins().isub(len, tail);
                            let kroom = self.b.ins().icmp(IntCC::UnsignedLessThan, klen, kcap);
                            let vroom = self.b.ins().icmp(IntCC::UnsignedLessThan, vlen, vcap);
                            let ksame = self.b.ins().icmp(IntCC::Equal, klen, n);
                            let vsame = self.b.ins().icmp(IntCC::Equal, vlen, n);
                            let ok = self.b.ins().band(ok, kroom);
                            let ok = self.b.ins().band(ok, vroom);
                            let ok = self.b.ins().band(ok, ksame);
                            self.b.ins().band(ok, vsame)
                        }
                        None => ok,
                    };
                    let write = self.b.create_block();
                    self.b.ins().brif(ok, write, &[], slow, &[]);
                    self.b.switch_to_block(write);
                    let at = self.b.ins().select(reuse, tomb, i);
                    let tail = self.b.ins().iadd_imm_s(cells, map_table::HEADER as i64);
                    let n = self.b.ins().isub(len, tail);
                    // The cell `tag << 32 | (n + 1)`; `n + 1` under
                    // `TOMB_REF`, or the native's answer.
                    let r = self.b.ins().iadd_imm_s(n, 1);
                    let fits = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThan, r, map_table::TOMB_REF as i64);
                    let store_b = self.b.create_block();
                    self.b.ins().brif(fits, store_b, &[], slow, &[]);
                    self.b.switch_to_block(store_b);
                    let off = self.b.ins().ishl_imm_u(at, 3);
                    let cell = self.b.ins().iadd(p, off);
                    let hi = self.b.ins().ishl_imm_u(tag, 32);
                    let word = self.b.ins().bor(hi, r);
                    self.b.ins().store(t, word, cell, hdr);
                    // A tombstone reused keeps the count of cells in use.
                    let one = self.b.ins().iconst(types::I64, 1);
                    let add = self.b.ins().select(reuse, zero, one);
                    let used2 = self.b.ins().iadd(used, add);
                    self.b.ins().store(t, used2, p, 8);
                    let live = self.b.ins().load(types::I64, t, p, 16);
                    let live = self.b.ins().iadd_imm_s(live, 1);
                    self.b.ins().store(t, live, p, 16);
                    let loff = self.b.ins().ishl_imm_u(len, 3);
                    let end = self.b.ins().iadd(p, loff);
                    self.b.ins().store(t, at, end, 0);
                    let len1 = self.b.ins().iadd_imm_s(len, 1);
                    self.b.ins().store(t, len1, ix, l.len_at as i32);
                    if let Some((vals, v, object, _, vp, vlen, _)) = put {
                        // The key and the value appended, as `ArrayPush`
                        // appends: each gains an owner when it may name one.
                        for (a, ap, alen, w, counted) in [(keys, kp, klen, k, key != KeyCmp::Word), (vals, vp, vlen, v, object)] {
                            let off = self.b.ins().ishl_imm_u(alen, 3);
                            let at = self.b.ins().iadd(ap, off);
                            self.b.ins().store(t, w, at, 0);
                            let n1 = self.b.ins().iadd_imm_s(alen, 1);
                            self.b.ins().store(t, n1, a, l.len_at as i32);
                            let one = self.b.ins().iconst(types::I8, 1);
                            self.b.ins().store(t, one, a, l.refs_at as i32);
                            if counted {
                                self.emit_hook(RETAIN, w);
                            }
                        }
                    }
                    let res = self.b.ins().isub(none, n);
                    self.b.ins().jump(join, &[res.into()]);
                }
            }
        }
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        let w = self.host_call(f, native_id, layout, args);
        self.drop_views();
        self.b.ins().jump(join, &[w.into()]);
        self.b.switch_to_block(join);
        let w = self.b.block_params(join)[0];
        // An upsert's table may have grown a word in place: its views (and
        // any other name's of the same storage) are taken again.
        if matches!(op, MapOp::Upsert { .. } | MapOp::Put { .. }) {
            self.drop_views();
        }
        self.set(f, dest, w);
    }

    /// `s[i]` read in place: fill `s`'s byte view when it is not known,
    /// then load the byte when `i` is in range and jump to the returned join
    /// block with it. Out of range (or not a string object) continues in a
    /// cold block, current on return, where the caller emits the host call
    /// and jumps to the join with its word.
    /// `string_slice_bytes(s, a, e)` in place for a result of up to
    /// `STRING_ALLOC.max` bytes, as the host native
    /// copies one (`StrData::slice`): when `0 <= a <= e <= s.len()`, both
    /// ends are on character boundaries and inline allocation is open, a
    /// young inline string is bumped or popped from the string class's
    /// cursor, filled from its image and the bytes, and counted, and its
    /// word (an `Ok` of a niche result) goes to the returned join block.
    /// Anything else (out of range or mid-character, which the host clamps
    /// or reports, a longer result, a closed gate, a spent chunk) is left
    /// in the current block for the host call.
    fn slice_in_place(&mut self, f: &MirFunc, args: &[ValueId], born: bool) -> Block {
        let t = MemFlagsData::trusted();
        let sa = STRING_ALLOC;
        let (p, n) = self.str_bytes(f, args[0]);
        let a = self.get(f, args[1]);
        let a = self.coerce(a, types::I64);
        let e = self.get(f, args[2]);
        let e = self.coerce(e, types::I64);
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I64);
        let slow = self.b.create_block();
        let blocks: Vec<Block> = (0..4).map(|_| self.b.create_block()).collect();
        let [ranged, start_in, start_ok, end_in] = blocks[..] else { unreachable!() };
        // `a <= e <= n` unsigned (so `a >= 0`), and at most `max` bytes.
        let lo = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, a, e);
        let hi = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, e, n);
        let both = self.b.ins().band(lo, hi);
        self.b.ins().brif(both, ranged, &[], slow, &[]);
        self.b.switch_to_block(ranged);
        let len = self.b.ins().isub(e, a);
        let short = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, len, i64::from(sa.max));
        self.b.ins().brif(short, start_in, &[], slow, &[]);
        // An end is on a boundary at the string's end or before a byte that
        // does not continue a character (`0b10xx_xxxx`).
        let boundary = |this: &mut Self, at: cranelift_codegen::ir::Value, ok: Block, test: Block| {
            let end = this.b.ins().icmp(IntCC::Equal, at, n);
            this.b.ins().brif(end, ok, &[], test, &[]);
            this.b.switch_to_block(test);
            let byte_at = this.b.ins().iadd(p, at);
            let byte = this.b.ins().uload8(types::I64, t, byte_at, 0);
            let top = this.b.ins().band_imm_u(byte, 0xc0);
            let cont = this.b.ins().icmp_imm_s(IntCC::Equal, top, 0x80);
            this.b.ins().brif(cont, slow, &[], ok, &[]);
        };
        self.b.switch_to_block(start_in);
        let start_test = self.b.create_block();
        boundary(self, a, start_ok, start_test);
        self.b.switch_to_block(start_ok);
        let end_test = self.b.create_block();
        boundary(self, e, end_in, end_test);
        self.b.switch_to_block(end_in);
        let from = self.b.ins().iadd(p, a);
        self.inline_string(from, len, join, slow, born);
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        join
    }

    /// A young inline string of the `len` bytes at `from` (at most
    /// [`StringAlloc::max`], valid UTF-8: the caller
    /// checked both), made from the string class's bump chunk and handed to
    /// `join`; `slow` when inline allocation is gated off or the chunk is
    /// spent with no slot free. With `born`, the string is made with the
    /// frame's count in ([`Self::born`]). Ends in no block.
    fn inline_string(&mut self, from: cranelift_codegen::ir::Value, len: cranelift_codegen::ir::Value, join: Block, slow: Block, born: bool) {
        let t = MemFlagsData::trusted();
        let sa = STRING_ALLOC;
        let blocks: Vec<Block> = (0..5).map(|_| self.b.create_block()).collect();
        let [gated, bump, spent, popped, fill] = blocks[..] else { unreachable!() };
        self.b.append_block_param(fill, types::I64);
        let cx = self.cx();
        let counts = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_ALLOC_COUNTS);
        let gate = self.b.ins().load(types::I64, t, counts, COUNTS_INLINE_GATE);
        self.b.ins().brif(gate, gated, &[], slow, &[]);
        self.b.switch_to_block(gated);
        let cx = self.cx();
        let bumps = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_ALLOC_BUMPS);
        let cursor = self.b.ins().iadd_imm_s(bumps, i64::from(sa.class) * i64::from(BUMP_BYTES));
        let at = self.b.ins().load(types::I64, t, cursor, BUMP_NEXT);
        let end = self.b.ins().load(types::I64, t, cursor, BUMP_END);
        let next = self.b.ins().iadd_imm_s(at, i64::from(sa.slot));
        let fits = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, next, end);
        self.b.ins().brif(fits, bump, &[], spent, &[]);
        self.b.switch_to_block(bump);
        self.b.ins().store(t, next, cursor, BUMP_NEXT);
        self.b.ins().jump(fill, &[at.into()]);
        // A spent chunk: a slot freed since, else the host call (which
        // refills the chunk).
        self.b.switch_to_block(spent);
        let free = self.b.ins().load(types::I64, t, cursor, BUMP_FREE);
        self.b.ins().brif(free, popped, &[], slow, &[]);
        self.b.switch_to_block(popped);
        let link = self.b.ins().load(types::I64, t, free, BUMP_FREE_LINK);
        self.b.ins().store(t, link, cursor, BUMP_FREE);
        self.b.ins().jump(fill, &[free.into()]);
        self.b.switch_to_block(fill);
        let o = self.b.block_params(fill)[0];
        for (i, &img) in sa.image.iter().enumerate() {
            let x = self.b.ins().iconst(types::I64, born_image(img, i, born, self.plan.born_count, self.plan.born_traced) as i64);
            self.b.ins().store(t, x, o, (i * 8) as i32);
        }
        let len8 = self.b.ins().ireduce(types::I8, len);
        self.b.ins().store(t, len8, o, sa.len_at as i32);
        // The bytes, one at a time (at most `max`): reading past the
        // source's last byte could leave its mapping.
        let (copy, copied) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(copy, types::I64);
        let zero = self.b.ins().iconst(types::I64, 0);
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, len, 0);
        self.b.ins().brif(none, copied, &[], copy, &[zero.into()]);
        self.b.switch_to_block(copy);
        let k = self.b.block_params(copy)[0];
        let from = self.b.ins().iadd(from, k);
        let byte = self.b.ins().uload8(types::I64, t, from, 0);
        let byte = self.b.ins().ireduce(types::I8, byte);
        let to = self.b.ins().iadd(o, k);
        self.b.ins().store(t, byte, to, sa.bytes_at as i32);
        let k1 = self.b.ins().iadd_imm_s(k, 1);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, k1, len);
        self.b.ins().brif(more, copy, &[k1.into()], copied, &[]);
        self.b.switch_to_block(copied);
        let bytes = self.b.ins().load(types::I64, t, counts, COUNTS_ALLOC_BYTES);
        let bytes = self.b.ins().iadd_imm_s(bytes, i64::from(sa.size));
        self.b.ins().store(t, bytes, counts, COUNTS_ALLOC_BYTES);
        let live = self.b.ins().load(types::I64, t, counts, COUNTS_LIVE_COUNT);
        let live = self.b.ins().iadd_imm_s(live, 1);
        self.b.ins().store(t, live, counts, COUNTS_LIVE_COUNT);
        self.b.ins().jump(join, &[o.into()]);
    }

    /// `from_bytes` (or `from_bytes_take`) of a byte array of at most
    /// [`StringAlloc::max`] ASCII bytes: the inline string
    /// made here ([`Self::inline_string`]), whose word is the `Ok` of the
    /// result's niche. Anything else (word storage, a longer or non-ASCII
    /// buffer, no slot) branches to the host call, after which the caller
    /// jumps to the returned join block with its result.
    fn string_from_bytes_in_place(&mut self, f: &MirFunc, buf: ValueId, born: bool) -> Block {
        let t = MemFlagsData::trusted();
        let l = ARRAY_SLOTS;
        let sa = STRING_ALLOC;
        let b = self.get(f, buf);
        let b = self.coerce(b, types::I64);
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I64);
        let slow = self.b.create_block();
        let blocks: Vec<Block> = (0..5).map(|_| self.b.create_block()).collect();
        let [kind_b, tag_b, sized, scan, ascii] = blocks[..] else { unreachable!() };
        self.b.append_block_param(scan, types::I64);
        self.b.ins().brif(b, kind_b, &[], slow, &[]);
        self.b.switch_to_block(kind_b);
        let k = self.b.ins().uload8(types::I64, t, b, l.kind_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
        self.b.ins().brif(is, tag_b, &[], slow, &[]);
        self.b.switch_to_block(tag_b);
        let tag = self.b.ins().uload8(types::I64, t, b, l.data_at as i32);
        let is = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.bytes_tag));
        self.b.ins().brif(is, sized, &[], slow, &[]);
        self.b.switch_to_block(sized);
        let p = self.b.ins().load(types::I64, t, b, l.bytes_ptr_at as i32);
        let n = self.b.ins().load(types::I64, t, b, l.bytes_len_at as i32);
        let short = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, n, i64::from(sa.max));
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
        let zero = self.b.ins().iconst(types::I64, 0);
        let (go, empty) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(short, go, &[], slow, &[]);
        self.b.switch_to_block(go);
        self.b.ins().brif(none, empty, &[], scan, &[zero.into()]);
        self.b.switch_to_block(empty);
        self.b.ins().jump(ascii, &[]);
        // Every byte below 0x80: ASCII, so UTF-8 with no check of its own.
        self.b.switch_to_block(scan);
        let i = self.b.block_params(scan)[0];
        let at = self.b.ins().iadd(p, i);
        let byte = self.b.ins().uload8(types::I64, t, at, 0);
        let high = self.b.ins().band_imm_u(byte, 0x80);
        let (next, more) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(high, slow, &[], next, &[]);
        self.b.switch_to_block(next);
        let i1 = self.b.ins().iadd_imm_s(i, 1);
        let left = self.b.ins().icmp(IntCC::UnsignedLessThan, i1, n);
        self.b.ins().brif(left, more, &[], ascii, &[]);
        self.b.switch_to_block(more);
        self.b.ins().jump(scan, &[i1.into()]);
        self.b.switch_to_block(ascii);
        self.inline_string(p, n, join, slow, born);
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        join
    }

    fn byte_in_place(&mut self, f: &MirFunc, s: ValueId, i: ValueId) -> Block {
        let i = self.get(f, i);
        let i = self.coerce(i, types::I64);
        let (p, n) = self.str_bytes(f, s);
        let (read, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.append_block_param(join, types::I64);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
        self.b.ins().brif(inb, read, &[], slow, &[]);
        self.b.switch_to_block(read);
        let at = self.b.ins().iadd(p, i);
        let byte = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), at, 0);
        self.b.ins().jump(join, &[byte.into()]);
        self.b.set_cold_block(slow);
        self.b.switch_to_block(slow);
        join
    }

    /// Branch on whether `array[i]` is in its view: `(in view, otherwise,
    /// join)`. The join block takes one word when the caller passes one.
    fn in_view(&mut self, f: &MirFunc, array: ValueId, i: cranelift_codegen::ir::Value, word: bool) -> (Block, Block, Block) {
        self.in_view_as(f, array, i, word, false)
    }

    /// [`Self::in_view`]; a `store` is in place only through a plain view
    /// (`VIEW_PLAIN`): a tracked one's stores go through
    /// the runtime, which marks the array's card table.
    fn in_view_as(&mut self, f: &MirFunc, array: ValueId, i: cranelift_codegen::ir::Value, word: bool, store: bool) -> (Block, Block, Block) {
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let join = self.b.create_block();
        if word {
            self.b.append_block_param(join, types::I64);
        }
        let c = self.view_has(array, i, store);
        if !self.maybe_dropped.contains(&array) {
            self.b.ins().brif(c, fast, &[], slow, &[]);
            return (fast, slow, join);
        }
        let (miss, refill) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(c, fast, &[], miss, &[]);
        // Not in the view: a view dropped since it was taken (a call or a
        // push ran) is taken again, in a cold block, and checked once more.
        self.b.switch_to_block(miss);
        let ok = self.views[&array].ok;
        let state = self.b.use_var(ok);
        let unknown = self.b.ins().icmp_imm_s(IntCC::Equal, state, VIEW_UNKNOWN);
        self.b.ins().brif(unknown, refill, &[], slow, &[]);
        self.b.set_cold_block(refill);
        self.b.switch_to_block(refill);
        self.fill_view(f, array, false);
        let c = self.view_has(array, i, store);
        self.b.ins().brif(c, fast, &[], slow, &[]);
        (fast, slow, join)
    }

    /// Whether element `i` of `array` is in its word view: below its
    /// word length, which is `0` unless the view is plain
    /// (`VIEW_PLAIN`, the only word view, whose stores go in
    /// place too).
    fn view_has(&mut self, array: ValueId, i: cranelift_codegen::ir::Value, _store: bool) -> cranelift_codegen::ir::Value {
        if self.guarded_now == Some(array) {
            return self.b.ins().iconst(types::I8, 1);
        }
        let len = self.b.use_var(self.views[&array].words);
        self.b.ins().icmp(IntCC::UnsignedLessThan, i, len)
    }

    /// Computes `values` here: each is stored to a slot of its own that
    /// nothing reads. A store stays where it is, so Cranelift computes what
    /// it stores in front of it, once, instead of where the value is next
    /// used. One slot per value: Cranelift drops a store to a slot that is
    /// stored to again before anything loads it.
    fn anchor(&mut self, f: &MirFunc, values: &[ValueId]) {
        for &v in values {
            // An earlier update of the block computed it in front of its
            // copies, which come before this one.
            if !self.anchored.insert(v) {
                continue;
            }
            let x = match self.single_var(v) {
                Some(var) => self.b.use_var(var),
                None => {
                    let var = self.var(f, v);
                    self.b.use_var(var)
                }
            };
            let slot = *self.anchor_slots.entry(v).or_insert_with(|| {
                self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, 16, 4))
            });
            self.b.ins().stack_store(types::I64, x, slot, 0);
        }
    }

    /// Whether word-view state `ok` is a view ([`VIEW_PLAIN`]):
    /// above `0` (none) and [`VIEW_UNKNOWN`].
    fn view_known(&mut self, ok: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, ok, 0)
    }

    /// Whether view state `ok` knows its array's length: a word view
    /// ([`Self::view_known`]) or a byte view ([`VIEW_BYTES`]).
    fn view_has_len(&mut self, ok: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let words = self.view_known(ok);
        let bytes = self.b.ins().icmp_imm_s(IntCC::Equal, ok, VIEW_BYTES as i64);
        let singles = self.b.ins().icmp_imm_s(IntCC::Equal, ok, VIEW_SINGLES as i64);
        let packed = self.b.ins().bor(bytes, singles);
        self.b.ins().bor(words, packed)
    }

    /// Where slot `index` of `o` is when `o` is a product object that has
    /// it (`product_slots`): an instance's field or an
    /// enum's payload word (a tuple's item), one store at one offset.
    /// Branches to the first block, with the slot's address as its
    /// parameter, or to the second. A `store` takes instances only.
    /// Branch to the returned block when the word `s` (of a type that may
    /// hold a number) may name an object: 8-aligned but for a `Result`'s
    /// `Err` bit, and inside the heap's chunk span. Anything else goes on to
    /// the join block, which the caller switches to after the first.
    fn maybe_object(&mut self, s: cranelift_codegen::ir::Value) -> (Block, Block) {
        let t = MemFlagsData::trusted();
        let (aligned, has_heap, low, call, join) =
            (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        let odd = self.b.ins().band_imm_u(s, 6);
        self.b.ins().brif(odd, join, &[], aligned, &[]);
        self.b.switch_to_block(aligned);
        let cx = self.cx();
        let heap = self.b.ins().load(types::I64, t, cx, NATIVE_CTX_HEAP);
        self.b.ins().brif(heap, has_heap, &[], join, &[]);
        self.b.switch_to_block(has_heap);
        // The span's bounds are chunk starts, 8-aligned, and `s` is 8-aligned
        // but for the `Err` bit, so `s` lies inside exactly when its object
        // does. It is compared unmasked: Cranelift would recompute a mask in
        // every block that reads it.
        // Outside this heap's span: another thread's heap's object, in a
        // program that starts threads ([`Plan::shares`]), else none.
        let outside = if self.plan.shares { self.b.create_block() } else { join };
        let lo = self.b.ins().load(types::I64, t, heap, HEAP_SLAB_LO_OFFSET);
        let below = self.b.ins().icmp(IntCC::UnsignedLessThan, s, lo);
        self.b.ins().brif(below, outside, &[], low, &[]);
        self.b.switch_to_block(low);
        let hi = self.b.ins().load(types::I64, t, heap, HEAP_SLAB_HI_OFFSET);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, s, hi);
        self.b.ins().brif(inside, call, &[], outside, &[]);
        if self.plan.shares {
            let high = self.b.create_block();
            self.b.set_cold_block(outside);
            self.b.switch_to_block(outside);
            let span = self.b.ins().load(types::I64, t, heap, HEAP_PUBLISHED_SPAN_OFFSET);
            let lo = self.b.ins().load(types::I64, t, span, 0);
            let below = self.b.ins().icmp(IntCC::UnsignedLessThan, s, lo);
            self.b.ins().brif(below, join, &[], high, &[]);
            self.b.switch_to_block(high);
            let hi = self.b.ins().load(types::I64, t, span, 8);
            let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, s, hi);
            self.b.ins().brif(inside, call, &[], join, &[]);
        }
        (call, join)
    }

    /// In a program that starts threads ([`Plan::shares`]): object `o`
    /// (word `s`) goes to `xheap` when another thread's heap may name it
    /// ([`FLAG_XHEAP`]), else on to `plain`. Nothing to test
    /// otherwise: straight to `plain`.
    fn xheap_test(&mut self, o: cranelift_codegen::ir::Value, xheap: Block, plain: Block) {
        if !self.plan.shares {
            self.b.ins().jump(plain, &[]);
            return;
        }
        let flags = self.b.ins().uload8(types::I64, MemFlagsData::trusted(), o, HEADER_FLAGS_OFFSET);
        let x = self.b.ins().band_imm_u(flags, i64::from(FLAG_XHEAP));
        self.b.ins().brif(x, xheap, &[], plain, &[]);
    }

    /// A store of `v` (the word of `value`) that counted nothing for it: an
    /// owned one moves the frame's owner in, as it is when the frame counted
    /// `value` itself. When it counted another name (`owned`, a share's
    /// source) and the share copied, the copy gains an owner and that name
    /// loses the frame's. A store that is not owned counts `v`.
    fn owned_moves_in(&mut self, f: &MirFunc, v: cranelift_codegen::ir::Value, value: ValueId, owned: Option<ValueId>) {
        match owned {
            None => self.emit_hook(RETAIN, v),
            Some(o) if o == value => self.mark_moved(v, value),
            Some(o) => {
                let r = self.get(f, o);
                let r = self.coerce(r, types::I64);
                let same = self.b.ins().icmp(IntCC::Equal, v, r);
                let (moved, kept) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(same, kept, &[], moved, &[]);
                self.b.switch_to_block(moved);
                self.emit_hook(RETAIN, v);
                self.emit_hook(RELEASE, r);
                self.b.ins().jump(kept, &[]);
                self.b.switch_to_block(kept);
                self.mark_moved(v, value);
            }
        }
    }

    /// A store moved the frame's owner of `v` (the word of `value`) into an
    /// object. No count goes down, but the last owner outside a cycle may be
    /// inside it now (`x.next = x`, `x` dead after): in a program whose types
    /// can close one ([`Plan::cycles`]), `v`'s object is marked as one that
    /// lost an owner is.
    fn mark_moved(&mut self, v: cranelift_codegen::ir::Value, value: ValueId) {
        if !self.plan.cycles || self.calm.contains(&value) {
            return;
        }
        let (object, join) = self.maybe_object(v);
        self.b.switch_to_block(object);
        let o = self.b.ins().band_imm_s(v, -2);
        let mark = self.b.ins().iconst(types::I64, i64::from(GEN_MARKED));
        self.b.ins().istore8(MemFlagsData::trusted(), mark, o, HEADER_GEN_OFFSET);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }

    /// After a helper stored a word and counted it: an owned store releases the
    /// frame's owner, of the name the frame counted (`owned`).
    fn owned_released(&mut self, f: &MirFunc, owned: Option<ValueId>) {
        let Some(o) = owned else { return };
        let r = self.get(f, o);
        let r = self.coerce(r, types::I64);
        self.emit_hook(RELEASE, r);
    }

    /// The body of counting hook `which` ([`Plan::hooks`]: 0 `retain`, 1
    /// `release`) in place, on the word `s`: an object of this heap has its
    /// header count read and written here, and the strategy's slow paths
    /// are called for a last owner and for an object another thread's heap
    /// may name; nothing for an immortal object. A hook is a `#[no_alloc]` body of constants,
    /// integer arithmetic and compares, `mem::raw` loads and stores and the
    /// strategy natives; a branch on a constant (`mem::raw::shares()` is
    /// one) goes one way, and a block that calls a slow path is cold.
    /// Leaves the builder after it.
    fn emit_hook(&mut self, which: usize, s: cranelift_codegen::ir::Value) {
        self.emit_hook_with(which, &[(s, None)], None);
    }

    /// [`Self::emit_hook`] with arguments `args` (each with its value when
    /// it is a constant, so branches on it go one way): its result, when
    /// it has one. A `return 0` goes to `zero` when one is given (the
    /// caller's slow path), with no test after the hook.
    fn emit_hook_with(&mut self, which: usize, args: &[(cranelift_codegen::ir::Value, Option<i64>)], zero: Option<Block>) -> Option<cranelift_codegen::ir::Value> {
        let plan = self.plan;
        // The `alloc` hook's address; the count hooks return nothing (a
        // unit, which MIR returns as a word nobody reads).
        self.emit_hook_body(&plan.hooks[which], which == ALLOC, args, zero)
    }

    /// [`Self::emit_hook_with`] of hook body `hook`, which returns a word
    /// when `ret`.
    /// An op of the runtime written in Coil ([`RT_OPS`]) on words.
    fn rt_op(&mut self, symbol: &str, a: &[cranelift_codegen::ir::Value]) -> cranelift_codegen::ir::Value {
        let t = MemFlagsData::new();
        let f = |this: &mut Self, x| this.b.ins().bitcast(types::F64, t, x);
        let w = |this: &mut Self, x| this.b.ins().bitcast(types::I64, t, x);
        if let Some(c) = rt_libm(symbol) {
            let (callee, _) = self.c_calls[c];
            let xs: Vec<_> = a.iter().map(|&x| f(self, x)).collect();
            let call = self.b.ins().call(callee, &xs);
            let r = self.b.inst_results(call)[0];
            return w(self, r);
        }
        match symbol {
            "coil_rt_sdiv" => return self.b.ins().sdiv(a[0], a[1]),
            "coil_rt_srem" => return self.b.ins().srem(a[0], a[1]),
            "coil_rt_udiv" => return self.b.ins().udiv(a[0], a[1]),
            "coil_rt_urem" => return self.b.ins().urem(a[0], a[1]),
            "coil_rt_umulh" => return self.b.ins().umulhi(a[0], a[1]),
            "coil_rt_hash_bytes" => return emit_string_hash(&mut self.b, a[0], a[1], a[2]),
            _ => {}
        }
        match symbol {
            "coil_rt_fadd" | "coil_rt_fsub" | "coil_rt_fmul" | "coil_rt_fdiv" => {
                let (x, y) = (f(self, a[0]), f(self, a[1]));
                let r = match symbol {
                    "coil_rt_fadd" => self.b.ins().fadd(x, y),
                    "coil_rt_fsub" => self.b.ins().fsub(x, y),
                    "coil_rt_fmul" => self.b.ins().fmul(x, y),
                    _ => self.b.ins().fdiv(x, y),
                };
                w(self, r)
            }
            "coil_rt_fneg" => {
                let x = f(self, a[0]);
                let r = self.b.ins().fneg(x);
                w(self, r)
            }
            "coil_rt_fcmp" => {
                let (x, y) = (f(self, a[0]), f(self, a[1]));
                let uno = self.b.ins().fcmp(FloatCC::Unordered, x, y);
                let lt = self.b.ins().fcmp(FloatCC::LessThan, x, y);
                let gt = self.b.ins().fcmp(FloatCC::GreaterThan, x, y);
                let (two, m1, one, zero) = (
                    self.b.ins().iconst(types::I64, 2),
                    self.b.ins().iconst(types::I64, -1),
                    self.b.ins().iconst(types::I64, 1),
                    self.b.ins().iconst(types::I64, 0),
                );
                let r = self.b.ins().select(gt, one, zero);
                let r = self.b.ins().select(lt, m1, r);
                self.b.ins().select(uno, two, r)
            }
            "coil_rt_i2f" => {
                let r = self.b.ins().fcvt_from_sint(types::F64, a[0]);
                w(self, r)
            }
            "coil_rt_f2i" => {
                let x = f(self, a[0]);
                self.b.ins().fcvt_to_sint_sat(types::I64, x)
            }
            "coil_rt_round32" => {
                let x = f(self, a[0]);
                let s = self.b.ins().fdemote(types::F32, x);
                let r = self.b.ins().fpromote(types::F64, s);
                w(self, r)
            }
            "coil_rt_widen32" => {
                let lo = self.b.ins().ireduce(types::I32, a[0]);
                let s = self.b.ins().bitcast(types::F32, t, lo);
                let r = self.b.ins().fpromote(types::F64, s);
                w(self, r)
            }
            _ => {
                let x = f(self, a[0]);
                let s = self.b.ins().fdemote(types::F32, x);
                let bits = self.b.ins().bitcast(types::I32, t, s);
                self.b.ins().uextend(types::I64, bits)
            }
        }
    }

    fn emit_hook_body(&mut self, hook: &MirFunc, ret: bool, args: &[(cranelift_codegen::ir::Value, Option<i64>)], zero: Option<Block>) -> Option<cranelift_codegen::ir::Value> {
        // A class's tagged slot trailer stores its mask after a packed
        // u16 slot number. Never promise natural alignment for that load.
        let t = if hook.name == "mem::slab::owned_slots" { MemFlagsData::new().with_notrap() } else { MemFlagsData::trusted() };
        let join = self.b.create_block();
        if ret {
            self.b.append_block_param(join, types::I64);
        }
        let blocks: HashMap<BlockId, Block> = hook.blocks.iter().map(|bb| (bb.id, self.b.create_block())).collect();
        // A block's phis are its parameters, in order.
        let mut phis: HashMap<BlockId, Vec<HookPhi>> = HashMap::default();
        for bb in &hook.blocks {
            for inst in &bb.insts {
                if let MirInst::Phi { dest, args, .. } = inst {
                    self.b.append_block_param(blocks[&bb.id], types::I64);
                    phis.entry(bb.id).or_default().push((*dest, args.clone()));
                }
            }
        }
        let mut vals: HashMap<ValueId, cranelift_codegen::ir::Value> = HashMap::default();
        let mut known: HashMap<ValueId, i64> = HashMap::default();
        // A compare's own result, and whether a `Not` of it is wanted.
        let mut flags: HashMap<ValueId, (cranelift_codegen::ir::Value, bool)> = HashMap::default();
        assert_eq!(hook.params.len(), args.len(), "hook {}: arguments", hook.name);
        for (&p, &(a, k)) in hook.params.iter().zip(args) {
            vals.insert(p, a);
            if let Some(k) = k {
                known.insert(p, k);
            }
        }
        self.b.ins().jump(blocks[&hook.entry], &[]);
        let slow = |id: u16| id == common::MEM_COUNT_SHARED_ID || id == common::MEM_RELEASE_LAST_ID || id == common::MEM_RELEASE_WORD_ID || id == common::MEM_RELEASE_TREE_ID || id == common::MEM_REGION_REFILL_ID || (common::MEM_OS_MAP_ID..common::MEM_OS_PAGE_SIZE_ID).contains(&id);
        for bb in &hook.blocks {
            let block = blocks[&bb.id];
            if bb.insts.iter().any(|i| matches!(i, MirInst::HostInvoke { native_id, .. } if slow(*native_id))) {
                self.b.set_cold_block(block);
            }
            self.b.switch_to_block(block);
            for (k, (dest, _)) in phis.get(&bb.id).into_iter().flatten().enumerate() {
                vals.insert(*dest, self.b.block_params(block)[k]);
            }
            for inst in &bb.insts {
                let v = |id: &ValueId| *vals.get(id).unwrap_or_else(|| panic!("hook {}: {id:?} has no value", hook.name));
                let out = match inst {
                    // A coverage probe: the hooks are no program's lines.
                    MirInst::Phi { .. } | MirInst::Probe { .. } => continue,
                    MirInst::Const { dest, c } => {
                        let k = match *c {
                            MirConst::I64(k) => k,
                            MirConst::Bool(b) => i64::from(b),
                            MirConst::F64(_) => panic!("hook {}: a float", hook.name),
                        };
                        known.insert(*dest, k);
                        (*dest, self.b.ins().iconst(types::I64, k))
                    }
                    MirInst::Bin { dest, op, ty: MirTy::I64 | MirTy::Bool, lhs, rhs } => {
                        let (l, r) = (v(lhs), v(rhs));
                        if let (Some(&a), Some(&b)) = (known.get(lhs), known.get(rhs)) {
                            let k = match op {
                                MirBinOp::BitAnd => Some(a & b),
                                MirBinOp::BitOr => Some(a | b),
                                MirBinOp::Xor => Some(a ^ b),
                                MirBinOp::Shl => Some(a.wrapping_shl(b as u32)),
                                MirBinOp::Shr => Some(a.wrapping_shr(b as u32)),
                                _ => None,
                            };
                            if let Some(k) = k {
                                known.insert(*dest, k);
                            }
                        }
                        let x = match op {
                            MirBinOp::BitAnd => self.b.ins().band(l, r),
                            MirBinOp::BitOr => self.b.ins().bor(l, r),
                            MirBinOp::Xor => self.b.ins().bxor(l, r),
                            MirBinOp::Shl => self.b.ins().ishl(l, r),
                            MirBinOp::Shr => self.b.ins().sshr(l, r),
                            _ => panic!("hook {}: `{}` may trap; use prelude::num's wrapping forms", hook.name, op.as_str(MirTy::I64)),
                        };
                        (*dest, x)
                    }
                    // A negative literal, as an unoptimized body (`coil
                    // debug`, `-O0`) leaves it; `!` of a test.
                    MirInst::Unary { dest, op: MirUnaryOp::Neg, src } if known.contains_key(src) => {
                        let k = known[src].wrapping_neg();
                        known.insert(*dest, k);
                        (*dest, self.b.ins().iconst(types::I64, k))
                    }
                    MirInst::Unary { dest, op: MirUnaryOp::Not, src } if hook.types.get(src.0 as usize) == Some(&MirTy::Bool) => {
                        let x = v(src);
                        (*dest, self.b.ins().bxor_imm_u(x, 1))
                    }
                    MirInst::Cmp { dest, op, ty, lhs, rhs } if !ty.is_float() => {
                        let cc = match op {
                            MirCmpOp::Lt => IntCC::SignedLessThan,
                            MirCmpOp::Le => IntCC::SignedLessThanOrEqual,
                            MirCmpOp::Gt => IntCC::SignedGreaterThan,
                            MirCmpOp::Ge => IntCC::SignedGreaterThanOrEqual,
                            MirCmpOp::Eq => IntCC::Equal,
                            MirCmpOp::Ne => IntCC::NotEqual,
                            MirCmpOp::ULt => IntCC::UnsignedLessThan,
                            MirCmpOp::ULe => IntCC::UnsignedLessThanOrEqual,
                            MirCmpOp::UGt => IntCC::UnsignedGreaterThan,
                            MirCmpOp::UGe => IntCC::UnsignedGreaterThanOrEqual,
                        };
                        if let (Some(&a), Some(&b)) = (known.get(lhs), known.get(rhs)) {
                            let k = match op {
                                MirCmpOp::Lt => a < b,
                                MirCmpOp::Le => a <= b,
                                MirCmpOp::Gt => a > b,
                                MirCmpOp::Ge => a >= b,
                                MirCmpOp::Eq => a == b,
                                MirCmpOp::Ne => a != b,
                                MirCmpOp::ULt => (a as u64) < (b as u64),
                                MirCmpOp::ULe => (a as u64) <= (b as u64),
                                MirCmpOp::UGt => (a as u64) > (b as u64),
                                MirCmpOp::UGe => (a as u64) >= (b as u64),
                            };
                            known.insert(*dest, i64::from(k));
                        }
                        let c = self.b.ins().icmp(cc, v(lhs), v(rhs));
                        // A branch on it takes the compare itself, which
                        // the backend fuses with the jump.
                        flags.insert(*dest, (c, false));
                        (*dest, self.b.ins().uextend(types::I64, c))
                    }
                    MirInst::Select { dest, cond, then, els, .. } => match known.get(cond) {
                        Some(&k) => {
                            let pick = if k != 0 { then } else { els };
                            if let Some(&w) = known.get(pick) {
                                known.insert(*dest, w);
                            }
                            (*dest, v(pick))
                        }
                        None => (*dest, self.b.ins().select(v(cond), v(then), v(els))),
                    },
                    MirInst::Unary { dest, op: MirUnaryOp::Not, src } => {
                        if let Some(&k) = known.get(src) {
                            known.insert(*dest, i64::from(k == 0));
                        }
                        if let Some(&(c, not)) = flags.get(src) {
                            flags.insert(*dest, (c, !not));
                        }
                        (*dest, self.b.ins().bxor_imm_u(v(src), 1))
                    }
                    MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. } => {
                        let a: Vec<_> = args.iter().map(v).collect();
                        let unit = |this: &mut Self| this.b.ins().iconst(types::I64, 0);
                        let x = match *native_id {
                            common::MEM_HEAP_ID => {
                                let cx = self.cx();
                                self.b.ins().load(types::I64, t, cx, NATIVE_CTX_HEAP)
                            }
                            common::MEM_SHARES_ID => {
                                known.insert(*dest, i64::from(self.plan.shares));
                                self.b.ins().iconst(types::I64, i64::from(self.plan.shares))
                            }
                            common::MEM_CYCLIC_ID => {
                                let marks = i64::from(self.plan.cycles && !self.calm_count);
                                known.insert(*dest, marks);
                                self.b.ins().iconst(types::I64, marks)
                            }
                            common::MEM_LOAD8_ID => self.b.ins().uload8(types::I64, t, a[0], 0),
                            common::MEM_LOAD16_ID => self.b.ins().uload16(types::I64, t, a[0], 0),
                            common::MEM_LOAD32_ID => self.b.ins().uload32(t, a[0], 0),
                            // Concurrent slab readers pair with the writer's publishing CAS.
                            common::MEM_LOAD64_ID if matches!(hook.name.as_str(), "mem::slab::chunk_of" | "mem::slab::publish" | "mem::slab::unlink_chunk") =>
                                self.b.ins().atomic_load(types::I64, t, a[0]),
                            common::MEM_LOAD64_ID => self.b.ins().load(types::I64, t, a[0], 0),
                            common::MEM_STORE8_ID => {
                                self.b.ins().istore8(t, a[1], a[0], 0);
                                unit(self)
                            }
                            common::MEM_STORE16_ID => {
                                self.b.ins().istore16(t, a[1], a[0], 0);
                                unit(self)
                            }
                            common::MEM_STORE32_ID => {
                                self.b.ins().istore32(t, a[1], a[0], 0);
                                unit(self)
                            }
                            common::MEM_STORE64_ID => {
                                self.b.ins().store(t, a[1], a[0], 0);
                                unit(self)
                            }
                            common::NUM_WRAPPING_ADD_ID | common::NUM_WRAPPING_SUB_ID | common::NUM_WRAPPING_MUL_ID => {
                                if let (Some(&x), Some(&y)) = (known.get(&args[0]), known.get(&args[1])) {
                                    let k = match *native_id {
                                        common::NUM_WRAPPING_ADD_ID => x.wrapping_add(y),
                                        common::NUM_WRAPPING_SUB_ID => x.wrapping_sub(y),
                                        _ => x.wrapping_mul(y),
                                    };
                                    known.insert(*dest, k);
                                }
                                match *native_id {
                                    common::NUM_WRAPPING_ADD_ID => self.b.ins().iadd(a[0], a[1]),
                                    common::NUM_WRAPPING_SUB_ID => self.b.ins().isub(a[0], a[1]),
                                    _ => self.b.ins().imul(a[0], a[1]),
                                }
                            }
                            common::NUM_MUL_FITS_ID => {
                                let (_, over) = self.b.ins().smul_overflow(a[0], a[1]);
                                let fits = self.b.ins().icmp_imm_s(IntCC::Equal, over, 0);
                                self.b.ins().uextend(types::I64, fits)
                            }
                            common::NUM_WRAPPING_NEG_ID => self.b.ins().ineg(a[0]),
                            common::MEM_COUNTERS_ID | common::MEM_BUMPS_ID => {
                                let at = if *native_id == common::MEM_COUNTERS_ID { NATIVE_CTX_ALLOC_COUNTS } else { NATIVE_CTX_ALLOC_BUMPS };
                                let cx = self.cx();
                                self.b.ins().load(types::I64, t, cx, at)
                            }
                            common::MEM_LAYOUT_ID => {
                                let Some(&k) = known.get(&args[0]) else {
                                    panic!("hook {}: mem::raw::layout takes a constant", hook.name)
                                };
                                let x = layout_value(k);
                                known.insert(*dest, x);
                                self.b.ins().iconst(types::I64, x)
                            }
                            common::MEM_COUNT_SHARED_ID => {
                                let cx = self.cx();
                                self.b.ins().call(self.rc, &[cx, a[0], a[1]]);
                                unit(self)
                            }
                            common::MEM_RELEASE_LAST_ID => {
                                let cx = self.cx();
                                self.b.ins().call(self.rc_last, &[cx, a[0]]);
                                unit(self)
                            }
                            common::MEM_RELEASE_TREE_ID => {
                                let cx = self.cx();
                                self.b.ins().call(self.rc_tree, &[cx, a[0]]);
                                unit(self)
                            }
                            // The runtime's release: `typed` 1 is
                            // `coil_native_rc`'s three (a slot start at its
                            // last owner), 0 its plain decrement.
                            common::MEM_RELEASE_WORD_ID => {
                                let cx = self.cx();
                                let how = match known.get(&args[1]) {
                                    Some(1) => self.b.ins().iconst(types::I64, 3),
                                    Some(_) => self.b.ins().iconst(types::I64, 1),
                                    None => {
                                        let typed = self.b.ins().ishl_imm_u(a[1], 1);
                                        self.b.ins().bor_imm_u(typed, 1)
                                    }
                                };
                                self.b.ins().call(self.rc, &[cx, a[0], how]);
                                unit(self)
                            }
                            common::MEM_CAS64_ID => self.b.ins().atomic_cas(t, a[0], a[1], a[2]),
                            common::MEM_FETCH_ADD64_ID => self.b.ins().atomic_rmw(types::I64, t, AtomicRmwOp::Add, a[0], a[1]),
                            // A region's next chunk and OS pages: the
                            // runtime's host call, on the words in a stack
                            // slot.
                            common::MEM_COPY_ID | common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID | common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID if compiler::macros::STACK_HOOKS.contains(&hook.name.as_str()) || compiler::macros::SLAB_HOOKS.contains(&hook.name.as_str()) => {
                                // A stack can outlive the heap. Its context is the OS page
                                // callback itself, including when freeing a parked fiber.
                                let mut sig = Signature::new(self.c_conv);
                                sig.params.extend((0..4).map(|_| AbiParam::new(types::I64)));
                                sig.returns.push(AbiParam::new(types::I64));
                                let sig = self.b.import_signature(sig);
                                let id = self.b.ins().iconst(types::I64, i64::from(*native_id));
                                let zero = self.b.ins().iconst(types::I64, 0);
                                let mut args = [id, zero, zero, zero];
                                args[1..][..a.len()].copy_from_slice(&a);
                                let provider = if compiler::macros::SLAB_HOOKS.contains(&hook.name.as_str()) {
                                    // The slab also passes its stock entry to the page provider.
                                    if *native_id != common::MEM_COPY_ID && *native_id != common::MEM_HOST_RESIZE_ID {
                                        assert!(a.len() <= 2);
                                        args[3] = self.b.ins().load(types::I64, t, self.ctx, 8);
                                    }
                                    self.b.ins().load(types::I64, t, self.ctx, 0)
                                } else {
                                    self.ctx
                                };
                                let call = self.b.ins().call_indirect(sig, provider, &args);
                                self.b.inst_results(call)[0]
                            }
                            common::MEM_REGION_REFILL_ID | common::MEM_OS_MAP_ID..=common::MEM_OS_PAGE_SIZE_ID => {
                                let MirInst::HostInvoke { layout, .. } = inst else { unreachable!() };
                                let slot = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(cranelift_codegen::ir::StackSlotKind::ExplicitSlot, (8 * a.len()) as u32, 3));
                                for (k, &x) in a.iter().enumerate() {
                                    self.b.ins().stack_store(types::I64, x, slot, (8 * k) as i32);
                                }
                                let p = self.b.ins().stack_addr(types::I64, slot, 0);
                                let fp = self.b.ins().iconst(types::I64, i64::from(*native_id));
                                let lay = self.b.ins().iconst(types::I64, i64::from(*layout));
                                let n = self.b.ins().iconst(types::I64, a.len() as i64);
                                let cx = self.cx();
                                let host = self.host_families.get(native_id).copied().unwrap_or(self.host);
                                let call = self.b.ins().call(host, &[cx, fp, lay, p, n]);
                                self.b.inst_results(call)[0]
                            }
                            id => panic!("hook {}: host native {id} is not a hook's", hook.name),
                        };
                        (*dest, x)
                    }
                    // The runtime written in Coil ([`define_runtime`]): its
                    // functions and C functions are direct calls; the
                    // statics an extern call reads its handle from are
                    // never read.
                    MirInst::Call { dest, dest_hi: None, target, args, .. } if self.rt_calls.contains_key(target) => {
                        let (callee, word) = self.rt_calls[target];
                        let a: Vec<_> = args.iter().map(v).collect();
                        let call = self.b.ins().call(callee, &a);
                        let x = if word { self.b.inst_results(call)[0] } else { self.b.ins().iconst(types::I64, 0) };
                        (*dest, x)
                    }
                    MirInst::ExternCall { dest, sig, args } if self.rt_indirect.contains_key(&sig.symbol) => {
                        let a: Vec<_> = args[3..].iter().map(v).collect();
                        let call = self.b.ins().call_indirect(self.rt_indirect[&sig.symbol], a[0], &a[1..]);
                        (*dest, self.b.inst_results(call)[0])
                    }
                    MirInst::ExternCall { dest, sig, .. } if self.rt_data.contains_key(&sig.symbol) => {
                        (*dest, self.b.ins().symbol_value(types::I64, self.rt_data[&sig.symbol]))
                    }
                    MirInst::ExternCall { dest, sig, .. } if sig.symbol.starts_with(RT_CODE) => {
                        (*dest, self.b.ins().func_addr(types::I64, self.c_calls[&sig.symbol].0))
                    }
                    MirInst::ExternCall { dest, sig, args } if rt_builtin(&sig.symbol) => {
                        let a: Vec<_> = args[3..].iter().map(v).collect();
                        (*dest, self.rt_op(&sig.symbol, &a))
                    }
                    MirInst::ExternCall { dest, sig, args } if self.c_calls.contains_key(&sig.symbol) => {
                        let (callee, word) = self.c_calls[&sig.symbol];
                        let a: Vec<_> = args[3..].iter().map(v).collect();
                        let call = self.b.ins().call(callee, &a);
                        let x = if word { self.b.inst_results(call)[0] } else { self.b.ins().iconst(types::I64, 0) };
                        (*dest, x)
                    }
                    MirInst::LoadStatic { dest, .. } if !self.c_calls.is_empty() || hook.name.starts_with("coil_rt::") => (*dest, self.b.ins().iconst(types::I64, 0)),
                    other => panic!("hook {}: {other:?} is not a hook's", hook.name),
                };
                vals.insert(out.0, out.1);
            }
            // The phi arguments a jump from this block to `to` passes.
            let edge = |vals: &HashMap<ValueId, cranelift_codegen::ir::Value>, to: BlockId| -> Vec<cranelift_codegen::ir::BlockArg> {
                phis.get(&to)
                    .into_iter()
                    .flatten()
                    .map(|(_, args)| {
                        let (_, from) = args.iter().find(|(b, _)| *b == bb.id).expect("a phi names each predecessor");
                        vals[from].into()
                    })
                    .collect()
            };
            match bb.term.as_ref().expect("a hook block ends") {
                Terminator::Jump { dest } => {
                    let args = edge(&vals, *dest);
                    self.b.ins().jump(blocks[dest], &args);
                }
                Terminator::Br { cond, taken, not_taken } => match known.get(cond) {
                    Some(&k) => {
                        let to = if k != 0 { *taken } else { *not_taken };
                        let args = edge(&vals, to);
                        self.b.ins().jump(blocks[&to], &args);
                    }
                    None => {
                        let (ta, na) = (edge(&vals, *taken), edge(&vals, *not_taken));
                        match flags.get(cond) {
                            Some(&(c, false)) => self.b.ins().brif(c, blocks[taken], &ta, blocks[not_taken], &na),
                            Some(&(c, true)) => self.b.ins().brif(c, blocks[not_taken], &na, blocks[taken], &ta),
                            None => self.b.ins().brif(vals[cond], blocks[taken], &ta, blocks[not_taken], &na),
                        };
                    }
                },
                Terminator::Return { lo, .. } => match (lo, ret) {
                    (Some(r), true) if zero.is_some() && known.get(r) == Some(&0) => {
                        self.b.ins().jump(zero.expect("a zero exit"), &[]);
                    }
                    (Some(r), true) => {
                        self.b.ins().jump(join, &[vals[r].into()]);
                    }
                    _ => {
                        self.b.ins().jump(join, &[]);
                    }
                },
                other => panic!("hook {}: {other:?} is not a hook's", hook.name),
            }
        }
        self.b.switch_to_block(join);
        ret.then(|| self.b.block_params(join)[0])
    }

    fn product_slot(&mut self, o: cranelift_codegen::ir::Value, index: u32, store: bool) -> (Block, Block) {
        let (fast, slow, _) = self.product_slot_view(o, index, store);
        (fast, slow)
    }

    /// [`Self::product_slot`] of the object `obj` (word `o`): through its
    /// view ([`Self::product_views`]) when it has one, which the in-place
    /// test fills for the next access when it is not taken yet, or through
    /// what an earlier read in the block found ([`Self::block_views`]).
    fn field_slot(&mut self, obj: ValueId, o: cranelift_codegen::ir::Value, index: u32, store: bool) -> (Block, Block) {
        // An instance's view a read took: every slot the body reaches is
        // in it. The other way is never taken.
        if let (Some(&(ptr, _)), true) = (self.product_views.get(&obj), self.fixed_now.contains(&obj)) {
            let (fast, slow) = (self.b.create_block(), self.b.create_block());
            self.b.append_block_param(fast, types::I64);
            let p = self.b.use_var(ptr);
            let at = self.b.ins().iadd_imm_s(p, i64::from(index) * 8);
            let yes = self.b.ins().iconst(types::I8, 1);
            self.b.ins().brif(yes, fast, &[at.into()], slow, &[]);
            self.b.set_cold_block(slow);
            return (fast, slow);
        }
        // An instance's view is taken only with every slot the body
        // reaches ([`Self::fixed_views`]).
        let need = self.fixed_views.get(&obj).map_or(index, |&hi| hi.max(index));
        let Some(&(ptr, len)) = self.product_views.get(&obj) else {
            if let Some(&(p, n)) = self.block_views.get(&obj) {
                let (fast, slow) = (self.b.create_block(), self.b.create_block());
                self.b.append_block_param(fast, types::I64);
                let has = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, i64::from(index));
                let at = self.b.ins().iadd_imm_s(p, i64::from(index) * 8);
                self.b.ins().brif(has, fast, &[at.into()], slow, &[]);
                return (fast, slow);
            }
            let (fast, slow, view) = self.product_slot_view(o, index, store);
            // Only a read's: its other way bails, so the rest of the block
            // is reached through `fast`, where the view is defined.
            if !store {
                self.block_views.insert(obj, view);
            }
            return (fast, slow);
        };
        let (have, take, fast) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.append_block_param(fast, types::I64);
        let n = self.b.use_var(len);
        let has = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, n, i64::from(index));
        self.b.ins().brif(has, have, &[], take, &[]);
        self.b.switch_to_block(have);
        let p = self.b.use_var(ptr);
        let at = self.b.ins().iadd_imm_s(p, i64::from(index) * 8);
        self.b.ins().jump(fast, &[at.into()]);
        self.b.switch_to_block(take);
        let (found, slow, (vp, vn)) = self.product_slot_view_with(o, index, need, store);
        self.b.switch_to_block(found);
        self.b.def_var(ptr, vp);
        self.b.def_var(len, vn);
        let at = self.b.block_params(found)[0];
        self.b.ins().jump(fast, &[at.into()]);
        (fast, slow)
    }

    /// [`Self::product_slot`], with the object's `(pointer, length)` of
    /// its slot words as well, defined where `fast` is entered.
    fn product_slot_view(
        &mut self,
        o: cranelift_codegen::ir::Value,
        index: u32,
        store: bool,
    ) -> (Block, Block, (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)) {
        self.product_slot_view_with(o, index, index, store)
    }

    /// [`Self::product_slot_view`] of slot `index`, which takes the view
    /// only when it has slot `need` (at least `index`) too.
    fn product_slot_view_with(
        &mut self,
        o: cranelift_codegen::ir::Value,
        index: u32,
        need: u32,
        store: bool,
    ) -> (Block, Block, (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)) {
        let l = PRODUCT_SLOTS;
        let flags = MemFlagsData::trusted();
        let (fast, slow) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(fast, types::I64);
        let (kind, storage, inline, spill_test, spill, check) =
            (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.append_block_param(check, types::I64);
        self.b.append_block_param(check, types::I64);
        self.b.ins().brif(o, kind, &[], slow, &[]);
        self.b.switch_to_block(kind);
        let k = self.b.ins().uload8(types::I64, flags, o, l.kind_at as i32);
        if store {
            let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
            self.b.ins().brif(is, storage, &[], slow, &[]);
        } else {
            // The two kinds differ in one bit: one test for both.
            let bit = l.kind ^ l.enum_kind;
            let either = if bit.is_power_of_two() {
                let k = self.b.ins().band_imm_u(k, i64::from(!bit));
                self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind & !bit))
            } else {
                let is = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.kind));
                let is_enum = self.b.ins().icmp_imm_s(IntCC::Equal, k, i64::from(l.enum_kind));
                self.b.ins().bor(is, is_enum)
            };
            self.b.ins().brif(either, storage, &[], slow, &[]);
        }
        self.b.switch_to_block(storage);
        let tag = self.b.ins().uload8(types::I64, flags, o, l.storage_at as i32);
        let is_inline = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.inline_tag));
        self.b.ins().brif(is_inline, inline, &[], spill_test, &[]);
        self.b.switch_to_block(inline);
        let len = self.b.ins().uload8(types::I64, flags, o, l.inline_len_at as i32);
        let ptr = self.b.ins().iadd_imm_s(o, i64::from(l.inline_slots_at));
        self.b.ins().jump(check, &[ptr.into(), len.into()]);
        self.b.switch_to_block(spill_test);
        let is_spill = self.b.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(l.spill_tag));
        self.b.ins().brif(is_spill, spill, &[], slow, &[]);
        self.b.switch_to_block(spill);
        let ptr = self.b.ins().load(types::I64, flags, o, l.spill_ptr_at as i32);
        let len = self.b.ins().load(types::I64, flags, o, l.spill_len_at as i32);
        self.b.ins().jump(check, &[ptr.into(), len.into()]);
        self.b.switch_to_block(check);
        let (ptr, len) = (self.b.block_params(check)[0], self.b.block_params(check)[1]);
        let has = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, len, i64::from(need));
        let at = self.b.ins().iadd_imm_s(ptr, i64::from(index) * 8);
        self.b.ins().brif(has, fast, &[at.into()], slow, &[]);
        (fast, slow, (ptr, len))
    }

    /// Address of `array[i]` in its view.
    fn element(&mut self, array: ValueId, i: cranelift_codegen::ir::Value) -> cranelift_codegen::ir::Value {
        let ptr = self.views[&array].ptr;
        let p = self.b.use_var(ptr);
        let off = self.b.ins().ishl_imm_u(i, 3);
        self.b.ins().iadd(p, off)
    }

    /// Define `v` from a word read out of the heap: a `bool` word is
    /// true when its low byte is `1`, as `Value::as_bool` reads it.
    fn set_word(&mut self, f: &MirFunc, v: ValueId, w: cranelift_codegen::ir::Value) {
        let w = if ty_of(f, v) == MirTy::Bool {
            let low = self.b.ins().band_imm_u(w, 0xff);
            let t = self.b.ins().icmp_imm_s(IntCC::Equal, low, 1);
            self.b.ins().uextend(types::I64, t)
        } else {
            w
        };
        self.set(f, v, w);
    }

    fn ibin(&mut self, op: MirBinOp, a: cranelift_codegen::ir::Value, c: cranelift_codegen::ir::Value) -> Result<cranelift_codegen::ir::Value, String> {
        Ok(match op {
            MirBinOp::Add => {
                let (r, of) = self.b.ins().sadd_overflow(a, c);
                self.bail_if(of, TRAP_OVERFLOW);
                r
            }
            MirBinOp::Sub => {
                let (r, of) = self.b.ins().ssub_overflow(a, c);
                self.bail_if(of, TRAP_OVERFLOW);
                r
            }
            MirBinOp::Mul => {
                let (r, of) = self.b.ins().smul_overflow(a, c);
                self.bail_if(of, TRAP_OVERFLOW);
                r
            }
            MirBinOp::Div => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                self.bail_if(z, TRAP_DIV_ZERO);
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, c, -1);
                let min = self.b.ins().icmp_imm_s(IntCC::Equal, a, i64::MIN);
                let both = self.b.ins().band(m1, min);
                self.bail_if(both, TRAP_OVERFLOW);
                self.b.ins().sdiv(a, c)
            }
            MirBinOp::Rem => {
                let z = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                self.bail_if(z, TRAP_DIV_ZERO);
                // `x % -1` is 0 (and `srem` would trap on `MIN % -1`).
                let m1 = self.b.ins().icmp_imm_s(IntCC::Equal, c, -1);
                let one = self.b.ins().iconst(types::I64, 1);
                let safe = self.b.ins().select(m1, one, c);
                let r = self.b.ins().srem(a, safe);
                let zero = self.b.ins().iconst(types::I64, 0);
                self.b.ins().select(m1, zero, r)
            }
            MirBinOp::BitAnd => self.b.ins().band(a, c),
            MirBinOp::BitOr => self.b.ins().bor(a, c),
            MirBinOp::Xor => self.b.ins().bxor(a, c),
            MirBinOp::Shl | MirBinOp::Shr => {
                let out = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, c, 64);
                self.bail_if(out, TRAP_SHIFT);
                if op == MirBinOp::Shl { self.b.ins().ishl(a, c) } else { self.b.ins().sshr(a, c) }
            }
            MirBinOp::Pow => {
                let slot = self.b.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                    cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                    8,
                    3,
                ));
                let out = self.b.ins().stack_addr(types::I64, slot, 0);
                let call = self.b.ins().call(self.ipow, &[a, c, out]);
                let code = self.b.inst_results(call)[0];
                let neg = self.b.ins().icmp_imm_s(IntCC::Equal, code, TRAP_NEGATIVE_EXPONENT as i64);
                self.bail_if(neg, TRAP_NEGATIVE_EXPONENT);
                self.bail_if(code, TRAP_OVERFLOW);
                self.b.ins().stack_load(types::I64, types::I64, slot, 0)
            }
        })
    }

    fn fbin(&mut self, op: MirBinOp, a: cranelift_codegen::ir::Value, c: cranelift_codegen::ir::Value) -> Result<cranelift_codegen::ir::Value, String> {
        Ok(match op {
            MirBinOp::Add => self.b.ins().fadd(a, c),
            MirBinOp::Sub => self.b.ins().fsub(a, c),
            MirBinOp::Mul => self.b.ins().fmul(a, c),
            MirBinOp::Div => self.b.ins().fdiv(a, c),
            MirBinOp::Rem | MirBinOp::Pow => {
                let f = if op == MirBinOp::Rem { self.fmod } else { self.powf };
                let call = self.b.ins().call(f, &[a, c]);
                self.b.inst_results(call)[0]
            }
            _ => return Err("float bit op".into()),
        })
    }

    /// On an edge from outside a loop into it, take again each view the
    /// loop reads that an op before it may have dropped ([`loop_refills`]).
    fn edge_refills(&mut self, f: &MirFunc, from: BlockId, to: BlockId) {
        let Some((body, arrays)) = self.loop_refills.get(&to) else {
            return;
        };
        if body.contains(&from) {
            return;
        }
        let mut arrays: Vec<ValueId> = arrays.iter().copied().filter(|a| self.maybe_dropped.contains(a)).collect();
        arrays.sort_unstable();
        for array in arrays {
            self.ensure_view(f, array);
        }
    }

    /// A branch that only picks values for a join's φs: each successor is
    /// the join or an empty block that `here` alone jumps to and that jumps
    /// to the join, and the join's φs are numbers (no view, nor a loop's
    /// entry to take views on). Then the φs take a select of the two
    /// values and `here` jumps to the join (#3099): `if v < x { x = v; }`
    /// has no branch around a move. A select waits for its condition where
    /// a predicted branch does not, so a double φ only takes one that picks
    /// one of the two values the condition compares (a min or a max, as C
    /// compilers make one); an int or bool φ takes any (a `cmov`). Returns
    /// the join and its predecessor on the taken and on the other path.
    fn pick(&self, f: &MirFunc, preds: &[Vec<BlockId>], here: BlockId, cond: ValueId, taken: BlockId, not_taken: BlockId) -> Option<(BlockId, BlockId, BlockId)> {
        if self.stops.is_some() {
            return None;
        }
        let block = |id: BlockId| f.blocks.get(id.index());
        // An empty block only `here` enters, and where it goes.
        let arm = |id: BlockId| {
            let b = block(id)?;
            let Some(Terminator::Jump { dest }) = b.term else { return None };
            let only_here = preds[id.index()] == [here];
            (b.insts.is_empty() && only_here && dest != id).then_some(dest)
        };
        let (join, from_t, from_n) = match (arm(taken), arm(not_taken)) {
            (Some(j), _) if j == not_taken => (j, taken, here),
            (_, Some(j)) if j == taken => (j, here, not_taken),
            (Some(a), Some(b)) if a == b => (a, taken, not_taken),
            _ => return None,
        };
        if join == here || self.loop_refills.contains_key(&join) {
            return None;
        }
        let jb = block(join)?;
        let compared = block(here)?.insts.iter().find_map(|i| match i {
            MirInst::Cmp { dest, lhs, rhs, .. } if *dest == cond => Some((*lhs, *rhs)),
            _ => None,
        });
        let picks = |args: &[(BlockId, ValueId)]| {
            let arg = |p: BlockId| args.iter().find(|(q, _)| *q == p).map(|(_, v)| *v);
            match (arg(from_t), arg(from_n), compared) {
                (Some(t), Some(n), _) if t == n => true,
                (Some(t), Some(n), Some((a, b))) => (t, n) == (a, b) || (t, n) == (b, a),
                _ => false,
            }
        };
        let numbers = jb.insts.iter().filter(|i| i.is_phi()).all(|i| match i {
            MirInst::Phi { dest, .. } if self.views.contains_key(dest) || self.lane_views.contains_key(dest) => false,
            MirInst::Phi { ty: MirTy::I64 | MirTy::Bool, .. } => true,
            MirInst::Phi { ty: MirTy::F64, args, .. } => picks(args),
            _ => false,
        });
        numbers.then_some((join, from_t, from_n))
    }

    /// Assign the φs of `to` for the edge from `from`.
    fn edge_phis(&mut self, f: &MirFunc, from: BlockId, to: BlockId) -> Result<(), String> {
        self.edge_refills(f, from, to);
        let blk = f.blocks.get(to.index()).ok_or("missing block")?;
        let mut moves = Vec::new();
        for inst in &blk.insts {
            if let MirInst::Phi { dest, args, .. } = inst {
                let (_, v) = args.iter().find(|(p, _)| *p == from).ok_or("φ without this edge")?;
                moves.push((*dest, *v));
            }
        }
        // Preserve the packed value on both edges of an accumulator.
        // Read before defining any destination (parallel phi moves).
        let mut packed = Vec::new();
        if !self.vector_phis.is_empty() {
            for pair in moves.windows(2) {
                let [(lo, a), (hi, b)] = pair else { unreachable!() };
                if let Some(&var) = self.vector_phis.get(&(*lo, *hi)) {
                    packed.push((var, self.pair_value(f, *a, *b)));
                }
            }
        }
        for (var, value) in packed {
            self.b.def_var(var, value);
        }
        // Read every source first: one φ may read another φ of this block.
        let vals: Vec<_> = moves.iter().map(|&(_, v)| self.get(f, v)).collect();
        // A viewed φ takes its source's word view along the edge (no
        // runtime call per iteration); with none, its view is taken at its
        // first access ([`drop_transfer`] marks it maybe dropped).
        let mut view_moves = Vec::new();
        for &(dest, v) in &moves {
            let Some(&to) = self.views.get(&dest) else { continue };
            let from = match self.views.get(&v) {
                Some(&s) => [s.ok, s.ptr, s.words, s.bytes, s.singles].map(|x| self.b.use_var(x)),
                None => {
                    let unknown = self.b.ins().iconst(types::I64, VIEW_UNKNOWN);
                    let zero = self.b.ins().iconst(types::I64, 0);
                    [unknown, zero, zero, zero, zero]
                }
            };
            view_moves.push((to, from));
        }
        // A `float32` φ takes its source's single along the edge.
        let single_moves: Vec<_> = moves
            .iter()
            .filter_map(|&(dest, v)| self.single_var(dest).map(|var| (var, v)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(var, v)| (var, self.single_of(f, v)))
            .collect();
        for ((dest, _), x) in moves.into_iter().zip(vals) {
            self.set(f, dest, x);
        }
        for (var, s) in single_moves {
            self.b.def_var(var, s);
        }
        for (to, from) in view_moves {
            for (var, x) in [to.ok, to.ptr, to.words, to.bytes, to.singles].into_iter().zip(from) {
                self.b.def_var(var, x);
            }
        }
        Ok(())
    }

    /// Emit the selects for a diamond recognized by `pick`.
    fn emit_pick(&mut self, f: &MirFunc, cond: ValueId, (join, from_t, from_n): (BlockId, BlockId, BlockId)) -> Result<(), String> {
        let c = self.get(f, cond);
        let blk = f.block(join);
        let mut moves = Vec::new();
        for inst in &blk.insts {
            if let MirInst::Phi { dest, args, .. } = inst {
                let arg = |p: BlockId| args.iter().find(|(q, _)| *q == p).map(|(_, v)| *v).ok_or("φ without this edge");
                moves.push((*dest, arg(from_t)?, arg(from_n)?));
            }
        }
        // Read every source first: one φ may read another φ of the join.
        let mut vals = Vec::new();
        for &(dest, t, n) in &moves {
            let x = if t == n {
                self.get(f, t)
            } else {
                let (a, b) = (self.get(f, t), self.get(f, n));
                self.b.ins().select(c, a, b)
            };
            let single = match self.single_var(dest) {
                Some(var) => {
                    let (a, b) = (self.single_of(f, t), self.single_of(f, n));
                    Some((var, if t == n { a } else { self.b.ins().select(c, a, b) }))
                }
                None => None,
            };
            vals.push((dest, x, single));
        }
        for (dest, x, single) in vals {
            self.set(f, dest, x);
            if let Some((var, s)) = single {
                self.b.def_var(var, s);
            }
        }
        let to = self.blocks[join.index()];
        self.b.ins().jump(to, &[]);
        Ok(())
    }

    fn term(&mut self, f: &MirFunc, preds: &[Vec<BlockId>], here: BlockId, t: &Terminator) -> Result<(), String> {
        match t {
            Terminator::Jump { dest } => {
                self.edge_phis(f, here, *dest)?;
                let to = self.blocks[dest.index()];
                self.b.ins().jump(to, &[]);
            }
            Terminator::Br { cond, taken, not_taken } => {
                if let Some(pick) = self.pick(f, preds, here, *cond, *taken, *not_taken) {
                    return self.emit_pick(f, *cond, pick);
                }
                let c = self.get(f, *cond);
                // On x64 a branch on a spilled flag lowers to test r,r,
                // reloading the same slot for each operand. Compare the
                // canonical boolean parameter against one instead.
                let c = if self.x64 && ty_of(f, *cond) == MirTy::Bool && f.params.contains(cond) {
                    self.b.ins().icmp_imm_s(IntCC::Equal, c, 1)
                } else {
                    c
                };
                // Branch directly to a plain arm. Keep a split edge for
                // φ moves and view refills, and at joins where loop
                // rotation needs a private target for header values.
                let [et, en] = [*taken, *not_taken].map(|dest| {
                    if dest != f.entry && preds[dest.index()] == [here] && !self.loop_refills.contains_key(&dest)
                        && !f.block(dest).insts.iter().any(MirInst::is_phi)
                    {
                        self.blocks[dest.index()]
                    } else {
                        self.b.create_block()
                    }
                });
                self.b.ins().brif(c, et, &[], en, &[]);
                for (edge, dest) in [(et, *taken), (en, *not_taken)] {
                    if edge == self.blocks[dest.index()] {
                        continue;
                    }
                    self.b.switch_to_block(edge);
                    self.edge_phis(f, here, dest)?;
                    let to = self.blocks[dest.index()];
                    self.b.ins().jump(to, &[]);
                }
            }
            Terminator::Return { lo, hi, more } => {
                self.keep_roots(f);
                if self.body_index.is_some_and(|i| self.plan.drop_polls.contains(&i)) {
                    self.at(None);
                    self.drop_poll();
                }
                let x = match lo {
                    Some(v) => self.get(f, *v),
                    None => self.b.ins().iconst(types::I64, 0),
                };
                let x = self.coerce(x, self.ret);
                if more.len() != self.ret_more.len() {
                    return Err("return width differs from the signature".into());
                }
                match (hi, self.ret_hi) {
                    (None, None) => {
                        self.leave();
                        self.b.ins().return_(&[x]);
                    }
                    (Some(h), Some(t)) => {
                        let y = self.get(f, *h);
                        let y = self.coerce(y, t);
                        let mut words = vec![x, y];
                        for (w, t) in more.iter().zip(self.ret_more.clone()) {
                            let z = self.get(f, *w);
                            words.push(self.coerce(z, t));
                        }
                        self.leave();
                        self.b.ins().return_(&words);
                    }
                    _ => return Err("return width differs from the signature".into()),
                }
            }
            Terminator::Unreachable => {
                let args = self.bail_args(TRAP_HELPER);
                self.b.ins().jump(self.bail, &args);
            }
            Terminator::JumpIfMatch { scrutinee, tag, payloads, taken, not_taken } => {
                let s = self.get(f, *scrutinee);
                let et = self.b.create_block();
                let en = self.b.create_block();
                match ty_of(f, *scrutinee) {
                    // `None` is 0 (tag 0); `Some` any other word (tag 1).
                    MirTy::NicheOpt => {
                        let none = self.b.ins().icmp_imm_s(IntCC::Equal, s, 0);
                        let (t, n) = if *tag == 0 { (et, en) } else { (en, et) };
                        self.b.ins().brif(none, t, &[], n, &[]);
                    }
                    // `Err` has the low bit set (tag 1); `Ok` is aligned (tag 0).
                    MirTy::NicheRes => {
                        let err = self.b.ins().band_imm_u(s, 1);
                        let (t, n) = if *tag == 1 { (et, en) } else { (en, et) };
                        self.b.ins().brif(err, t, &[], n, &[]);
                    }
                    _ => {
                        // A boxed enum: its tag first. On a hit, an arm of
                        // at most `ENUM_INLINE_ARITY` words knows where they
                        // are (the runtime keeps those inline, and the
                        // length is the arm's); a wider one, or a runtime
                        // that checks its objects, reads the length and
                        // leaves another width than the arm binds to the
                        // runtime.
                        let view = self.payload_views.get(scrutinee).copied();
                        let t = match self.tag_views.get(scrutinee).copied() {
                            Some(var) => self.cached_enum_tag(s, var),
                            None => self.enum_tag(s),
                        };
                        let hit = self.b.ins().icmp_imm_s(IntCC::Equal, t, i64::from(*tag));
                        let check = self.b.create_block();
                        self.b.ins().brif(hit, check, &[], en, &[]);
                        self.b.switch_to_block(check);
                        let l = PRODUCT_SLOTS;
                        if payloads.len() <= ENUM_INLINE_ARITY {
                            if let Some((vp, vn)) = view {
                                let o = self.coerce(s, types::I64);
                                let ptr = self.b.ins().iadd_imm_s(o, i64::from(l.inline_slots_at));
                                let n = self.b.ins().iconst(types::I64, payloads.len() as i64);
                                self.b.def_var(vp, ptr);
                                self.b.def_var(vn, n);
                            }
                        } else {
                            let tl = self.enum_tag_word(s, view);
                            let n = self.b.ins().ushr_imm_u(tl, 32);
                            let other = self.b.ins().icmp_imm_s(IntCC::NotEqual, n, payloads.len() as i64);
                            self.bail_if(other, TRAP_HELPER);
                        }
                        self.b.ins().jump(et, &[]);
                    }
                }
                self.b.switch_to_block(et);
                for (i, p) in payloads.iter().enumerate() {
                    let w = self.payload(f, *scrutinee, s, i as u32);
                    self.set_word(f, *p, w);
                    self.view_of(f, *p);
                }
                self.edge_phis(f, here, *taken)?;
                let to = self.blocks[taken.index()];
                self.b.ins().jump(to, &[]);
                self.b.switch_to_block(en);
                self.edge_phis(f, here, *not_taken)?;
                let to = self.blocks[not_taken.index()];
                self.b.ins().jump(to, &[]);
            }
        }
        Ok(())
    }
}

/// The variables of an array's view ([`Lower::views`]): its state
/// (`VIEW_*`, `0` for none, [`VIEW_UNKNOWN`] when dropped), the
/// pointer, and one length per kind of view. Only the length of the
/// state's kind is nonzero, so an element access checks its index against
/// one length, a single compare (#3177): `words` in a plain view, `bytes`
/// in a byte view, `singles` in a singles view.
#[derive(Clone, Copy)]
struct ViewVars {
    ok: Variable,
    ptr: Variable,
    words: Variable,
    bytes: Variable,
    singles: Variable,
}

/// A [`Lower::tag_views`] word no tag test has taken yet: no enum's tag
/// (a `u32`).
const UNKNOWN_TAG: i64 = i64::MIN;

/// The objects `f` reaches fields of (a field read, a field store, a
/// field's copy test) at two or more places, in two or more blocks or with a
/// store or a copy test among them, for [`Lower::product_views`]. Reads in
/// one block share what the first one found ([`Lower::block_views`]).
fn field_objects(f: &MirFunc) -> Vec<ValueId> {
    // Each object's blocks, places, and whether a store or a test is one.
    let mut uses: HashMap<ValueId, (HashSet<BlockId>, u32, bool)> = HashMap::default();
    for b in &f.blocks {
        for inst in &b.insts {
            let (object, write) = match inst {
                MirInst::ProductLoad { object, .. } => (*object, false),
                MirInst::HeapFieldStore { object, .. } | MirInst::Cow { src: object, unique: true, field: Some(_), .. } => (*object, true),
                _ => continue,
            };
            let u = uses.entry(object).or_default();
            u.0.insert(b.id);
            u.1 += 1;
            u.2 |= write;
        }
    }
    let mut out: Vec<_> = uses.into_iter().filter(|(_, (b, n, w))| b.len() >= 2 || *n >= 2 && *w).map(|(v, _)| v).collect();
    out.sort_unstable();
    out
}

/// The [`Lower::product_views`] objects `f` stores a field of (an
/// instance's: an enum's payload is never written) and never tests as an
/// enum, with the highest slot `f` reaches of each.
fn instance_views(f: &MirFunc, views: &HashMap<ValueId, (Variable, Variable)>) -> HashMap<ValueId, u32> {
    let mut hi: HashMap<ValueId, (u32, bool)> = HashMap::default();
    let mut enums = HashSet::default();
    for b in &f.blocks {
        for inst in &b.insts {
            let (object, slot, store) = match inst {
                MirInst::ProductLoad { object, slot, .. } => (*object, *slot, false),
                MirInst::HeapFieldStore { object, index, .. } => (*object, *index, true),
                MirInst::Cow { src, unique: true, field: Some(i), .. } => (*src, *i, false),
                MirInst::MatchPayload { scrutinee, .. } => {
                    enums.insert(*scrutinee);
                    continue;
                }
                _ => continue,
            };
            if !views.contains_key(&object) {
                continue;
            }
            let e = hi.entry(object).or_default();
            e.0 = e.0.max(slot);
            e.1 |= store;
        }
        if let Some(Terminator::JumpIfMatch { scrutinee, .. }) = &b.term {
            enums.insert(*scrutinee);
        }
    }
    hi.into_iter().filter(|(o, (_, store))| *store && !enums.contains(o)).map(|(o, (h, _))| (o, h)).collect()
}

/// Whether a way leads from block `from` (out of it) to block `to`.
fn reaches(f: &MirFunc, from: BlockId, to: BlockId) -> bool {
    let succs = |b: BlockId| f.block(b).term.as_ref().map(|t| t.succs()).unwrap_or_default();
    let mut seen: HashSet<BlockId> = HashSet::default();
    let mut work: Vec<BlockId> = succs(from).into_iter().collect();
    while let Some(b) = work.pop() {
        if b == to {
            return true;
        }
        if seen.insert(b) {
            work.extend(succs(b));
        }
    }
    false
}

/// Boxed enum values `f` reads two or more payload words of (a tag test
/// counts as one read), and never reads or writes as a class's fields:
/// the values worth a payload view.
fn payload_scrutinees(f: &MirFunc) -> Vec<ValueId> {
    let mut reads: HashMap<ValueId, u32> = HashMap::default();
    let mut fields = HashSet::default();
    for blk in &f.blocks {
        for inst in &blk.insts {
            match inst {
                MirInst::MatchPayload { scrutinee, .. } => *reads.entry(*scrutinee).or_default() += 1,
                MirInst::ProductLoad { object, .. } | MirInst::HeapFieldStore { object, .. } => {
                    fields.insert(*object);
                }
                _ => {}
            }
        }
        if let Some(Terminator::JumpIfMatch { scrutinee, .. }) = &blk.term {
            *reads.entry(*scrutinee).or_default() += 1;
        }
    }
    let mut out: Vec<_> = reads
        .into_iter()
        .filter(|&(v, n)| n >= 2 && !fields.contains(&v) && !matches!(ty_of(f, v), MirTy::NicheOpt | MirTy::NicheRes))
        .map(|(v, _)| v)
        .collect();
    out.sort_unstable();
    out
}

/// Whether every operand of scan predicate `e` names one of `streams`
/// streams or `scalars` scalars.
fn lane_expr_fits(e: &compiler::native_mir::LaneExpr, streams: usize, scalars: usize) -> bool {
    use compiler::native_mir::{LaneExpr, LaneVal};
    let fits = |v: &LaneVal| match *v {
        LaneVal::Stream(k) => usize::from(k) < streams,
        LaneVal::Scalar(k) => usize::from(k) < scalars,
    };
    match e {
        LaneExpr::Const(_) => true,
        LaneExpr::Cmp { lhs, rhs, .. } => fits(lhs) && fits(rhs),
        LaneExpr::And(a, b) | LaneExpr::Or(a, b) => lane_expr_fits(a, streams, scalars) && lane_expr_fits(b, streams, scalars),
        LaneExpr::Not(a) => lane_expr_fits(a, streams, scalars),
    }
}

/// Whether a `from_bytes` / `from_bytes_take` call returns its result in
/// the niche layout, so a short ASCII one can be made in place
/// ([`Lower::string_from_bytes_in_place`]).
fn string_from_bytes_in_place_fits(native_id: u16, layout: u8, args: &[ValueId]) -> bool {
    (native_id == common::FROM_BYTES_ID || native_id == common::FROM_BYTES_TAKE_ID)
        && args.len() == 1
        && common::host_layout_base(u32::from(layout)) == common::HOST_ENUM_LAYOUT_RESULT_NICHE
        && !std::env::var_os("COIL_NATIVE_INLINE_ALLOC").is_some_and(|v| v == "0")
}

/// Whether a `HostInvoke` is a `string_slice_bytes` whose `Ok` result is
/// its string's word (a niche result) that native code may make in place
/// (`Lower::slice_in_place`; `COIL_NATIVE_INLINE_ALLOC=0` turns it off).
fn slice_in_place_fits(native_id: u16, layout: u8, args: &[ValueId]) -> bool {
    native_id == common::STRING_SLICE_BYTES_ID
        && args.len() == 3
        && common::host_layout_base(u32::from(layout)) == common::HOST_ENUM_LAYOUT_RESULT_NICHE
        && !std::env::var_os("COIL_NATIVE_INLINE_ALLOC").is_some_and(|v| v == "0")
}

/// A phi of a counting hook ([`Lower::emit_hook`]): its value and its
/// argument from each predecessor.
type HookPhi = (ValueId, Vec<(BlockId, ValueId)>);

/// Unwind homes start zero and are cleared before their count is lost.
/// A counted word alone is insufficient: mixed payloads can be scalar.
/// Admit only slots whose *every* store is null or a typed heap word.
fn exact_counted_homes(f: &MirFunc) -> u64 {
    let Some(mut mask) = f.counted_homes() else { return 0 };
    if mask == 0 || f.opaque_words { return 0 }
    let instructions = || f.blocks.iter().flat_map(|b| &b.insts);
    let known: HashSet<_> = instructions().filter_map(|inst| match inst {
        MirInst::Const { dest, c: MirConst::I64(0) } => Some(*dest),
        MirInst::Cast { dest, kind: MirCastKind::Word, src, .. } if counted_inline(ty_of(f, *src)) => Some(*dest),
        _ => None,
    }).collect();
    let mut written = 0;
    for inst in instructions() {
        if let MirInst::HomeStore { home, value, .. } = inst
            && usize::from(*home) < f.homes.len() && *home < 64
        {
            written |= 1u64 << home;
            if !known.contains(value) && !counted_inline(ty_of(f, *value)) {
                mask &= !(1u64 << home);
            }
        }
    }
    mask & written
}

/// Whether a word of type `t` is an object or null by its type, so native
/// code counts it through the hooks in place ([`Lower::emit_hook`]).
fn counted_inline(t: MirTy) -> bool {
    matches!(t, MirTy::HeapRef | MirTy::NicheOpt | MirTy::NicheRes)
}

/// The copy-on-write uniques of `f` (of a word, not a field) whose result
/// the frame increments and whose source it decrements later in the block,
/// with nothing between that may unwind or reads the source but to clear
/// it: the source's owner moves to the result. Returns them and the
/// `RcInc` / `RcDec` dests that count them ([`Lower::cow_moved`]).
fn cow_moves(f: &MirFunc) -> (HashSet<ValueId>, HashSet<ValueId>) {
    let (mut moved, mut counts) = (HashSet::default(), HashSet::default());
    for b in &f.blocks {
        for (j, inst) in b.insts.iter().enumerate() {
            let MirInst::Cow { dest, src, unique: true, field: None } = inst else { continue };
            if !counted_inline(ty_of(f, *src)) {
                continue;
            }
            let mut names = vec![*dest];
            let (mut inc, mut dec) = (None, None);
            for later in &b.insts[j + 1..] {
                match later {
                    MirInst::RcInc { dest: d, src: s, guard: None } if inc.is_none() && names.contains(s) => inc = Some(*d),
                    MirInst::RcDec { dest: d, src: s, guard: None } if s == src => {
                        dec = Some(*d);
                        break;
                    }
                    MirInst::Cast { dest: d, src: s, kind: MirCastKind::Word, .. } | MirInst::GcBarrier { dest: d, object: s, .. } if names.contains(s) => names.push(*d),
                    MirInst::ClearWord { value, .. } if value == src => {}
                    MirInst::Const { .. } | MirInst::HomeStore { .. } | MirInst::RcInc { .. } | MirInst::Cast { .. } | MirInst::ClearWord { .. }
                        if !later.operands().contains(src) => {}
                    _ => break,
                }
            }
            if let (Some(i), Some(d)) = (inc, dec) {
                moved.insert(*dest);
                counts.insert(i);
                counts.insert(d);
            }
        }
    }
    (moved, counts)
}

/// Word `i` of an inline object's header image, with the count of one
/// owner in when `born` (the count is a `u32` in the header's first words).
fn born_image(img: u64, i: usize, born: bool, born_count: u32, traced: bool) -> u64 {
    let at = HEADER_COUNT_OFFSET as usize;
    if i != at / 8 {
        return img;
    }
    let shift = 8 * (at % 8);
    if born_count != 0 {
        // An object no count change touches: its count is the immortal one,
        // whoever owns it.
        let img = (img & !(u64::from(u32::MAX) << shift)) | (u64::from(born_count) << shift);
        // And the tracing collector's to free.
        const _: () = assert!(TRACED_BYTE / 8 == HEADER_COUNT_OFFSET as usize / 8);
        let t = 8 * (TRACED_BYTE % 8);
        return if traced { (img & !(0xffu64 << t)) | (u64::from(TRACED) << t) } else { img };
    }
    if born { img + (1u64 << shift) } else { img }
}

/// The new objects of `f` the frame increments in the same block right
/// after they are made, before anything else reads them or may unwind: an
/// allocation, or a short string slice or `from_bytes` the backend may
/// make in place. Returns them and the `RcInc` dests that count them, which
/// the making writes in ([`Lower::born`]).
fn born_owned(f: &MirFunc) -> (HashSet<ValueId>, HashSet<ValueId>) {
    let (mut born, mut incs) = (HashSet::default(), HashSet::default());
    for b in &f.blocks {
        for (j, inst) in b.insts.iter().enumerate() {
            let d = match inst {
                MirInst::Alloc { dest, .. } | MirInst::AllocAt { dest, .. } => *dest,
                MirInst::HostInvoke { dest, dest_hi: None, native_id, layout, args }
                    if slice_in_place_fits(*native_id, *layout, args) || string_from_bytes_in_place_fits(*native_id, *layout, args) =>
                {
                    *dest
                }
                _ => continue,
            };
            // The object's names: its own word and copies of it.
            let mut names = vec![d];
            for later in &b.insts[j + 1..] {
                match later {
                    MirInst::RcInc { dest, src, guard: None } if names.contains(src) => {
                        born.insert(d);
                        incs.insert(*dest);
                        break;
                    }
                    MirInst::Cast { dest, src, kind: MirCastKind::Word, .. } | MirInst::GcBarrier { dest, object: src, .. } if names.contains(src) => names.push(*dest),
                    MirInst::Const { .. } | MirInst::HomeStore { .. } | MirInst::RcInc { .. } | MirInst::RcDec { .. } | MirInst::Cast { .. }
                        if !later.operands().iter().any(|o| names.contains(o)) => {}
                    _ => break,
                }
            }
        }
    }
    (born, incs)
}


/// The Cranelift condition of an `int` compare.
fn int_cc(op: MirCmpOp) -> IntCC {
    match op {
        MirCmpOp::Lt => IntCC::SignedLessThan,
        MirCmpOp::Le => IntCC::SignedLessThanOrEqual,
        MirCmpOp::Gt => IntCC::SignedGreaterThan,
        MirCmpOp::Ge => IntCC::SignedGreaterThanOrEqual,
        MirCmpOp::Eq => IntCC::Equal,
        MirCmpOp::Ne => IntCC::NotEqual,
        MirCmpOp::ULt => IntCC::UnsignedLessThan,
        MirCmpOp::ULe => IntCC::UnsignedLessThanOrEqual,
        MirCmpOp::UGt => IntCC::UnsignedGreaterThan,
        MirCmpOp::UGe => IntCC::UnsignedGreaterThanOrEqual,
    }
}

/// Shared ObjString content hash for a validated byte view. The caller
/// supplies the process seed and is responsible for any object cache.
fn emit_string_hash(
    b: &mut FunctionBuilder<'_>,
    p: cranelift_codegen::ir::Value,
    n: cranelift_codegen::ir::Value,
    seed: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    use common::hash_seed::{COMBINE_K, MIX_K};
    let mut bytes = MemFlagsData::new();
    bytes.set_notrap();
    let key = b.ins().rotl_imm_u(seed, 32);
    let key = b.ins().bxor_imm_s(key, COMBINE_K as i64);
    let a0 = b.ins().bxor_imm_s(seed, MIX_K as i64);
    let a0 = b.ins().bxor(a0, n);
    let fold = |this: &mut FunctionBuilder<'_>, x: cranelift_codegen::ir::Value, k: cranelift_codegen::ir::Value| {
        let lo = this.ins().imul(x, k);
        let hi = this.ins().umulhi(x, k);
        this.ins().bxor(lo, hi)
    };
    // while i + 8 < n: a = fold(a ^ word(i), key)
    let (head, body, tail) = (b.create_block(), b.create_block(), b.create_block());
    b.append_block_param(head, types::I64);
    b.append_block_param(head, types::I64);
    b.append_block_param(tail, types::I64);
    let zero = b.ins().iconst(types::I64, 0);
    b.ins().jump(head, &[zero.into(), a0.into()]);
    b.switch_to_block(head);
    let (i, a) = (b.block_params(head)[0], b.block_params(head)[1]);
    let i8 = b.ins().iadd_imm_s(i, 8);
    let more = b.ins().icmp(IntCC::UnsignedLessThan, i8, n);
    b.ins().brif(more, body, &[], tail, &[a.into()]);
    b.switch_to_block(body);
    let at = b.ins().iadd(p, i);
    let w = b.ins().load(types::I64, bytes, at, 0);
    let x = b.ins().bxor(a, w);
    let a1 = fold(b, x, key);
    b.ins().jump(head, &[i8.into(), a1.into()]);
    // The last word: 8+ bytes, 4 to 7, 1 to 3, or none.
    b.switch_to_block(tail);
    let a = b.block_params(tail)[0];
    let (long, mid_or_short, mid, short_or_none, short, done) =
        (b.create_block(), b.create_block(), b.create_block(), b.create_block(), b.create_block(), b.create_block());
    b.append_block_param(done, types::I64);
    let ge8 = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, 8);
    b.ins().brif(ge8, long, &[], mid_or_short, &[]);
    b.switch_to_block(long);
    let end = b.ins().iadd(p, n);
    let w = b.ins().load(types::I64, bytes, end, -8);
    b.ins().jump(done, &[w.into()]);
    b.switch_to_block(mid_or_short);
    let ge4 = b.ins().icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, 4);
    b.ins().brif(ge4, mid, &[], short_or_none, &[]);
    b.switch_to_block(mid);
    let lo = b.ins().uload32(bytes, p, 0);
    let end = b.ins().iadd(p, n);
    let hi = b.ins().uload32(bytes, end, -4);
    let hi = b.ins().ishl_imm_u(hi, 32);
    let w = b.ins().bor(lo, hi);
    b.ins().jump(done, &[w.into()]);
    b.switch_to_block(short_or_none);
    b.ins().brif(n, short, &[], done, &[zero.into()]);
    b.switch_to_block(short);
    let b0 = b.ins().uload8(types::I64, bytes, p, 0);
    let half = b.ins().ushr_imm_u(n, 1);
    let at = b.ins().iadd(p, half);
    let b1 = b.ins().uload8(types::I64, bytes, at, 0);
    let b1 = b.ins().ishl_imm_u(b1, 8);
    let end = b.ins().iadd(p, n);
    let b2 = b.ins().uload8(types::I64, bytes, end, -1);
    let b2 = b.ins().ishl_imm_u(b2, 16);
    let w = b.ins().bor(b0, b1);
    let w = b.ins().bor(w, b2);
    b.ins().jump(done, &[w.into()]);
    b.switch_to_block(done);
    let w = b.block_params(done)[0];
    let x = b.ins().bxor(a, w);
    let h = fold(b, x, key);
    b.ins().band_imm_u(h, 0xFFFF_FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::{MirBlock, Terminator};

    /// The runtime's state block that `coil_rt_state` reserves is as long
    /// as the runtime written in Coil says its state is (`RT_BYTES`), and
    /// the offsets named here are its own.
    #[test]
    fn the_state_block_is_as_long_as_the_runtimes_state() {
        let src = include_str!("../../compiler/src/prelude/rt.coil");
        let constant = |name: &str| -> usize {
            let line = src.lines().find(|l| l.starts_with(&format!("const {name} = "))).unwrap_or_else(|| panic!("no {name}"));
            line.trim_end_matches(';').rsplit(' ').next().unwrap().parse().unwrap()
        };
        assert_eq!(constant("RT_BYTES"), COIL_RT_CLASSES + 4 * COIL_RT_MAX_CLASSES + COIL_RT_TAIL);
        assert_eq!(constant("RT_CLASSES"), COIL_RT_CLASSES);
        assert_eq!((constant("RT_HI"), constant("RT_NEXT")), (COIL_RT_HI, COIL_RT_NEXT));
        assert_eq!(constant("RT_NUMBER"), COIL_RT_NUMBER as usize);
        assert_eq!(constant("RT_TASK_MAIN"), COIL_RT_TASK_MAIN as usize);
    }

    /// Values live across a call that clobbers the caller-saved registers
    /// spill, and the count finds them, but not a load or store of the
    /// function's own stack slot. Guards the disassembly format
    /// `count_spill_moves` reads across Cranelift upgrades.
    #[test]
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    fn spill_count_finds_values_live_across_a_call() {
        use cranelift_codegen::ir::{AbiParam, InstBuilder, StackSlotData, StackSlotKind, types::I64};
        let isa = jit_isa().unwrap();
        let mut ctx = cranelift_codegen::Context::new();
        ctx.func.signature.params = vec![AbiParam::new(I64), AbiParam::new(I64)];
        ctx.func.signature.returns = vec![AbiParam::new(I64)];
        let mut fbc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        let mut sig = cranelift_codegen::ir::Signature::new(isa.default_call_conv());
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I64));
        let callee = b.import_signature(sig);
        let slot = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 3));
        let blk = b.create_block();
        b.append_block_params_for_function_params(blk);
        b.switch_to_block(blk);
        let (a, f) = (b.block_params(blk)[0], b.block_params(blk)[1]);
        b.ins().stack_store(I64, a, slot, 8);
        // Each call's result stays live across the calls after it.
        let live: Vec<_> = (0..16)
            .map(|k| {
                let x = b.ins().iadd_imm_s(a, k);
                let call = b.ins().call_indirect(callee, f, &[x]);
                b.inst_results(call)[0]
            })
            .collect();
        let mut sum = b.ins().stack_load(I64, I64, slot, 8);
        for v in live {
            sum = b.ins().iadd(sum, v);
        }
        b.ins().return_(&[sum]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
        ctx.set_disasm(true);
        ctx.compile(&*isa, &mut Default::default()).unwrap();
        let disasm = ctx.compiled_code().unwrap().vcode.clone().unwrap();
        let (spills, reloads) = count_spill_moves(&disasm, stackslots_size(&ctx.func));
        assert_eq!(stackslots_size(&ctx.func), 16);
        // 16 results over 5 callee-saved registers (rbp is the frame pointer).
        assert!(spills >= 8 && reloads >= 8, "{spills} spills, {reloads} reloads in\n{disasm}");
        // An access to the function's own slot (below 16) is not counted.
        let lines = "  movq %rax, <offset:1>+8(%rsp)\n  movq %rax, <offset:1>+0x10(%rsp)\n  movq <offset:1>+0x18(%rsp), %rcx\n  leaq <offset:1>+0x20(%rsp), %rax\n  movq <offset:1>+(%rsp), %rdx\n";
        assert_eq!(count_spill_moves(lines, 16), (1, 1));
        assert_eq!(count_spill_moves(lines, 0), (2, 2));
    }

    /// A loop parameter only the next trip reads goes, with the op that
    /// steps it; one the loop's result reads stays, and so does one a trap
    /// depends on.
    #[test]
    fn a_loop_drops_a_parameter_nothing_reads() {
        use cranelift_codegen::ir::{AbiParam, InstBuilder, TrapCode, condcodes::IntCC, types::I64};
        let isa = jit_isa().unwrap();
        let mut func = cranelift_codegen::ir::Function::new();
        func.signature.params = vec![AbiParam::new(I64)];
        func.signature.returns = vec![AbiParam::new(I64)];
        let mut fbc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut fbc);
        let (entry, head, body, out) = (b.create_block(), b.create_block(), b.create_block(), b.create_block());
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let n = b.block_params(entry)[0];
        let zero = b.ins().iconst(I64, 0);
        // Counter, sum, unused, divisor.
        b.ins().jump(head, &[zero.into(), zero.into(), zero.into(), n.into()]);
        b.switch_to_block(head);
        let p: Vec<_> = (0..4).map(|_| b.append_block_param(head, I64)).collect();
        let more = b.ins().icmp(IntCC::SignedLessThan, p[0], n);
        b.ins().brif(more, body, &[], out, &[]);
        b.switch_to_block(body);
        let i = b.ins().iadd_imm_s(p[0], 1);
        let sum = b.ins().iadd(p[1], i);
        let unused = b.ins().iadd_imm_s(p[2], 3);
        b.ins().trapz(p[3], TrapCode::unwrap_user(1));
        let divisor = b.ins().iadd_imm_s(p[3], 1);
        b.ins().jump(head, &[i.into(), sum.into(), unused.into(), divisor.into()]);
        b.switch_to_block(out);
        b.ins().return_(&[p[1]]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
        let mut scratch = ParamScratch::default();
        remove_trivial_params(&mut func, &mut scratch);
        remove_dead_params(&mut func, &scratch);
        cranelift_codegen::verify_function(&func, &*isa).unwrap();
        assert_eq!(func.dfg.block_params(head), [p[0], p[1], p[3]]);
        assert!(func.layout.block_insts(body).all(|i| func.dfg.inst_results(i) != [unused]));
    }

    /// A block reads its own copy of a small constant another block made,
    /// one copy however often; a wide one stays shared.
    #[test]
    fn a_block_gets_its_own_copy_of_a_small_constant() {
        use cranelift_codegen::ir::{AbiParam, InstBuilder, types::I64};
        let isa = jit_isa().unwrap();
        let mut func = cranelift_codegen::ir::Function::new();
        func.signature.returns = vec![AbiParam::new(I64); 3];
        let mut fbc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut fbc);
        let (entry, next) = (b.create_block(), b.create_block());
        b.switch_to_block(entry);
        let small = b.ins().iconst(I64, 1);
        let wide = b.ins().iconst(I64, 1 << 40);
        b.ins().jump(next, &[]);
        b.switch_to_block(next);
        let ret = b.ins().return_(&[small, wide, small]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
        rematerialize_constants(&mut func);
        cranelift_codegen::verify_function(&func, &*isa).unwrap();
        let read: Vec<_> = func.dfg.inst_values(ret).collect();
        let home = |v| func.layout.inst_block(func.dfg.value_def(v).unwrap_inst());
        assert_eq!((home(read[0]), read[1], read[2]), (Some(next), wide, read[0]));
    }

    /// [`COIL_RT_UNITS`] and [`COIL_RT_UNITS_LEN`] name the table
    /// `coil_rt::unit_enum` fills.
    #[test]
    fn unit_variant_table_matches_the_coil_runtime() {
        // A Windows checkout may end its lines with `\r\n`.
        let rt = include_str!("../../compiler/src/prelude/rt.coil").replace("\r\n", "\n");
        assert!(rt.contains(&format!("\nconst RT_UNITS = {COIL_RT_UNITS};\n")));
        assert!(rt.contains(&format!("if tag >= 0 && tag < {COIL_RT_UNITS_LEN} {{\n        cell = wrapping_add(rt, wrapping_add(RT_UNITS,")));
    }

    #[test]
    fn float_pair_checks_both_lanes_and_their_order() {
        let v = ValueId;
        let mut f = MirFunc::new("pair");
        f.types = vec![MirTy::F64; 6];
        f.params = (0..4).map(v).collect();
        f.ret_ty = Some(MirTy::F64);
        f.ret_hi_ty = Some(MirTy::F64);
        let mut block = MirBlock::new(BlockId(0));
        let bin = |dest, op, lhs, rhs| MirInst::Bin {
            dest: v(dest), op, ty: MirTy::F64, lhs: v(lhs), rhs: v(rhs),
        };
        let sub = MirBinOp::Sub;
        block.insts = vec![bin(4, sub, 0, 2), bin(5, sub, 1, 3)];
        block.term = Some(Terminator::Return { lo: Some(v(4)), hi: Some(v(5)), more: vec![] });
        f.blocks = vec![block];
        assert_eq!(pair_op(&f), Some(PairOp::Float(sub)));

        for other in [bin(5, sub, 3, 1), bin(5, sub, 4, 3), bin(5, MirBinOp::Add, 1, 3)] {
            f.blocks[0].insts[1] = other;
            assert_eq!(pair_op(&f), None);
        }
        f.blocks[0].insts[1] = bin(5, sub, 1, 3);
        f.blocks[0].term = Some(Terminator::Return { lo: Some(v(5)), hi: Some(v(4)), more: vec![] });
        assert_eq!(pair_op(&f), None);
    }

    #[test]
    fn integer_pair_requires_explicit_wrapping_arithmetic() {
        let v = ValueId;
        let mut f = MirFunc::new("integer_pair");
        f.types = vec![MirTy::I64; 6];
        f.params = (0..4).map(v).collect();
        f.ret_ty = Some(MirTy::I64);
        f.ret_hi_ty = Some(MirTy::I64);
        let mut block = MirBlock::new(BlockId(0));
        block.term = Some(Terminator::Return { lo: Some(v(4)), hi: Some(v(5)), more: vec![] });
        f.blocks = vec![block];
        for (op, native_id, expected) in [
            (MirBinOp::Add, common::NUM_WRAPPING_ADD_ID, PairOp::Add),
            (MirBinOp::Sub, common::NUM_WRAPPING_SUB_ID, PairOp::Sub),
            (MirBinOp::Mul, common::NUM_WRAPPING_MUL_ID, PairOp::Mul),
        ] {
            f.blocks[0].insts = (0..2).map(|i| MirInst::Bin {
                dest: v(i + 4), op, ty: MirTy::I64, lhs: v(i), rhs: v(i + 2),
            }).collect();
            assert_eq!(pair_op(&f), None);
            for i in 0..2 {
                f.blocks[0].insts[i as usize] = MirInst::HostInvoke {
                    dest: v(i + 4), dest_hi: None, native_id, layout: 0, args: vec![v(i), v(i + 2)],
                };
                assert_eq!(pair_op(&f), (i == 1).then_some(expected));
            }
        }
    }

    /// The header word native code writes for an object it makes: the
    /// count a frame gives it, or the immortal count with the traced mark
    /// under the tracing collector (memory strategies step 5a).
    #[test]
    fn born_images_carry_the_strategys_header() {
        let at = HEADER_COUNT_OFFSET as usize;
        let word = at / 8;
        let count = |w: u64| (w >> (8 * (at % 8))) as u32;
        let traced = |w: u64| (w >> (8 * (TRACED_BYTE % 8))) as u8;
        let img = 0x07u64;
        assert_eq!(count(born_image(img, word, true, 0, false)), 1);
        assert_eq!(born_image(img, word, false, 0, false), img);
        let arena = born_image(img, word, true, COUNT_IMMORTAL, false);
        assert_eq!((count(arena), traced(arena)), (COUNT_IMMORTAL, 0));
        let gc = born_image(img, word, true, COUNT_IMMORTAL, true);
        assert_eq!((count(gc), traced(gc)), (COUNT_IMMORTAL, TRACED));
        assert_eq!(gc & 0xff, img, "the kind byte stays");
        assert_eq!(born_image(img, word + 1, true, COUNT_IMMORTAL, true), img, "only the header word");
    }

    /// How [`direct_extern`] places a call on each convention: per
    /// argument where Cranelift's own placement agrees with the plan, word
    /// by word ([`Image`]) where it cannot.
    #[test]
    fn direct_extern_places_every_shape_the_classifier_plans() {
        use common::tag;
        let pair = compiler::native_mir::MirCStruct { id: 1, size: 16, align: 8, fields: vec![(0, tag::INT), (8, tag::INT)] };
        let sig = |params: Vec<u32>, ret: u32, variadic: Option<Vec<u32>>| compiler::native_mir::MirExternSig {
            symbol: "f".into(),
            params,
            ret,
            variadic,
            structs: vec![pair.clone()],
        };
        let st = common::encode_tag_operand(tag::STRUCT, 1);
        let image = |s: &compiler::native_mir::MirExternSig, abi: CAbi| direct_extern(s, abi).map(|c| c.image.map(|i| i.va));
        let (linux, apple) = (CAbi::Arm64 { apple: false }, CAbi::Arm64 { apple: true });
        // Seven words, then a two-word struct: on AArch64 it goes on the
        // stack (no register split), so the call is placed word by word.
        let mut ps = vec![tag::INT; 7];
        ps.extend([st, tag::INT]);
        let late = sig(ps, tag::INT, None);
        assert_eq!(image(&late, linux), Some(Some(false)));
        assert_eq!(image(&late, apple), Some(Some(false)));
        assert_eq!(image(&late, CAbi::SysV64), Some(None));
        assert_eq!(image(&late, CAbi::Win64), Some(None));
        // Nine `int32`s: Apple packs the ninth at four bytes.
        let narrow = sig(vec![tag::INT32; 9], tag::INT, None);
        assert_eq!(image(&narrow, apple), Some(Some(false)));
        assert_eq!(image(&narrow, linux), Some(None));
        // A variadic call taking all six integer and eight vector
        // registers: through the pinned register on x86-64 System V.
        let mut tail = vec![tag::INT; 6];
        tail.extend([tag::FLOAT; 9]);
        let va = sig(vec![tag::INT; 5], tag::FLOAT, Some(tail.clone()));
        assert_eq!(image(&va, CAbi::SysV64), Some(Some(true)));
        assert_eq!(image(&va, linux), Some(None));
        // One vector register left: the existing thunk.
        tail.pop();
        tail.pop();
        let va = sig(vec![tag::INT; 5], tag::FLOAT, Some(tail));
        assert_eq!(direct_extern(&va, CAbi::SysV64).and_then(|c| c.va), Some(CVa::ThunkF { pad: 0 }));
        // Sized integers after `...` are promoted, as C does.
        let va = sig(vec![tag::STRING], tag::INT, Some(vec![tag::STRING, tag::INT8, tag::UINT32]));
        assert!(direct_extern(&va, CAbi::SysV64).is_some());
        assert_eq!(direct_extern(&late, CAbi::Other).map(|_| ()), None);
        // A struct with a `string` field: a pointer the runtime makes.
        let named = compiler::native_mir::MirCStruct { id: 1, size: 16, align: 8, fields: vec![(0, tag::STRING), (8, tag::INT)] };
        let s = compiler::native_mir::MirExternSig { symbol: "f".into(), params: vec![st], ret: st, variadic: None, structs: vec![named] };
        let call = direct_extern(&s, CAbi::SysV64).expect("placed directly");
        assert!(matches!(call.params[0], CArg::Struct { lends: true, how: SPass::Regs(_, _, 2), .. }));
    }

    /// Compiled bodies that run without the runtime: any runtime function
    /// they would call is unbound.
    struct Compiled {
        module: cranelift_jit::JITModule,
        /// Each compiled body's entry, by its name.
        entries: StdHashMap<String, FuncId>,
        refused: Vec<(String, String)>,
        /// How many times the module was built.
        attempts: usize,
    }

    fn compile(bodies: &[NativeBody], pcs: &StdHashMap<String, u32>) -> Compiled {
        let mut excluded = HashMap::default();
        for attempts in 1.. {
            let plan = plan_without(bodies, &excluded, pcs);
            let (mut module, _) = coil_jit::coil_module(jit_isa().unwrap(), jit_reserve(bodies, &plan)).unwrap();
            match define_all(&mut module, bodies, pcs, &plan, &*jit_isa().unwrap(), &DebugLocals::default()).expect("define") {
                Ok((ids, defined, _)) => {
                    module.finalize_definitions().expect("finalize");
                    let entries = defined.iter().map(|i| (bodies[*i].name.clone(), ids.entry[i])).collect();
                    return Compiled { module, entries, refused: plan.refused, attempts };
                }
                Err(failed) => excluded.extend(failed),
            }
        }
        unreachable!()
    }

    impl Compiled {
        /// The bail word and result of body `name` on `args`.
        fn run(&self, name: &str, args: &[u64]) -> (u64, u64) {
            let marker = 0u8;
            let mut ctx = [0u64; NATIVE_CTX_BYTES / 8];
            ctx[NATIVE_CTX_STACK_LIMIT as usize / 8] = (std::ptr::addr_of!(marker) as u64).saturating_sub(256 << 10);
            let at = self.module.get_finalized_function(self.entries[name]);
            // SAFETY: a runtime entry takes the context and its argument
            // words, and the body was compiled for `args.len()` of them.
            let entry = unsafe { std::mem::transmute::<*const u8, extern "C" fn(*mut u64, *const u64) -> u64>(at) };
            let out = entry(ctx.as_mut_ptr(), args.as_ptr());
            (ctx[NATIVE_CTX_BAIL as usize / 8], out)
        }
    }

    /// `ret_ty` body returning its one parameter of type `param`.
    fn ident(name: &str, param: MirTy, ret: MirTy) -> MirFunc {
        let mut f = MirFunc::new(name);
        f.blocks.clear();
        f.types = vec![param];
        f.params = vec![ValueId(0)];
        f.ret_ty = Some(ret);
        let mut b = MirBlock::new(BlockId(0));
        b.term = Some(Terminator::Return { lo: Some(ValueId(0)), hi: None, more: Vec::new() });
        f.blocks.push(b);
        f
    }

    /// The CPU features an executable may need when packaged without
    /// `--target-cpu`: x86-64-v3 on x86-64 (#3156), Armv8.0 on aarch64
    /// (with the features every Apple silicon CPU has on macOS).
    fn baseline_features() -> &'static [&'static str] {
        if cfg!(target_arch = "x86_64") {
            &[
                "has_sse3", "has_ssse3", "has_cmpxchg16b", "has_sse41", "has_sse42", "has_popcnt", "has_avx", "has_avx2", "has_fma", "has_bmi1", "has_bmi2", "has_lzcnt",
            ]
        } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
            &["has_lse", "has_fp16", "has_dotprod"]
        } else {
            &[]
        }
    }

    /// The CPU features `isa` turns on.
    fn cpu_features(isa: &dyn cranelift_codegen::isa::TargetIsa) -> Vec<&'static str> {
        isa.isa_flags().into_iter().filter(|f| f.name.starts_with("has_") && f.as_bool() == Some(true)).map(|f| f.name).collect()
    }

    #[test]
    fn an_aot_executable_needs_no_cpu_feature_past_the_baseline() {
        let isa = aot_isa(&TargetCpu::Baseline, None).unwrap();
        let past: Vec<_> = cpu_features(&*isa).into_iter().filter(|f| !baseline_features().contains(f)).collect();
        assert!(past.is_empty(), "the AOT ISA needs CPU features past the baseline: {past:?}");
    }

    #[test]
    fn target_cpu_native_takes_the_host_features() {
        let native = aot_isa(&TargetCpu::Native, None).unwrap();
        assert_eq!(cpu_features(&*native), cpu_features(&*jit_isa().unwrap()));
    }

    #[test]
    fn a_target_triple_picks_the_isa_and_its_baseline() {
        use cranelift_codegen::isa::CallConv;
        let mac = aot_isa(&TargetCpu::Baseline, Some("aarch64-apple-darwin")).unwrap();
        assert_eq!(mac.name(), "aarch64");
        assert_eq!(mac.default_call_conv(), CallConv::AppleAarch64);
        assert!(cpu_features(&*mac).contains(&"has_lse"));
        let linux = aot_isa(&TargetCpu::Baseline, Some("aarch64-unknown-linux-musl")).unwrap();
        assert!(cpu_features(&*linux).is_empty(), "Armv8.0");
        let win = aot_isa(&TargetCpu::Baseline, Some("x86_64-pc-windows-gnu")).unwrap();
        assert_eq!(win.default_call_conv(), CallConv::WindowsFastcall);
        assert!(cpu_features(&*win).contains(&"has_avx2"));
        for (ios, sim) in [("aarch64-apple-ios", false), ("aarch64-apple-ios-sim", true)] {
            let isa = aot_isa(&TargetCpu::Baseline, Some(ios)).unwrap();
            assert_eq!(isa.default_call_conv(), CallConv::AppleAarch64);
            assert!(cpu_features(&*isa).is_empty(), "Armv8.0 on iOS");
            let triple = isa.triple();
            assert_eq!(triple.environment == target_lexicon::Environment::Sim, sim, "{triple}");
            assert!(triple.to_string().contains(IOS_MIN), "{triple}");
        }
        let v2 = aot_isa(&"x86-64-v2".parse().unwrap(), Some("x86_64-apple-darwin")).unwrap();
        assert!(!cpu_features(&*v2).contains(&"has_avx"));
        let foreign = if cfg!(target_arch = "aarch64") { "x86_64-unknown-linux-musl" } else { "aarch64-unknown-linux-musl" };
        assert!(check_target_cpu(&TargetCpu::Native, Some(foreign)).unwrap_err().contains("--target-cpu native"));
        assert!(check_target_cpu(&TargetCpu::Baseline, Some("sparc-sun-solaris")).is_err());
    }

    /// An object of functions returning `0..n` (code of a few bytes each,
    /// so at the least alignment they would pack at odd offsets), from `isa`.
    fn tiny_functions_object(isa: cranelift_codegen::isa::OwnedTargetIsa, n: i64) -> Vec<u8> {
        let builder = cranelift_object::ObjectBuilder::new(isa, "align", default_libcall_names()).unwrap();
        let mut module = cranelift_object::ObjectModule::new(builder);
        let mut fbc = FunctionBuilderContext::new();
        for i in 0..n {
            let mut ctx = module.make_context();
            ctx.func.signature.returns.push(AbiParam::new(types::I64));
            let id = module.declare_function(&format!("tiny_{i}"), Linkage::Export, &ctx.func.signature).unwrap();
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
            let entry = b.create_block();
            b.switch_to_block(entry);
            let v = b.ins().iconst(types::I64, i);
            b.ins().return_(&[v]);
            b.seal_all_blocks();
            b.finalize(module.isa().frontend_config());
            module.define_function(id, &mut ctx).unwrap();
        }
        let mut product = module.finish();
        pad_text(&mut product.object);
        product.emit().unwrap()
    }

    #[test]
    fn functions_start_on_a_cache_line() {
        use cranelift_object::object::{Object, ObjectSection, ObjectSymbol, SectionKind};
        // #3182: functions were placed at the least alignment their code
        // needs (one byte on x64), so a change to one moved the loops of
        // every function after it within the cache lines.
        let isas = [
            aot_isa(&TargetCpu::Baseline, None).unwrap(),
            aot_isa(&TargetCpu::Baseline, Some("x86_64-unknown-linux-gnu")).unwrap(),
            aot_isa(&TargetCpu::Baseline, Some("aarch64-unknown-linux-gnu")).unwrap(),
            aot_isa(&TargetCpu::Baseline, Some("x86_64-pc-windows-gnu")).unwrap(),
            aot_isa(&TargetCpu::Baseline, Some("aarch64-apple-darwin")).unwrap(),
        ];
        assert!(1u64 << jit_isa().unwrap().flags().log2_min_function_alignment() >= TEXT_LINE, "JIT functions start on a cache line");
        for isa in isas {
            let name = isa.triple().to_string();
            let align = u64::from(isa.function_alignment().preferred).max(TEXT_LINE);
            let bytes = tiny_functions_object(isa, 5);
            let obj = cranelift_object::object::File::parse(&*bytes).unwrap();
            let tiny: Vec<_> = obj.symbols().filter(|s| s.name().is_ok_and(|n| n.trim_start_matches('_').starts_with("tiny_"))).collect();
            assert_eq!(tiny.len(), 5, "{name}");
            for s in tiny {
                assert_eq!(s.address() % align, 0, "{name}: {} at {:#x}", s.name().unwrap(), s.address());
            }
            // The code section ends on a cache line, so the runtime linked
            // after it keeps its place whatever the program's code size.
            let text = obj.sections().find(|s| s.kind() == SectionKind::Text).unwrap();
            assert_eq!(text.size() % TEXT_LINE, 0, "{name}: code section of {} bytes", text.size());
            assert!(text.align() >= TEXT_LINE, "{name}: code section aligned {}", text.align());
        }
    }

    #[test]
    fn target_cpu_names_a_cpu_or_feature_level() {
        if cfg!(target_arch = "x86_64") {
            let v3 = aot_isa(&"x86-64-v3".parse().unwrap(), None).unwrap();
            let v3 = cpu_features(&*v3);
            assert!(v3.contains(&"has_avx2") && v3.contains(&"has_avx"), "{v3:?}");
            let v4 = cpu_features(&*aot_isa(&"x86-64-v4".parse().unwrap(), None).unwrap());
            assert!(v4.contains(&"has_avx512f") && v4.contains(&"has_avx"), "{v4:?}");
            // AVX too: Cranelift's v3 preset leaves it out, and VEX code needs it.
            let baseline = cpu_features(&*aot_isa(&TargetCpu::Baseline, None).unwrap());
            assert!(baseline.contains(&"has_avx2") && baseline.contains(&"has_avx"), "{baseline:?}");
            let v1 = aot_isa(&"x86-64".parse().unwrap(), None).unwrap();
            assert!(cpu_features(&*v1).is_empty());
        }
        let err = aot_isa(&"no-such-cpu".parse().unwrap(), None).err().unwrap();
        assert!(err.contains("--target-cpu no-such-cpu"), "{err}");
        assert!("".parse::<TargetCpu>().is_err());
    }

    #[test]
    fn a_float_result_moves_into_an_int_value_by_bits() {
        let g = ident("g", MirTy::F64, MirTy::F64);
        let mut f = MirFunc::new("f");
        f.blocks.clear();
        f.types = vec![MirTy::F64, MirTy::I64];
        f.params = vec![ValueId(0)];
        f.ret_ty = Some(MirTy::I64);
        let mut b = MirBlock::new(BlockId(0));
        b.insts.push(MirInst::Call { dest: ValueId(1), dest_hi: None, dest_more: Vec::new(), target: Label(1), args: vec![ValueId(0)] });
        b.term = Some(Terminator::Return { lo: Some(ValueId(1)), hi: None, more: Vec::new() });
        f.blocks.push(b);
        let bodies = vec![
            NativeBody { name: "f".into(), entry: Some(Label(0)), mir: f },
            NativeBody { name: "g".into(), entry: Some(Label(1)), mir: g },
        ];
        let pcs = StdHashMap::from([("f".to_string(), 0u32)]);
        let p = compile(&bodies, &pcs);
        assert!(p.refused.is_empty(), "refused: {:?}", p.refused);
        assert_eq!(p.run("f", &[1.5f64.to_bits()]), (0, 1.5f64.to_bits()));
    }

    /// An array indexed in a loop, against one indexed on a path with no
    /// loop: only the first has its view taken eagerly (#3115).
    #[test]
    fn an_array_indexed_in_a_loop_takes_its_view_eagerly() {
        let mut f = MirFunc::new("f");
        f.blocks.clear();
        f.types = vec![MirTy::HeapRef, MirTy::HeapRef, MirTy::Bool, MirTy::I64, MirTy::I64, MirTy::I64];
        f.params = vec![ValueId(0), ValueId(1), ValueId(2)];
        f.ret_ty = Some(MirTy::I64);
        let (v, b) = (ValueId, BlockId);
        let mut b0 = MirBlock::new(b(0));
        b0.insts.push(MirInst::Const { dest: v(5), c: compiler::native_mir::MirConst::I64(0) });
        b0.term = Some(Terminator::Br { cond: v(2), taken: b(1), not_taken: b(2) });
        let mut b1 = MirBlock::new(b(1));
        b1.insts.push(MirInst::Index { dest: v(3), array: v(0), index: v(5), unchecked: true });
        b1.term = Some(Terminator::Br { cond: v(2), taken: b(1), not_taken: b(3) });
        let mut b2 = MirBlock::new(b(2));
        b2.insts.push(MirInst::Index { dest: v(4), array: v(1), index: v(5), unchecked: false });
        b2.term = Some(Terminator::Jump { dest: b(3) });
        let mut b3 = MirBlock::new(b(3));
        b3.term = Some(Terminator::Return { lo: Some(v(5)), hi: None, more: Vec::new() });
        f.blocks = vec![b0, b1, b2, b3];
        assert_eq!(loop_facts(&f, &f.preds(), false, true).indexed, HashSet::from_iter([v(0)]));
    }

    #[test]
    fn a_byte_guard_requires_a_loop_without_element_stores() {
        let mut f = MirFunc::new("bytes");
        let (v, b) = (ValueId, BlockId);
        f.params = vec![v(0), v(1), v(2)];
        f.types = vec![MirTy::I64; 10];
        f.types[0] = MirTy::HeapRef;
        f.types[1] = MirTy::HeapRef;
        f.types[6] = MirTy::Bool;
        f.blocks = (0..4).map(|id| MirBlock::new(b(id))).collect();
        for n in 0..2 {
            f.blocks[0].insts.push(MirInst::Const { dest: v(3 + n), c: compiler::native_mir::MirConst::I64(i64::from(n)) });
        }
        f.blocks[0].term = Some(Terminator::Jump { dest: b(1) });
        f.blocks[1].insts.push(MirInst::Phi { dest: v(5), ty: MirTy::I64, args: vec![(b(0), v(3)), (b(2), v(8))] });
        f.blocks[1].insts.push(MirInst::Cmp { dest: v(6), op: MirCmpOp::Lt, ty: MirTy::I64, lhs: v(5), rhs: v(2) });
        f.blocks[1].term = Some(Terminator::Br { cond: v(6), taken: b(2), not_taken: b(3) });
        f.blocks[2].insts.push(MirInst::Index { dest: v(7), array: v(0), index: v(5), unchecked: false });
        f.byte_loads.insert(v(7));
        f.blocks[2].insts.push(MirInst::Bin { dest: v(8), op: MirBinOp::Add, ty: MirTy::I64, lhs: v(5), rhs: v(4) });
        f.blocks[2].term = Some(Terminator::Jump { dest: b(1) });
        f.blocks[3].term = Some(Terminator::Return { lo: None, hi: None, more: vec![] });
        let viewed = HashSet::from_iter([v(0), v(1)]);
        let guarded = |f: &MirFunc| guard_loops(f, &f.preds(), &viewed, &single_values(f), None).iter().any(|g| g.covered.contains(&(v(0), v(5))));
        assert!(guarded(&f));
        // A different parameter could alias the array being read.
        f.blocks[2].insts.push(MirInst::StoreIndex {
            dest: v(9), array: v(1), index: v(5), value: v(2), unchecked: false, scalar: true, owned: None,
        });
        assert!(!guarded(&f));
    }

    /// The way back from a cold block laid out last closes no loop: it gets
    /// no poll of its own. A cycle entered in two places keeps one.
    #[test]
    fn a_cold_blocks_way_back_is_no_loop() {
        let b = BlockId;
        let body = |edges: &[(u32, u32)]| {
            let mut f = MirFunc::new("edges");
            f.blocks = (0..5).map(|id| MirBlock::new(b(id))).collect();
            let mut preds = vec![Vec::new(); 5];
            for &(from, to) in edges {
                preds[to as usize].push(b(from));
            }
            back_edges(&f, &preds)
        };
        // 0 -> 1 (header) -> 2 -> 3 -> 1, with 2 -> 4 (cold) -> 3.
        assert_eq!(body(&[(0, 1), (1, 2), (2, 3), (2, 4), (4, 3), (3, 1)]), [(b(1), b(3))]);
        // 0 enters the cycle 2 -> 3 -> 2 at both blocks.
        assert_eq!(body(&[(0, 2), (0, 3), (2, 3), (3, 2)]), [(b(2), b(3))]);
    }

    #[test]
    fn loop_entry_refills_cover_both_latches() {
        let mut f = MirFunc::new("two_latches");
        let (v, b) = (ValueId, BlockId);
        f.params = vec![v(0), v(1), v(2)];
        f.types = vec![MirTy::HeapRef, MirTy::HeapRef, MirTy::Bool, MirTy::I64, MirTy::I64];
        f.blocks = (0..4).map(|id| MirBlock::new(b(id))).collect();
        f.blocks[0].term = Some(Terminator::Jump { dest: b(1) });
        f.blocks[1].term = Some(Terminator::Br { cond: v(2), taken: b(2), not_taken: b(3) });
        for i in 0..2 {
            let arm = &mut f.blocks[i + 2];
            arm.insts.push(MirInst::ArrayLen { dest: v(i as u32 + 3), array: v(i as u32) });
            arm.term = Some(Terminator::Jump { dest: b(1) });
        }
        let facts = loop_facts(&f, &f.preds(), true, true);
        let viewed = HashSet::from_iter([v(0), v(1)]);
        assert_eq!(facts.indexed, viewed);
        assert!(facts.gc_headers.is_empty());
        let refills = loop_refills(&f, facts.refills, &viewed, &HashSet::default());
        let (body, arrays) = &refills[&b(1)];
        assert_eq!(*body, HashSet::from_iter([b(1), b(2), b(3)]));
        assert_eq!(*arrays, viewed);
    }

    #[test]
    fn a_forward_string_byte_scan_passes_the_verifier() {
        // `scan(s, from, bound, c)`: the first `s[i] == c` in `from..bound`.
        // Debug builds verify the CLIF, and a refused body leaves the
        // program's native code incomplete.
        use compiler::native_mir::{LaneExpr, LaneVal, MirCmpOp, MirConst};
        let mut f = MirFunc::new("scan");
        f.blocks.clear();
        f.types = vec![MirTy::HeapRef, MirTy::I64, MirTy::I64, MirTy::I64, MirTy::I64, MirTy::I64];
        f.params = vec![ValueId(0), ValueId(1), ValueId(2), ValueId(3)];
        f.ret_ty = Some(MirTy::I64);
        let mut b = MirBlock::new(BlockId(0));
        b.insts.push(MirInst::Const { dest: ValueId(4), c: MirConst::I64(0) });
        b.insts.push(MirInst::ByteScan {
            dest: ValueId(5),
            from: ValueId(1),
            bound: ValueId(2),
            inclusive: false,
            backward: false,
            streams: vec![(ValueId(0), ValueId(4))],
            scalars: vec![ValueId(3)],
            expr: LaneExpr::Cmp { op: MirCmpOp::Eq, lhs: LaneVal::Stream(0), rhs: LaneVal::Scalar(0) },
        });
        b.term = Some(Terminator::Return { lo: Some(ValueId(5)), hi: None, more: Vec::new() });
        f.blocks.push(b);
        let bodies = vec![NativeBody { name: "scan".into(), entry: Some(Label(0)), mir: f }];
        let pcs = StdHashMap::from([("scan".to_string(), 0u32)]);
        let p = compile(&bodies, &pcs);
        assert!(p.refused.is_empty(), "refused: {:?}", p.refused);
    }

    #[test]
    fn a_callee_that_fails_to_lower_refuses_its_callers() {
        // `g` passes `plan` but has no lowering (`!` of a float); `f` calls it.
        let mut g = MirFunc::new("g");
        g.blocks.clear();
        g.types = vec![MirTy::F64, MirTy::Bool];
        g.params = vec![ValueId(0)];
        g.ret_ty = Some(MirTy::Bool);
        let mut b = MirBlock::new(BlockId(0));
        b.insts.push(MirInst::Unary { dest: ValueId(1), op: MirUnaryOp::Not, src: ValueId(0) });
        b.term = Some(Terminator::Return { lo: Some(ValueId(1)), hi: None, more: Vec::new() });
        g.blocks.push(b);
        let mut f = MirFunc::new("f");
        f.blocks.clear();
        f.types = vec![MirTy::F64, MirTy::Bool];
        f.params = vec![ValueId(0)];
        f.ret_ty = Some(MirTy::Bool);
        let mut b = MirBlock::new(BlockId(0));
        b.insts.push(MirInst::Call { dest: ValueId(1), dest_hi: None, dest_more: Vec::new(), target: Label(1), args: vec![ValueId(0)] });
        b.term = Some(Terminator::Return { lo: Some(ValueId(1)), hi: None, more: Vec::new() });
        f.blocks.push(b);
        let h = ident("h", MirTy::I64, MirTy::I64);
        let bodies = vec![
            NativeBody { name: "f".into(), entry: Some(Label(0)), mir: f },
            NativeBody { name: "g".into(), entry: Some(Label(1)), mir: g },
            NativeBody { name: "h".into(), entry: Some(Label(2)), mir: h },
        ];
        let pcs = StdHashMap::from([("f".to_string(), 0u32), ("h".to_string(), 1u32)]);
        let p = compile(&bodies, &pcs);
        assert_eq!(p.entries.keys().collect::<Vec<_>>(), ["h"]);
        assert_eq!(p.run("h", &[7]), (0, 7));
    }

    /// A body that passes `plan` but has no lowering (`!` of a float).
    fn unlowerable(name: &str) -> MirFunc {
        let mut g = MirFunc::new(name);
        g.blocks.clear();
        g.types = vec![MirTy::F64, MirTy::Bool];
        g.params = vec![ValueId(0)];
        g.ret_ty = Some(MirTy::Bool);
        let mut b = MirBlock::new(BlockId(0));
        b.insts.push(MirInst::Unary { dest: ValueId(1), op: MirUnaryOp::Not, src: ValueId(0) });
        b.term = Some(Terminator::Return { lo: Some(ValueId(1)), hi: None, more: Vec::new() });
        g.blocks.push(b);
        g
    }

    #[test]
    fn bodies_that_fail_to_lower_leave_in_one_attempt() {
        // #3180: the module was built again per body that failed to lower,
        // so compile time grew with the square of such bodies.
        let mut bodies = Vec::new();
        let mut pcs = StdHashMap::new();
        for i in 0..4u32 {
            let name = format!("bad{i}");
            bodies.push(NativeBody { name: name.clone(), entry: Some(Label(2 * i)), mir: unlowerable(&name) });
            pcs.insert(name, 2 * i);
            let name = format!("ok{i}");
            bodies.push(NativeBody { name: name.clone(), entry: Some(Label(2 * i + 1)), mir: ident(&name, MirTy::I64, MirTy::I64) });
            pcs.insert(name, 2 * i + 1);
        }
        let p = compile(&bodies, &pcs);
        assert_eq!((p.refused.len(), p.attempts), (4, 2), "refused: {:?}", p.refused);
    }

    /// Bodies that return three and four words to direct calls
    /// (`MirFunc::ret_more_tys`) and callers that fold the words in order:
    /// `sum3` (label 0) calls `wide3` (1); `sum4` (4) calls `pass4` (3),
    /// which tail-calls `wide4` (2). Each `wide` returns `x`, `x + 10`,
    /// `x * 10` and (`wide4`) `x - 10`.
    fn wide_bodies() -> Vec<NativeBody> {
        use compiler::native_mir::{MirBinOp, MirConst, MirTy};
        let v = ValueId;
        let i64s = |n: usize| vec![MirTy::I64; n];
        let body = |name: &str, label: u32, types: usize, more: usize, insts: Vec<MirInst>, ret: Vec<u32>| {
            let mut f = MirFunc::new(name);
            f.blocks.clear();
            f.types = i64s(types);
            f.params = vec![v(0)];
            f.ret_ty = Some(MirTy::I64);
            // (`ret_layout` stays `Word`: the engines read the word types.)
            if ret.len() > 1 {
                f.ret_hi_ty = Some(MirTy::I64);
            }
            f.ret_more_tys = i64s(more);
            let mut b = MirBlock::new(BlockId(0));
            b.insts = insts;
            b.term = Some(Terminator::Return { lo: Some(v(ret[0])), hi: ret.get(1).map(|&r| v(r)), more: ret[2.min(ret.len())..].iter().map(|&r| v(r)).collect() });
            f.blocks.push(b);
            NativeBody { name: name.into(), entry: Some(Label(label)), mir: f }
        };
        let bin = |dest: u32, op: MirBinOp, lhs: u32, rhs: u32| MirInst::Bin { dest: v(dest), op, ty: MirTy::I64, lhs: v(lhs), rhs: v(rhs) };
        let konst = |dest: u32, k: i64| MirInst::Const { dest: v(dest), c: MirConst::I64(k) };
        let call = |dests: &[u32], target: u32| MirInst::Call { dest: v(dests[0]), dest_hi: Some(v(dests[1])), dest_more: dests[2..].iter().map(|&d| v(d)).collect(), target: Label(target), args: vec![v(0)] };
        // `((w1 * 1000 + w2) * 1000 + w3) ...`, from value `at` on.
        let fold = |words: &[u32], at: u32| {
            let mut insts = vec![konst(at, 1000)];
            let (mut acc, mut next) = (words[0], at + 1);
            for &w in &words[1..] {
                insts.push(bin(next, MirBinOp::Mul, acc, at));
                insts.push(bin(next + 1, MirBinOp::Add, next, w));
                acc = next + 1;
                next += 2;
            }
            (insts, acc, next as usize)
        };
        let wide = |name: &str, label: u32, words: usize| {
            let mut insts = vec![konst(1, 10), bin(2, MirBinOp::Add, 0, 1), bin(3, MirBinOp::Mul, 0, 1)];
            if words == 4 {
                insts.push(bin(4, MirBinOp::Sub, 0, 1));
            }
            body(name, label, words + 1, words - 2, insts, (0..words as u32).map(|w| if w == 0 { 0 } else { w + 1 }).collect())
        };
        let sum = |name: &str, label: u32, target: u32, words: usize| {
            let dests: Vec<u32> = (1..=words as u32).collect();
            let (mut insts, out, types) = fold(&dests, words as u32 + 1);
            insts.insert(0, call(&dests, target));
            body(name, label, types, 0, insts, vec![out])
        };
        let mut pass = body("pass4", 3, 5, 2, vec![call(&[1, 2, 3, 4], 2)], vec![1, 2, 3, 4]);
        pass.mir.tail_targets.insert(Label(2));
        vec![sum("sum3", 0, 1, 3), wide("wide3", 1, 3), wide("wide4", 2, 4), pass, sum("sum4", 4, 3, 4)]
    }

    /// What `sum3` / `sum4` return for `x`: the words folded in order.
    fn wide_sums(x: i64) -> (u64, u64) {
        let k = 1000i64;
        let s3 = (x * k + (x + 10)) * k + x * 10;
        let s4 = ((x * k + (x + 10)) * k + x * 10) * k + (x - 10);
        (s3 as u64, s4 as u64)
    }

    /// A direct call reads three and four result words, a tail call passes
    /// four on.
    #[test]
    fn a_direct_call_reads_three_and_four_words() {
        let pcs = StdHashMap::from([("sum3".to_string(), 0u32), ("sum4".to_string(), 1u32), ("wide4".to_string(), 2u32)]);
        let p = compile(&wide_bodies(), &pcs);
        assert!(p.refused.is_empty(), "refused: {:?}", p.refused);
        for x in [7i64, -3, 1 << 20] {
            let (s3, s4) = wide_sums(x);
            assert_eq!(p.run("sum3", &[x as u64]), (0, s3), "sum3({x})");
            assert_eq!(p.run("sum4", &[x as u64]), (0, s4), "sum4({x})");
        }
    }
}
