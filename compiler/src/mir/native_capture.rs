//! Hand each body's MIR to a native backend (`coil-native`).
//!
//! While a capture is open (`coil`), the pipeline
//! copies every body's MIR, as lowered from HIR. The backend reads the bodies it can compile and maps them to the
//! entry ids by name.

use std::cell::RefCell;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use super::MirFunc;
use super::inline_scopes::InlineScopes;
use crate::bodies::Label;
use crate::opt::OptimizeOptions;

/// One function body's MIR.
#[derive(Clone, Debug)]
pub struct NativeBody {
    /// Function name, as in the compiler's entry table.
    pub name: String,
    /// Label `CALL`s of this body target (`MirInst::Call::target`).
    pub entry: Option<Label>,
    pub mir: MirFunc,
}

/// An open capture.
struct Capture {
    bodies: Vec<NativeBody>,
    /// Keep each body as lowered, with no MIR pass run on it.
    raw: bool,
    /// The options the bodies were compiled with, and the program's inline
    /// scopes: for the generators that run in place, once every body is here.
    opts: Option<OptimizeOptions>,
    scopes: Option<InlineScopes>,
}

impl Capture {
    fn new(raw: bool) -> Self {
        Self { bodies: Vec::new(), raw, opts: None, scopes: None }
    }
}

thread_local! {
    static NATIVE_CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    /// The memory strategy [`take_native_capture`] finishes bodies for
    /// ([`set_native_memory`]).
    static NATIVE_MEMORY: std::cell::Cell<common::MemoryStrategy> = const { std::cell::Cell::new(common::MemoryStrategy::Counting) };
    /// Whether the program links the runtime written in Coil
    /// ([`set_coil_runtime`]).
    static COIL_RUNTIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether [`take_native_capture`] gives bodies `$words` call twins
    /// ([`set_wide_twins`]).
    static WIDE_TWINS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}


/// Whether the captured bodies get `$words` call twins
/// ([`super::wide_ret`]), on by default. A WebAssembly module takes calls of
/// up to two result words (docs/internals/wasm.md, "How a module is built").
pub fn set_wide_twins(on: bool) {
    WIDE_TWINS.with(|c| c.set(on));
}

/// The program carries the runtime written in Coil
/// (docs/internals/coil-runtime-aot.md): the
/// pipeline takes in its module ([`crate::macros::RT_MODULE`]) and keeps
/// the bodies of its entries ([`common::RUNTIME_ENTRIES`]).
pub fn set_coil_runtime(on: bool) {
    COIL_RUNTIME.with(|c| c.set(on));
}

/// Whether [`set_coil_runtime`] is on for this thread.
pub fn coil_runtime() -> bool {
    COIL_RUNTIME.with(std::cell::Cell::get)
}

/// The memory strategy the program's bodies are compiled for (`--memory`):
/// its capabilities decide whether [`take_native_capture`] inserts count
/// operations and reuse. Compile-time evaluation ([`peek_native_capture`])
/// always counts, as the compiler's own heap does.
pub fn set_native_memory(memory: common::MemoryStrategy) {
    NATIVE_MEMORY.with(|m| m.set(memory));
}

/// The strategy [`set_native_memory`] set on this thread.
pub fn native_memory() -> common::MemoryStrategy {
    NATIVE_MEMORY.with(std::cell::Cell::get)
}

/// Start capturing for a backend that optimizes (drops an earlier capture).
pub fn start_native_capture() {
    NATIVE_CAPTURE.with(|c| *c.borrow_mut() = Some(Capture::new(false)));
}

/// Start capturing bodies as lowered from HIR, with no MIR pass run on them
/// (drops an earlier capture): what the WebAssembly engine runs at `-O 0`, so that
/// its output is the reference the optimized engines are compared against. A
/// bug in a pass cannot then hide on both sides of the comparison.
pub fn start_raw_capture() {
    NATIVE_CAPTURE.with(|c| *c.borrow_mut() = Some(Capture::new(true)));
}

/// Run `f` with the capture closed: a program compiled inside another
/// (a macro's expansion program) has bodies and labels of its own, which
/// the outer program's capture must not take.
pub fn without_native_capture<R>(f: impl FnOnce() -> R) -> R {
    // A nested compiler (for example a user macro) chooses its own
    // strategy. Restore both parts of the parent even on unwind.
    // It runs as WebAssembly.
    struct Restore(Option<Capture>, common::MemoryStrategy, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            NATIVE_CAPTURE.with(|c| *c.borrow_mut() = self.0.take());
            set_native_memory(self.1);
            set_coil_runtime(self.2);
        }
    }
    let _restore = Restore(NATIVE_CAPTURE.with(|c| c.borrow_mut().take()), native_memory(), coil_runtime());
    set_coil_runtime(false);
    f()
}

/// Any capture is open: the compile hands its bodies over.
pub(crate) fn capture_open() -> bool {
    NATIVE_CAPTURE.with(|c| c.borrow().is_some())
}

/// End the capture and return its bodies.
pub fn take_native_capture() -> Vec<NativeBody> {
    let Some(c) = NATIVE_CAPTURE.with(|c| c.borrow_mut().take()) else { return Vec::new() };
    finished(c.bodies, c.raw, native_memory(), c.opts.as_ref().map(|o| (o, c.scopes.as_ref())))
}

/// The bodies captured so far, with the capture left open: compile-time
/// evaluation runs in the middle of a compile.
pub fn peek_native_capture() -> Vec<NativeBody> {
    let (bodies, raw) = NATIVE_CAPTURE.with(|c| c.borrow().as_ref().map(|c| (c.bodies.clone(), c.raw))).unwrap_or_default();
    for_evaluation(bodies, raw)
}

/// `bodies` as compile-time evaluation runs them, whatever the program is
/// compiled for: counted, and without `$words` twins, which its engine
/// (WebAssembly) has no place for.
fn for_evaluation(bodies: Vec<NativeBody>, raw: bool) -> Vec<NativeBody> {
    let twins = WIDE_TWINS.with(|t| t.replace(false));
    let bodies = finished(bodies, raw, common::MemoryStrategy::Counting, None);
    set_wide_twins(twins);
    bodies
}

/// `bodies` as an engine runs them. A raw capture keeps every call's
/// one-word result object; an optimized one passes and returns small
/// objects of immediates in registers ([`super::wide_ret`]). A `memory`
/// strategy that keeps no counts gets no count operations, and one that
/// counts only some objects no reuse. With `opts` a generator read where it
/// is made runs there ([`super::generator_inline`]).
fn finished(mut bodies: Vec<NativeBody>, raw: bool, memory: common::MemoryStrategy, opts: Option<(&OptimizeOptions, Option<&InlineScopes>)>) -> Vec<NativeBody> {
    if !raw {
        if WIDE_TWINS.with(std::cell::Cell::get) {
            super::wide_ret::wide_call_twins(&mut bodies);
        }
        super::generator_protocol::specialize(&mut bodies);
        if let Some((opts, scopes)) = opts {
            super::generator_inline::inline(&mut bodies, opts, scopes);
        }
    }
    // Frames own their words (reference counts plan step 4); a tail call
    // enters its callee's twin that owns its parameters.
    let policy = crate::bootstrap_memory_capabilities(memory);
    if policy.counts {
        let owning = super::rc_insert::owning_tail_twins(&mut bodies);
        super::rc_insert::insert_rc_all(bodies.iter_mut().map(|b| (b.entry, &mut b.mir)), &owning);
        super::rc_insert::drop_unused_twins(&mut bodies, &owning);
    }
    // Read by the count insertion only, and not in the archive: a cleanup
    // pad's too.
    for body in &mut bodies {
        let mut f = Some(&mut body.mir);
        while let Some(g) = f {
            g.scalar_words.clear();
            f = g.cleanup.as_deref_mut();
        }
    }
    // A dead enum's slot goes to the enum built next to its death, when
    // every object is counted (an arena reuses nothing).
    for body in bodies.iter_mut().filter(|_| policy.counts_all) {
        super::rc_reuse::insert_reuse(&mut body.mir);
    }
    for body in &bodies {
        super::specialize::check_after_rc(&body.mir);
    }
    bodies
}

/// `bodies` as lowered, finished for `memory` as [`take_native_capture`]
/// finishes an optimized capture's, without the MIR passes: what the
/// `#[no_alloc]` check reads, the same at every optimization level.
pub(crate) fn finish_for_check(bodies: Vec<NativeBody>, memory: common::MemoryStrategy) -> Vec<NativeBody> {
    finished(bodies, false, memory, None)
}

/// A raw capture for compile-time evaluation, closed when this drops, so a
/// compile that fails or panics leaves none open. With a capture already
/// open this does nothing, and evaluation reads that one.
pub struct ComptimeCapture {
    owner: bool,
}

impl ComptimeCapture {
    pub fn open() -> Self {
        let owner = !capture_open();
        if owner {
            NATIVE_CAPTURE.with(|c| *c.borrow_mut() = Some(Capture::new(true)));
        }
        Self { owner }
    }

    /// End the capture and return its bodies as evaluation runs them.
    pub fn take(mut self) -> Vec<NativeBody> {
        self.owner = false;
        let (bodies, raw) = NATIVE_CAPTURE.with(|c| c.borrow_mut().take()).map(|c| (c.bodies, c.raw)).unwrap_or_default();
        for_evaluation(bodies, raw)
    }
}

impl Drop for ComptimeCapture {
    fn drop(&mut self) {
        if self.owner {
            NATIVE_CAPTURE.with(|c| *c.borrow_mut() = None);
        }
    }
}

/// Record `bodies` when a capture is open. Unless it is a raw one
/// ([`start_raw_capture`]), each comes after the MIR passes
/// ([`super::specialize::optimize_mir`]) at `opts`' level: native code
/// gets the same loop rewrites (vector loops, byte scans, bulk copies and
/// fills, which call the runtime's kernels). A generator, a debugger's or
/// a coverage build's keep their MIR as lowered. A body with a cleanup pad
/// takes the passes: its pad reads only the homes the body stores, and
/// every pass keeps a `HomeStore` where it is, ahead of what may panic
/// after it (#3201).
pub fn capture_native_bodies<'a>(bodies: impl Iterator<Item = (&'a str, Option<Label>, MirFunc)>, opts: &OptimizeOptions, scopes: Option<&InlineScopes>) {
    NATIVE_CAPTURE.with(|c| {
        if let Some(capture) = c.borrow_mut().as_mut() {
            let raw = capture.raw;
            if !raw {
                capture.opts = Some(opts.clone());
                capture.scopes = scopes.cloned();
            }
            let first = capture.bodies.len();
            capture.bodies.extend(bodies.map(|(name, entry, mut mir)| {
                super::specialize::check_lowered(&mir);
                if !raw && optimizable(&mir) {
                    super::specialize::optimize_mir(&mut mir, opts);
                }
                NativeBody { name: name.to_string(), entry, mir }
            }));
            if !raw && opts.mir_loop {
                hoist_across_calls(&mut capture.bodies[first..]);
            }
            if !raw && opts.mir_fold {
                fold_call_results(&mut capture.bodies, first);
            }
        }
    });
}

/// What a direct call returns, where every return of its callee is
/// bounded (a checked `ensures result >= 0`, a constant on each path):
/// the caller's compares of that result fold ([`super::cond_fold_with`]).
/// Callees come from every body captured so far; only the new ones
/// (`first..`) change. A body a debugger or a generator keeps as lowered
/// stays as it is.
fn fold_call_results(bodies: &mut [NativeBody], first: usize) {
    let returns: HashMap<Label, (i64, i64)> = bodies
        .iter()
        .filter_map(|b| Some((b.entry?, super::return_range(&b.mir)?)))
        .collect();
    if returns.is_empty() {
        return;
    }
    for body in &mut bodies[first..] {
        if optimizable(&body.mir) && super::cond_fold_with(&mut body.mir, &returns) > 0 {
            super::specialize::check_after(&body.mir, "cond_fold (call results)");
        }
    }
}

/// A field may stay unchanged even when its value is used by impure
/// code (#3333). Find the direct callees that never replace a field on
/// return. Their calls stay in place, but the caller can load a buffer
/// handle (and take its reference count) just once before a loop.
fn hoist_across_calls(bodies: &mut [NativeBody]) {
    use super::{MirInst, Terminator};

    // A finalizer can write through a static at an allocation or release.
    if bodies.iter().any(|b| b.name.ends_with("::drop")) {
        return;
    }
    let mut preserves: HashSet<_> = bodies.iter().filter_map(|b| b.entry).collect();
    let mut callers: HashMap<Label, Vec<Label>> = HashMap::default();
    let mut writes = Vec::new();
    for body in bodies.iter() {
        let Some(entry) = body.entry else { continue };
        let f = &body.mir;
        let calls = f.call_facts();
        // An out-of-range panic cannot reach the caller's next iteration.
        let mut returning = f.blocks.iter().filter(|b| !matches!(b.term, Some(Terminator::Unreachable)));
        if f.cleanup.is_some() || !optimizable(f) || returning.any(|b| b.insts.iter().any(|i| match i {
            MirInst::Call { target, .. } if preserves.contains(target) => {
                callers.entry(*target).or_default().push(entry);
                false
            }
            // Appending never replaces a field, even when it moves the elements.
            MirInst::ArrayPush { .. } => false,
            _ => i.writes_fields(&calls),
        })) {
            writes.push(entry);
        }
    }
    while let Some(entry) = writes.pop() {
        if preserves.remove(&entry) {
            writes.extend(callers.remove(&entry).unwrap_or_default());
        }
    }
    for body in bodies {
        let f = &mut body.mir;
        let insts = f.blocks.iter().flat_map(|b| &b.insts);
        if insts.clone().any(|i| matches!(i, MirInst::ProductLoad { .. }))
            && insts.clone().any(|i| matches!(i, MirInst::Call { target, .. } if preserves.contains(target)))
            && optimizable(f)
        {
            super::licm::licm_with_callees(f, &preserves);
            super::specialize::check_after(f, "licm_with_callees");
        }
    }
}

/// Whether native code takes `func` through the dense passes.
pub(super) fn optimizable(func: &MirFunc) -> bool {
    let yields = func.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, super::MirInst::Yield { .. }));
    !yields && !func.debug_keep && !func.keep_lines && func.emit_refusal.is_none()
}

/// A [`super::MirInst::ByteScan`] or [`super::MirInst::VecLoop`] as the
/// the vector scan / loop runs it, over a frame of word slots native code
/// fills: slot 0 is the loop's `dest` (a reduce's or push's start value
/// goes in first), slot 1 its block position (`pos`), and `inputs[i]` is
/// in slot `2 + i`.
#[derive(Clone, Debug)]
pub struct VectorOp {
    pub inputs: Vec<super::ValueId>,
    /// The start value slot 0 takes (`VecLoop` reduce / push).
    pub start: Option<super::ValueId>,
    /// The body words, each `opcode | operand << 32`.
    pub body: Vec<u64>,
    /// The op's first operand byte: the body length with the scan's /
    /// loop's flags (`common::simd::SCAN_*` / `LOOP_POS`).
    pub flags: u8,
    /// The `kind` the runtime's lane entry takes: [`common::simd::VECTOR_SCAN`],
    /// [`common::simd::VECTOR_LOOP`], or the latter with
    /// [`common::simd::VECTOR_LOOP_STOP`] for a loop that stops at a lane
    /// that would trap and returns that lane (`VecLoop::stop`).
    pub kind: u64,
}

/// `inst` as a [`VectorOp`]: `None` for another inst or a body the runtime's
/// encoding cannot hold.
pub fn vector_op(inst: &super::MirInst) -> Option<VectorOp> {
    use super::inst::VecLoopKind;
    let mut inputs: Vec<super::ValueId> = Vec::new();
    for v in inst.operands() {
        if !inputs.contains(&v) {
            inputs.push(v);
        }
    }
    if inputs.len() + 2 > usize::from(u8::MAX) {
        return None;
    }
    let len = inputs.iter().chain(inst.dests().collect::<Vec<_>>().iter()).map(|v| v.index() + 1).max().unwrap_or(0);
    let mut regs = vec![0u8; len];
    for (i, v) in inputs.iter().enumerate() {
        regs[v.index()] = (i + 2) as u8;
    }
    let words = |body: Vec<common::LaneWord>| body.iter().map(|b| b.to_bits()).collect();
    match inst {
        super::MirInst::ByteScan { inclusive, backward, streams, scalars, expr, .. } => {
            let body = super::vector_body::byte_scan_body(expr, streams, scalars, &regs)?;
            let mut flags = body.len() as u8;
            if *inclusive {
                flags |= common::simd::SCAN_INCLUSIVE;
            }
            if *backward {
                flags |= common::simd::SCAN_BACKWARD;
            }
            Some(VectorOp { inputs, start: None, body: words(body), flags, kind: common::simd::VECTOR_SCAN })
        }
        super::MirInst::VecLoop { pos, stop, kind, .. } => {
            let p = if pos.is_some() { 1 } else { 0 };
            let body = super::vector_body::vec_loop_body(kind, &regs, 0, p)?;
            let start = match kind {
                VecLoopKind::Reduce { init, .. } | VecLoopKind::Push { out: init, .. } => Some(*init),
                VecLoopKind::Store { .. } => None,
            };
            let flags = body.len() as u8 | if pos.is_some() { common::simd::LOOP_POS } else { 0 };
            let kind = common::simd::VECTOR_LOOP | if stop.is_some() { common::simd::VECTOR_LOOP_STOP } else { 0 };
            Some(VectorOp { inputs, start, body: words(body), flags, kind })
        }
        _ => None,
    }
}

/// What `bodies` load through FFI: whether any calls into a shared library,
/// and the names `dload` is given as literals, in order, once each. `strings`
/// is the program's string table.
pub fn ffi_use(bodies: &[NativeBody], strings: &[String]) -> (bool, Vec<String>) {
    let mut uses = false;
    let mut names: Vec<String> = Vec::new();
    // The runtime written in Coil calls the C library, no library of the
    // program's.
    for b in bodies.iter().filter(|b| !common::is_runtime_body(&b.name)) {
        let literals: rustc_hash::FxHashMap<super::ValueId, u32> = b
            .mir
            .blocks
            .iter()
            .flat_map(|blk| &blk.insts)
            .filter_map(|i| match i {
                super::MirInst::String { dest, idx } => Some((*dest, *idx)),
                _ => None,
            })
            .collect();
        for inst in b.mir.blocks.iter().flat_map(|blk| &blk.insts) {
            if matches!(inst, super::MirInst::ExternCall { .. }) {
                uses = true;
                continue;
            }
            let super::MirInst::Ffi { op, args, .. } = inst else { continue };
            uses = true;
            if *op != super::MirFfiOp::Load {
                continue;
            }
            let name = args.first().and_then(|a| literals.get(a)).and_then(|&s| strings.get(s as usize));
            if let Some(name) = name
                && !names.contains(name)
            {
                names.push(name.clone());
            }
        }
    }
    (uses, names)
}

/// A `Call` of a captured body whose arguments are all constants.
#[derive(Clone, Debug)]
pub struct ConstCall {
    /// Index of its body in the capture, and its block and op there.
    at: (usize, usize, usize),
    /// The body it is in.
    pub body: String,
    pub target: Label,
    pub args: Vec<ConstArg>,
    pub loc: common::DebugLoc,
}

/// A constant argument: a word, or an index in the string table.
#[derive(Clone, Copy, Debug)]
pub enum ConstArg {
    Word(u64),
    Text(u32),
}

/// What a [`ConstCall`] computed.
pub enum ConstResult {
    Word(u64),
    Text(u32),
}

/// The one-word `Call`s of the open capture with constant arguments.
pub fn capture_const_calls() -> Vec<ConstCall> {
    NATIVE_CAPTURE.with(|c| {
        let c = c.borrow();
        let Some(capture) = c.as_ref() else { return Vec::new() };
        let mut out = Vec::new();
        for (bi, b) in capture.bodies.iter().enumerate() {
            let consts: HashMap<super::ValueId, ConstArg> = b
                .mir
                .blocks
                .iter()
                .flat_map(|blk| &blk.insts)
                .filter_map(|i| match i {
                    super::MirInst::Const { dest, c } => Some((*dest, ConstArg::Word(const_word(*c)))),
                    super::MirInst::String { dest, idx } => Some((*dest, ConstArg::Text(*idx))),
                    _ => None,
                })
                .collect();
            for (blk_i, blk) in b.mir.blocks.iter().enumerate() {
                for (i, inst) in blk.insts.iter().enumerate() {
                    let super::MirInst::Call { dest, dest_hi: None, target, args, .. } = inst else { continue };
                    let Some(args) = args.iter().map(|a| consts.get(a).copied()).collect::<Option<Vec<_>>>() else { continue };
                    out.push(ConstCall { at: (bi, blk_i, i), body: b.name.clone(), target: *target, args, loc: b.mir.op_loc(*dest) });
                }
            }
        }
        out
    })
}

fn const_word(c: super::MirConst) -> u64 {
    match c {
        super::MirConst::I64(v) => v as u64,
        super::MirConst::F64(bits) => bits,
        super::MirConst::Bool(b) => u64::from(b),
    }
}

/// Replace each call with what it computed, in the open capture.
pub fn replace_const_calls(results: &[(ConstCall, ConstResult)]) {
    NATIVE_CAPTURE.with(|c| {
        let mut c = c.borrow_mut();
        let Some(capture) = c.as_mut() else { return };
        for (call, result) in results {
            let (bi, blk, i) = call.at;
            let mir = &mut capture.bodies[bi].mir;
            let super::MirInst::Call { dest, .. } = mir.blocks[blk].insts[i] else { continue };
            let by_type = match (result, mir.ty(dest)) {
                (ConstResult::Text(idx), _) => Some(super::MirInst::String { dest, idx: *idx }),
                (ConstResult::Word(w), super::MirTy::F64) => Some(super::MirInst::Const { dest, c: super::MirConst::F64(*w) }),
                (ConstResult::Word(w), super::MirTy::Bool) => Some(super::MirInst::Const { dest, c: super::MirConst::Bool(*w != 0) }),
                (ConstResult::Word(w), super::MirTy::I64) => Some(super::MirInst::Const { dest, c: super::MirConst::I64(*w as i64) }),
                _ => None,
            };
            if let Some(inst) = by_type {
                mir.blocks[blk].insts[i] = inst;
            }
        }
    });
}

#[test]
fn nested_capture_restores_the_outer_memory_strategy() {
    use common::MemoryStrategy::{Counting, MarkSweep};
    without_native_capture(|| {
        set_native_memory(MarkSweep);
        start_native_capture();
        without_native_capture(|| {
            assert!(!capture_open());
            set_native_memory(Counting);
            start_raw_capture();
            assert!(capture_open());
        });
        assert!(capture_open());
        assert_eq!(native_memory(), MarkSweep);
    });
}
