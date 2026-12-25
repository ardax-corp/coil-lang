//! An interpreter of MIR: the engine for what has no machine code to run
//! (the playground, the debugger, compile-time code). See
//! `docs/internals/mir-interp.md`.
//!
//! At `-O 0` it runs MIR as lowered, with no MIR pass on it
//! (`compiler::native_mir::start_raw_capture`): the reference output every
//! other level and engine is compared against. At any other level it runs
//! the MIR native code compiles, so a difference from the reference is a
//! pass's and a difference from native code at the same level the backend's.
//!
//! It is one more backend of the runtime's native ABI: [`prepare`] turns a
//! program's captured MIR into [`NativeEntry`]s, as `coil_native::jit`
//! does, and each op does what Cranelift's lowering of it does, through
//! the same `coil_native_*` helpers. The driver, the collector, tasks and
//! generators see no difference.
//!
//! What differs from machine code is the frames. They live in an
//! [`Activation`], not on the thread's stack: a direct call pushes a frame
//! and the loop goes on, so recursion costs no Rust stack. A backtrace
//! reads their call sites through one [`machine::native::SITES_SCAN`]
//! record per activation.

// Activations are reached through raw pointers (a backtrace walks them while
// the loop runs). A method call through one must spell its borrow out, or
// rustc's `dangerous_implicit_autorefs` fires; clippy then calls it needless.
#![allow(clippy::needless_borrow)]

pub mod debug;
pub mod nonpark;
mod exec;
mod strategy;
mod frame;
#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
mod wasi_chain;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use common::DebugLoc;
use compiler::native_mir::{BlockId, Label, MirFunc, MirInst, NativeBody, Terminator, ValueId, is_generator, is_tail_call_inst, used_params};
use machine::native::{NativeEntry, NativeSite};


/// What [`prepare`] produced.
pub struct InterpProgram {
    /// Entries to install, as `coil_native::NativeProgram`'s.
    pub entries: Vec<NativeEntry>,
    /// Bodies the interpreter runs.
    pub compiled: Vec<String>,
    /// Bodies it cannot run, with the reason.
    pub refused: Vec<(String, String)>,
    /// The panic sites the bodies name.
    pub sites: Vec<NativeSite>,
    /// What `entries` point into: keep it for as long as they run
    /// (`machine::native::NativeCode::with_keep`).
    pub keep: Arc<Program>,
}

/// The bodies of a program.
pub struct Program {
    // Match the package emitter's body set. Reserved strategy hooks
    // stay in the runtime and never form a compiled application frame.
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    compiled_application: bool,
    bodies: Vec<Body>,
    /// By [`Label`], `u32::MAX` for a label with no body.
    by_label: Vec<u32>,
    /// By body id: the bodies a function value may run as a frame.
    by_pc: HashMap<usize, u32>,
}

impl Program {
    fn body_at_pc(&self, pc: usize) -> Option<&Body> {
        self.bodies.get(*self.by_pc.get(&pc)? as usize)
    }

    fn body_at(&self, target: Label) -> Option<&Body> {
        let i = *self.by_label.get(target.0 as usize)?;
        self.bodies.get(i as usize)
    }
}

/// One body, as it runs.
pub(crate) struct Body {
    pub(crate) mir: MirFunc,
    pub(crate) program: *const Program,
    /// Entry id (`u32::MAX`: none).
    pub(crate) pc: u32,
    /// The leading parameters it reads ([`used_params`]): a call of fewer
    /// words is refused, as the native driver refuses one.
    pub(crate) reads: u32,
    /// Its cleanup pad, run as a body of its own.
    pub(crate) pad: Option<Box<Body>>,
    /// Why it cannot run: a call goes through the host.
    pub(crate) refused: bool,
    /// A `drop`: a call claims the finalizer first.
    pub(crate) is_drop: bool,
    /// `sites[block][op]`: the op's site; one past the last is the
    /// terminator's.
    sites: Vec<Vec<u32>>,
    /// The site of a frame with no op running (a stack overflow on entry).
    pub(crate) entry_site: u32,
    /// Filled by the body's first call.
    exec: OnceLock<Exec>,
    /// Under a debugger: its op numbers and locals.
    pub(crate) ops: Option<debug::BodyOps>,
    /// Compiled code of the body (a wasm package's): a direct call enters it
    /// there instead of pushing a frame.
    pub(crate) native: Option<machine::native::NativeEntryFn>,
}

// SAFETY: `program` points at the `Program` that owns this body, which is
// immutable once built and outlives every call; all else is `Sync`.
unsafe impl Sync for Body {}
unsafe impl Send for Body {}

/// A block's control flow, resolved to block positions.
pub(crate) struct ExecBlock {
    /// The first op past the φs.
    pub(crate) first: u32,
    /// A loop header: a safepoint.
    pub(crate) header: bool,
    /// It ends in a tail call: its last op takes the frame.
    pub(crate) tail: bool,
    /// Where each successor leads (`taken` first), with its φ moves.
    pub(crate) edges: [Option<Edge>; 2],
}

/// A CFG edge: the block it reaches and the φ moves it makes.
pub(crate) struct Edge {
    pub(crate) to: u32,
    pub(crate) moves: Vec<(u32, u32)>,
    /// It goes back in block order: a step.
    pub(crate) back: bool,
}

pub(crate) struct Exec {
    pub(crate) blocks: Vec<ExecBlock>,
    pub(crate) entry: u32,
    /// The homes that own a count ([`MirFunc::counted_homes_of`] its pad), which a
    /// generator's yield names to the cycle collector.
    pub(crate) counted_homes: Option<u64>,
}

impl Body {
    pub(crate) fn exec(&self) -> &Exec {
        self.exec.get_or_init(|| Exec::new(&self.mir, self.pad.as_deref().map(|p| &p.mir)))
    }

    /// The site of op `ip` of `block` (the terminator's past the last).
    pub(crate) fn site_at(&self, block: u32, ip: u32) -> u32 {
        let ops = &self.sites[block as usize];
        ops.get(ip as usize).copied().unwrap_or(self.entry_site)
    }
}

impl Exec {
    fn new(f: &MirFunc, pad: Option<&MirFunc>) -> Self {
        let pos: HashMap<BlockId, u32> = f.blocks.iter().enumerate().map(|(i, b)| (b.id, i as u32)).collect();
        let edge = |from: BlockId, to: BlockId| -> Option<Edge> {
            let at = *pos.get(&to)?;
            let moves = f.blocks[at as usize]
                .insts
                .iter()
                .filter_map(|i| match i {
                    MirInst::Phi { dest, args, .. } => {
                        let (_, v) = args.iter().find(|(p, _)| *p == from)?;
                        Some((dest.0, v.0))
                    }
                    _ => None,
                })
                .collect();
            Some(Edge { to: at, moves, back: false })
        };
        let mut blocks: Vec<ExecBlock> = f
            .blocks
            .iter()
            .map(|b| {
                let edges = match &b.term {
                    Some(Terminator::Jump { dest }) => [edge(b.id, *dest), None],
                    Some(Terminator::Br { taken, not_taken, .. } | Terminator::JumpIfMatch { taken, not_taken, .. }) => {
                        [edge(b.id, *taken), edge(b.id, *not_taken)]
                    }
                    _ => [None, None],
                };
                let first = b.insts.iter().take_while(|i| i.is_phi()).count() as u32;
                let tail = b.insts.last().is_some_and(|i| is_tail_call_inst(f, b, i));
                ExecBlock { first, header: false, tail, edges }
            })
            .collect();
        // Loop headers: the targets of edges back in block order.
        for i in 0..blocks.len() {
            for e in 0..2 {
                if let Some(edge) = &mut blocks[i].edges[e]
                    && edge.to as usize <= i
                {
                    edge.back = true;
                    let to = edge.to as usize;
                    blocks[to].header = true;
                }
            }
        }
        Self { blocks, entry: pos.get(&f.entry).copied().unwrap_or(0), counted_homes: MirFunc::counted_homes_of(pad) }
    }
}

/// Why a body cannot run here.
fn refusal(f: &MirFunc) -> Option<String> {
    if let Some(why) = f.emit_refusal {
        return Some(format!("no emission: {why}"));
    }
    let insts = f.blocks.iter().flat_map(|b| &b.insts);
    for inst in insts {
        match inst {
            MirInst::ByteScan { .. } | MirInst::VecLoop { .. } if compiler::native_mir::vector_op(inst).is_none() => {
                return Some("a vector op the runtime's encoding cannot hold".to_string());
            }
            MirInst::Alloc { kind: compiler::native_mir::MirAllocKind::Object { .. }, elems, .. } if !elems.is_empty() => {
                return Some("an object allocated with its fields".to_string());
            }
            _ => {}
        }
    }
    if f.blocks.iter().any(|b| b.term.is_none()) {
        return Some("block without terminator".to_string());
    }
    None
}

/// Each op's site in `f`, adding to `sites`: what `coil_native`'s
/// lowering records, shared by the ops of one location.
fn body_sites(f: &MirFunc, pc: u32, sites: &mut Vec<NativeSite>) -> (Vec<Vec<u32>>, u32) {
    // Keyed by the whole location: two splices of one callee share its
    // spans but not their inline scopes, which name the call (#2868).
    let mut seen: HashMap<(u32, u32, u32, u32), u32> = HashMap::new();
    let mut site = |loc: DebugLoc, sites: &mut Vec<NativeSite>| -> u32 {
        *seen.entry((loc.file, loc.start_byte, loc.end_byte, loc.scope)).or_insert_with(|| {
            sites.push(NativeSite { body_id: pc, loc });
            (sites.len() - 1) as u32
        })
    };
    let entry = site(DebugLoc::unknown(), sites);
    let ops = f
        .blocks
        .iter()
        .map(|b| {
            let mut ops: Vec<u32> = b.insts.iter().map(|i| site(f.op_loc(i.dest()), sites)).collect();
            ops.push(entry);
            ops
        })
        .collect();
    (ops, entry)
}

fn build_body(mir: MirFunc, program: *const Program, pc: Option<u32>, site_pc: Option<u32>, sites: &mut Vec<NativeSite>) -> Body {
    let (mut mir, cleanup) = {
        let mut m = mir;
        let c = m.cleanup.take();
        (m, c)
    };
    let refused = refusal(&mir).is_some();
    let code = pc.unwrap_or(u32::MAX);
    let pad = cleanup.map(|c| Box::new(build_body(*c, program, pc, site_pc, sites)));
    let is_drop = mir.name.ends_with("::drop") && mir.params.len() == 1;
    let reads = used_params(&mir) as u32;
    let (op_sites, entry_site) = if let Some(site_pc) = site_pc { body_sites(&mir, site_pc, sites) } else { (mir.blocks.iter().map(|b| vec![machine::native::NO_SITE as u32; b.insts.len() + 1]).collect(), machine::native::NO_SITE as u32) };
    mir.shrink_to_fit();
    Body { mir, program, pc: code, reads, pad, refused, is_drop, sites: op_sites, entry_site, exec: OnceLock::new(), ops: None, native: None }
}

/// `COIL_MIR_ARCHIVE_CHECK`: what comes back from the archive format, which
/// must be what went in. Running that copy tests the format on a whole
/// corpus.
fn through_archive(bodies: Vec<NativeBody>, body_ids: &HashMap<String, u32>) -> Vec<NativeBody> {
    let bytes = compiler::native_mir::archive::encode(&bodies, body_ids, &[]);
    let (back, pcs) = compiler::native_mir::archive::decode(&bytes).expect("the archive format reads what it wrote");
    assert_eq!(back.len(), bodies.len(), "bodies through the archive format");
    for (mut a, b) in bodies.into_iter().zip(&back) {
        // A decoded body must never inherit an in-memory wait proof.
        assert!(b.mir.wait_owners.is_none());
        a.mir.wait_owners = None;
        assert_eq!(a.name, b.name);
        assert_eq!(a.entry, b.entry, "{}", a.name);
        assert!(a.mir == b.mir, "{} changed through the archive format", a.name);
        assert_eq!(body_ids.get(&a.name), pcs.get(&a.name), "{}", a.name);
    }
    back
}

/// Install an archive's MIR section (`compiler::native_mir::archive`) for
/// the next run, as `coil_native::install_section` does with native code:
/// the runner of a program packaged for a host with no native code
/// (`coil package --target wasm32-wasip1`).
pub fn install_section(bytes: &[u8], memory: common::MemoryStrategy) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("the program carries no MIR; build it again with `coil package`".to_string());
    }
    let (bodies, pcs) = compiler::native_mir::archive::decode_executable(bytes, memory)?;
    let program = prepare(bodies, &pcs);
    if let Some((name, why)) = program.refused.first() {
        return Err(format!("`{name}` cannot run: {why}"));
    }
    // SAFETY: the package's compiler-owned memory modules supply the
    // reserved hooks. Keep their bodies together with the other entries.
    let code = unsafe { program.into_code(true) };
    machine::native::install_shared_for_next_run(Arc::new(code));
    Ok(())
}

/// [`install_section`] with compiled code for some bodies (a wasm package's,
/// `docs/internals/wasm.md`, "Compiled code"): `compiled` maps a body's
/// entry id to its entry, and `sites` are the panic sites that code names,
/// which come first in the program's sites. Every other body runs here, and
/// a direct call to a compiled body enters its code.
pub fn install_section_mixed(bytes: &[u8], memory: common::MemoryStrategy, compiled: &HashMap<u32, machine::native::NativeEntryFn>, sites: Vec<NativeSite>) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("the program carries no MIR; build it again with `coil package`".to_string());
    }
    let (bodies, pcs) = compiler::native_mir::archive::decode_executable(bytes, memory)?;
    let program = prepare_mixed(bodies, &pcs, compiled, sites);
    if let Some((name, why)) = program.refused.iter().find(|(name, _)| pcs.get(name).is_none_or(|pc| !compiled.contains_key(pc))) {
        return Err(format!("`{name}` cannot run: {why}"));
    }
    // SAFETY: the package's compiler-owned memory modules supply the
    // reserved hooks. Keep their bodies together with the other entries.
    let code = unsafe { program.into_code(true) };
    machine::native::install_shared_for_next_run(Arc::new(code));
    Ok(())
}

/// [`prepare`] for [`install_section_mixed`].
pub fn prepare_mixed(bodies: Vec<NativeBody>, body_ids: &HashMap<String, u32>, compiled: &HashMap<u32, machine::native::NativeEntryFn>, sites: Vec<NativeSite>) -> InterpProgram {
    // The entries stay the interpreter's, which enters a body's compiled
    // code where compiled code may run (`exec::native_ok`); `data` is the
    // body, where `coil_native_defer_pc` finds its cleanup pad.
    let mut p = prepare_from(bodies, body_ids, None, compiled, sites);
    // A body only the interpreter refuses runs compiled.
    let missing: Vec<NativeEntry> = p
        .keep
        .bodies
        .iter()
        .filter(|b| b.refused && b.pc != u32::MAX)
        .filter_map(|b| compiled.get(&b.pc).map(|&entry| entry_for(b, entry)))
        .collect();
    p.entries.extend(missing);
    p
}

/// Make `bodies` runnable. `body_ids` maps a body's name to its
/// body id, as for `coil_native::jit`.
pub fn prepare(bodies: Vec<NativeBody>, body_ids: &HashMap<String, u32>) -> InterpProgram {
    prepare_with(bodies, body_ids, None)
}

/// [`prepare`], each body with its [`debug::BodyOps`] when a debugger runs it.
pub(crate) fn prepare_with(bodies: Vec<NativeBody>, body_ids: &HashMap<String, u32>, ops: Option<Vec<debug::BodyOps>>) -> InterpProgram {
    prepare_from(bodies, body_ids, ops, &HashMap::new(), Vec::new())
}

fn prepare_from(
    bodies: Vec<NativeBody>,
    body_ids: &HashMap<String, u32>,
    ops: Option<Vec<debug::BodyOps>>,
    native: &HashMap<u32, machine::native::NativeEntryFn>,
    mut sites: Vec<NativeSite>,
) -> InterpProgram {
    let mut ops = ops.map(Vec::into_iter);
    let bodies = if std::env::var_os("COIL_MIR_ARCHIVE_CHECK").is_some() { through_archive(bodies, body_ids) } else { bodies };
    let mut compiled = Vec::new();
    let mut refused = Vec::new();
    let labels = bodies.iter().filter_map(|b| b.entry).map(|l| l.0 as usize + 1).max().unwrap_or(0);
    let mut by_label = vec![u32::MAX; labels];
    let mut program = Arc::new(Program {
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        compiled_application: bodies.iter().all(|b| compiler::macros::is_memory_hook(&b.name)
            || body_ids.get(&b.name).is_some_and(|pc| native.contains_key(pc))),
        bodies: Vec::new(), by_label: Vec::new(), by_pc: HashMap::new(),
    });
    let at = Arc::as_ptr(&program);
    let mut built = Vec::with_capacity(bodies.len());
    for (i, b) in bodies.into_iter().enumerate() {
        if let Some(l) = b.entry {
            by_label[l.0 as usize] = i as u32;
        }
        let why = refusal(&b.mir);
        match why {
            Some(why) => refused.push((b.name.clone(), why)),
            None => compiled.push(b.name.clone()),
        }
        let pc = body_ids.get(&b.name).copied();
        let site_pc = common::site_body_id(body_ids, &b.name);
        let mut body = build_body(b.mir, at, pc, site_pc, &mut sites);
        body.ops = ops.as_mut().and_then(Iterator::next);
        body.native = pc.and_then(|pc| native.get(&pc).copied());
        built.push(body);
    }
    let p = Arc::get_mut(&mut program).expect("a program nothing else holds yet");
    p.by_pc = built.iter().enumerate().filter(|(_, b)| b.pc != u32::MAX && !b.refused && !is_generator(&b.mir)).map(|(i, b)| (b.pc as usize, i as u32)).collect();
    p.bodies = built;
    p.by_label = by_label;
    let entries = program
        .bodies
        .iter()
        .filter(|b| b.pc != u32::MAX && !b.refused)
        .map(|b| entry_for(b, exec::entry))
        .collect();
    InterpProgram { entries, compiled, refused, sites, keep: program }
}

/// `b`'s entry, run by `entry`.
fn entry_for(b: &Body, entry: machine::native::NativeEntryFn) -> NativeEntry {
    NativeEntry {
        pc: b.pc,
        arity: b.mir.params.len() as u16,
        // Any call may reach a host call that waits.
        suspends: true,
        reads: b.reads as u16,
        ret_words: if b.mir.ret_hi_ty.is_some() { 2 } else { 1 },
        generator: is_generator(&b.mir),
        cleanup: b.pad.is_some(),
        entry,
        data: std::ptr::from_ref(b) as usize,
        twin: 0,
    }
}

/// `value`'s position in a frame's registers.
#[inline(always)]
pub(crate) fn reg(v: ValueId) -> usize {
    v.index()
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::{MirBlock, MirTy};
    use machine::native::{NATIVE_STACK_BUDGET, NativeCtx};

    /// `f(v0, v1)`: two `rc.inc v0`, then `rc.dec v0 if v1`; returns `v1`.
    /// `g(v0)`: `rc.dec v0`.
    fn counting_bodies() -> Vec<NativeBody> {
        let body = |name: &str, label: u32, ops: Vec<MirInst>, params: u32| {
            let mut f = MirFunc::new(name);
            f.blocks.clear();
            f.types = vec![MirTy::HeapRef];
            f.types.resize(params as usize + ops.len(), MirTy::Bool);
            f.params = (0..params).map(ValueId).collect();
            f.ret_ty = Some(MirTy::Bool);
            let mut b = MirBlock::new(BlockId(0));
            b.insts = ops;
            b.term = Some(Terminator::Return { lo: Some(ValueId(params - 1)), hi: None, more: Vec::new() });
            f.blocks.push(b);
            NativeBody { name: name.into(), entry: Some(Label(label)), mir: f }
        };
        let f = vec![
            MirInst::RcInc { dest: ValueId(2), src: ValueId(0), guard: None },
            MirInst::RcInc { dest: ValueId(3), src: ValueId(0), guard: None },
            MirInst::RcDec { dest: ValueId(4), src: ValueId(0), guard: Some(ValueId(1)) },
        ];
        let g = vec![MirInst::RcDec { dest: ValueId(1), src: ValueId(0), guard: None }];
        vec![body("f", 0, f, 2), body("g", 1, g, 1)]
    }

    /// The reference count ops (plan step 3), as `coil_native`'s test of
    /// the same bodies: an increment, a guarded decrement that applies only
    /// when its guard is true, and a decrement of the last owner that
    /// frees the object.
    #[test]
    fn the_count_ops_move_the_count_and_the_last_one_frees() {
        let mut heap = machine::Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        let (obj, _) = heap.alloc(machine::ObjString::from("counted"), machine::Object::String);
        obj.rc_inc();
        let pcs = HashMap::from([("f".to_string(), 0u32), ("g".to_string(), 1u32)]);
        let p = prepare(counting_bodies(), &pcs);
        assert!(p.refused.is_empty(), "refused: {:?}", p.refused);
        let call = |heap: &mut machine::Heap, pc: u32, args: &[u64]| {
            let e = p.entries.iter().find(|e| e.pc == pc).expect("entry");
            let marker = 0u8;
            let mut ctx = NativeCtx::new((std::ptr::addr_of!(marker) as u64).saturating_sub(NATIVE_STACK_BUDGET));
            ctx.heap = heap;
            ctx.entry_data = e.data as u64;
            let mut fuel = u64::MAX;
            ctx.fuel = &mut fuel;
            // SAFETY: `e` runs a body of `args.len()` parameters.
            unsafe { (e.entry)(&mut ctx, args.as_ptr()) };
            assert_eq!(ctx.bail, 0);
        };
        call(&mut heap, 0, &[obj.addr(), 0]);
        assert_eq!(obj.rc_count(), 3, "the guarded decrement did not run");
        call(&mut heap, 0, &[obj.addr(), 1]);
        assert_eq!(obj.rc_count(), 4);
        let live = heap.live_object_count();
        for _ in 0..3 {
            call(&mut heap, 1, &[obj.addr()]);
        }
        assert_eq!((obj.rc_count(), heap.live_object_count()), (1, live));
        call(&mut heap, 1, &[obj.addr()]);
        assert_eq!(heap.live_object_count(), live - 1, "the last owner's decrement frees it");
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

    /// The same bodies as `coil_native`'s test: a direct call reads three
    /// and four result words, a tail call passes four on, and the entry of
    /// a four-word body panics rather than hand back two of them.
    #[test]
    fn a_direct_call_reads_three_and_four_words() {
        let pcs = HashMap::from([("sum3".to_string(), 0u32), ("sum4".to_string(), 1u32), ("wide4".to_string(), 2u32)]);
        let p = prepare(wide_bodies(), &pcs);
        assert!(p.refused.is_empty(), "refused: {:?}", p.refused);
        let run = |pc: u32, args: &[u64]| {
            let e = p.entries.iter().find(|e| e.pc == pc).expect("entry");
            let marker = 0u8;
            let mut ctx = NativeCtx::new((std::ptr::addr_of!(marker) as u64).saturating_sub(NATIVE_STACK_BUDGET));
            ctx.entry_data = e.data as u64;
            let mut fuel = u64::MAX;
            ctx.fuel = &mut fuel;
            let mut heap = machine::Heap::default();
            ctx.heap = &mut heap;
            let mut trace = Vec::new();
            ctx.trace = &mut trace;
            // SAFETY: `e` runs a body of `args.len()` parameters.
            let out = unsafe { (e.entry)(&mut ctx, args.as_ptr()) };
            (ctx.bail, out)
        };
        for x in [7i64, -3, 1 << 20] {
            let (s3, s4) = wide_sums(x);
            assert_eq!(run(0, &[x as u64]), (0, s3), "sum3({x})");
            assert_eq!(run(1, &[x as u64]), (0, s4), "sum4({x})");
        }
        assert_ne!(run(2, &[7]).0, 0, "an entry of a four-word body panics");
    }
}
