//! One body's MIR as a wasm function.
//!
//! Every word is an `i64` local (a `float` on its bits); the first parameter
//! is the call's `NativeCtx`. Ops the emitter does not do inline call the
//! `coil_native_*` helper the interpreter calls for them, and a helper that
//! bailed sends the function out through its bail exit, as native code does
//! (`docs/internals/native.md`, "Panics").

use std::collections::HashMap;

use compiler::native_mir::{
    AllocCall, BlockId, Label, MirAllocKind, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, MirUnaryOp, Terminator, ValueId, alloc_call, is_generator, is_tail_call_inst, ty_of, word_kind,
};
use machine::native::{NO_SITE, NOT_AN_ENUM, NativeSite, TRAP_HELPER, TRAP_OVERFLOW};

use crate::cfg::{self, Cfg};
use crate::enc::{self, Code};
use crate::module::FuncType;
use crate::roots;

mod lanes;
mod maps;

pub const POLL_CHAIN: &str = "coil_wasi_poll_chain_v1";
pub const WIDE_SPILL: &str = "coil_wasi_wide_spill_v1";
pub const CALL_MIR_EMPTY: &str = "coil_wasi_call_mir_empty_v1";
pub const CALL_MIR_ARGS: &str = "coil_wasi_call_mir_v2";
pub const MIR_ENTER_ARGS: &str = "coil_wasi_mir_enter_v2";
pub const MIR_ENTER: &str = "coil_wasi_mir_enter_v1";
pub const MIR_COLLECT: &str = "coil_wasi_mir_collect_v1";
pub const MIR_CANCEL: &str = "coil_wasi_mir_cancel_v1";
pub const CALL_MIR: &str = "coil_wasi_call_mir_v1";
pub const APPLY: &str = "coil_wasi_apply_v1";
pub const ROOTS_ENTER: &str = "coil_wasi_roots_enter_v1";
pub const ROOTS_LEAVE: &str = "coil_wasi_roots_leave_v1";
pub const ACTIVE_CHAIN: &str = "coil_wasi_collect_chain_v2";
pub const COLLECT_CHAIN: &str = "coil_wasi_collect_chain_v1";

#[derive(Clone, Copy)]
pub struct Chain {
    pub apply: Option<u32>,
    pub mixed_apply: bool,
    pub wide: Option<u32>,
    pub enter: u32,
    pub leave: u32,
    pub collect: u32,
    pub active_chain: bool,
    pub poll: Option<u32>,
    pub mixed: Option<u32>,
    pub empty: Option<u32>,
    pub arrays: Option<(u32, u32)>,
    pub reverse: Option<(u32, u32, u32)>,
}

fn positions(f: &MirFunc) -> Vec<usize> {
    let max_id = f.blocks.iter().map(|b| b.id.0 as usize + 1).max().unwrap_or(0);
    let mut pos_of = vec![usize::MAX; max_id.max(f.entry.0 as usize + 1)];
    for (i, b) in f.blocks.iter().enumerate() {
        pos_of[b.id.0 as usize] = i;
    }
    pos_of
}

pub fn has_loop(f: &MirFunc) -> bool {
    cfg::analyze(f, &positions(f), &[]).is_ok_and(|cfg| cfg.loop_header.contains(&true))
}

pub fn explicit_collect(f: &MirFunc) -> bool {
    let id = common::host_native_id(common::GC_COLLECT_NATIVE);
    f.blocks.iter().flat_map(|b| &b.insts).any(|op| matches!(op,
        MirInst::HostInvoke { native_id, args, dest_hi: None, .. }
            if args.is_empty() && Some(usize::from(*native_id)) == id))
}

pub const COLLECT_PAIR: &str = "coil_wasi_collect_pair_v1";
pub const OFFER_DELEGATE: &str = "coil_wasi_offer_delegate_v1";
pub const OFFER_PARK: &str = "coil_wasi_offer_park_v1";
pub const POLL_MAIN: &str = "coil_wasi_poll_main_v1";
pub const COLLECT_MAIN: &str = "coil_wasi_collect_main_v1";
pub const WIDE_INDEX: &str = "coil_native_lane_index_wide";
pub const WIDE_STORE: &str = "coil_native_lane_store_wide";
pub const WIDE_PUSH: &str = "coil_native_lane_push_wide";

/// The runner's helpers a body may call, by name, with their wasm types.
pub const HELPERS: &[(&str, &[u8], &[u8])] = {
    use enc::{F64 as F, I32 as P, I64 as W};
    &[
        ("coil_native_unwind", &[P, W, W], &[]),
        ("coil_native_int_op", &[P, W, W, W], &[W]),
        ("coil_native_fmod", &[F, F], &[F]),
        ("coil_native_powf", &[F, F], &[F]),
        ("coil_native_claim", &[P, W, W], &[W]),
        ("coil_native_call_pc", &[P, W, P, W], &[W]),
        ("coil_native_collect", &[P], &[]),
        ("coil_native_rc", &[P, W, W], &[W]),
        ("coil_native_probe", &[P, W], &[W]),
        ("coil_native_panic", &[P, W, W], &[W]),
        ("coil_native_print", &[P, W], &[W]),
        ("coil_native_string", &[P, W], &[W]),
        ("coil_native_stringify", &[P, W, W], &[W]),
        ("coil_native_eq", &[P, W, W], &[W]),
        ("coil_native_host", &[P, W, W, P, W], &[W]),
        ("coil_native_product_load", &[P, W, W], &[W]),
        ("coil_native_enum_tag", &[W], &[W]),
        ("coil_native_free_early", &[P, W, W], &[W]),
        ("coil_native_index", &[P, W, W], &[W]),
        ("coil_native_view", &[W, W, P], &[W]),
        ("coil_native_inline_image", &[W, W, W, W, P], &[W]),
        ("coil_native_store_index", &[P, W, W, W], &[W]),
        ("coil_native_len", &[W], &[W]),
        ("coil_native_set_field", &[P, W, W, W], &[W]),
        ("coil_native_array_push", &[P, W, W], &[W]),
        ("coil_native_array_reserve", &[P, W, W], &[W]),
        ("coil_native_alloc", &[P, W, P, W, W], &[W]),
        ("coil_native_offer_slot", &[P, W], &[W]),
        ("coil_native_defer_pc", &[P, W, P, W], &[]),
        ("coil_native_interp_pc", &[P, W, P, W], &[W]),
        ("coil_native_cow", &[P, W, W], &[W]),
        ("coil_native_cow_field", &[P, W, W], &[W]),
        ("coil_native_cow_index", &[P, W, W], &[W]),
        ("coil_native_cow_pin", &[P, W], &[W]),
        ("coil_native_cow_unpin", &[P, W, W], &[W]),
        ("coil_native_cow_mark", &[P], &[W]),
        ("coil_native_cow_note", &[P, W, W], &[W]),
        ("coil_native_rc_reuse", &[P, W, W], &[W]),
        ("coil_native_call_value", &[P, W, P, W, W], &[W]),
        ("coil_native_vector", &[P, W, W, P, W, P, W, W, W], &[W]),
        ("coil_native_resume", &[P, W, W, W], &[W]),
        ("coil_native_coro_done", &[P, W], &[W]),
        ("coil_native_lane_index", &[P, W, W], &[W]),
        ("coil_native_lane_store", &[P, W, W, W, W, W, W, W], &[W]),
        ("coil_native_lane_push", &[P, W, W, W, W, W, W], &[W]),
        ("coil_native_lanes_to_words", &[P, W, W, W, W], &[W]),
        ("coil_native_call_apply", &[P, W, P, W, W], &[W]),
        ("coil_native_yield", &[P, W], &[W]),
        ("coil_native_park_new", &[W], &[W]),
        ("coil_native_park_frame", &[P, W, W, W, W], &[W]),
        ("coil_native_park_take", &[P, W], &[W]),
        ("coil_native_park_drop", &[W], &[]),
        ("coil_native_park_how", &[P], &[W]),
        ("coil_native_str_view", &[W, P], &[W]),
        ("coil_native_map_str_eq", &[W, W], &[W]),
    ]
};

/// Views a body drops one by one after a call ([`Lower::drop_views`]).
const FEW_VIEWS: usize = 4;

/// The most code one body may have: V8 refuses a function of more than
/// 7,654,321 bytes.
const MAX_BODY_BYTES: usize = 6_000_000;

/// What every body's code may refer to.
pub struct Env {
    /// Only built-in policies can use WASM's hard-coded nursery bump.
    pub custom_strategy: bool,
    /// Packaged program's main entry and optional runner helper.
    pub collect_main: Option<(u32, u32)>,
    pub offer_park: Option<u32>,
    pub offer_delegate: Option<u32>,
    pub poll_main: Option<u32>,
    /// Total word count and optional runner helper for one direct caller.
    pub collect_pair: Option<(usize, u32)>,
    pub chain: Option<Chain>,
    pub helpers: HashMap<&'static str, u32>,
    /// The module runs on the runtime written in Coil
    /// (`crate::coil_rt`): no interpreter to fall back on and no parking,
    /// and an entry takes its context and words as `i64`s.
    pub coil_rt: bool,
    /// The module runs threads on a shared memory.
    pub threads: bool,
    /// The program's objects are the tracing collector's (`MarkSweep` on
    /// the runtime written in Coil): each body keeps the words an object
    /// may be in a frame on the shadow stack ([`crate::roots`]).
    pub traces: bool,
    /// The helpers the code calls, by name ([`Env::helper`]).
    pub used: std::cell::RefCell<std::collections::BTreeSet<String>>,
    /// The host natives the code calls through `coil_native_host`.
    pub hosts: std::cell::RefCell<std::collections::BTreeSet<u16>>,
    /// The function that makes an extern call of each C signature
    /// ([`extern_key`]), on the runtime written in Coil (`crate::externs`).
    pub externs: HashMap<compiler::native_mir::MirExternSig, u32>,
    pub ctx_bail: u32,
    pub ctx_ret_hi: u32,
    pub ctx_gc_due: u32,
    pub ctx_statics: u32,
    pub ctx_statics_len: u32,
    /// `NativeCtx::heap`, the heap's span `[lo, hi)` and a header's count.
    pub ctx_heap: u32,
    pub heap_lo: u32,
    pub heap_hi: u32,
    pub header_count: u32,
    /// The heap's table of unit enums (`HEAP_UNIT_ENUMS_OFFSET`).
    pub unit_enums: u32,
    /// A header's flags byte (`HEADER_FLAGS_OFFSET`).
    pub header_flags: u32,
    /// What inline allocation reads ([`alloc_at`]): the context's counts
    /// and cursors, then `HeapCounts` and `Bump` offsets.
    pub alloc: [u32; 12],
    /// What compiled parking reads ([`park_at`]): the context's `park`,
    /// `parked`, `resume`, `resume_word`, `resume_how`, `gen_homes` and
    /// `gen_mask`.
    pub park: [u32; 7],
    /// `NativeCtx::calls`: the chain of call sites the runtime reads for a
    /// backtrace and a contract's blame.
    pub ctx_calls: u32,
    /// `NativeCtx::yield_more`: the words a yield carries beside its own.
    pub ctx_yield_more: u32,
    /// `NativeCtx::hash_seed`.
    pub hash_seed: u32,
    /// What in-place map ops read of a string ([`string_at`]): a header's
    /// kind byte, a string's kind, its hash word and that word's
    /// `HASH_SET` bit.
    pub string: [u32; 4],
    /// The host natives called straight, by id: their function indices
    /// (`crate::direct_natives`).
    pub direct: HashMap<u16, u32>,
    /// The module's `fold_mul` ([`fold_mul_body`]).
    pub fold_mul: u32,
    /// The runner's `machine::native::WASM32_LAYOUT`.
    pub layout: [u32; machine::native::WASM_LAYOUT_LEN],
    pub depth: u32,
    pub sp: u32,
    /// Where the code table's data is in memory (`crate::TABLE_DATA`).
    pub data_at: u32,
}

impl Env {
    /// Helper `name`'s function, noted as used.
    pub fn helper(&self, name: &str) -> u32 {
        if !self.used.borrow().contains(name) {
            self.used.borrow_mut().insert(name.to_string());
        }
        self.helpers[name]
    }
}

/// The C signature of `sig`, whichever function has it: [`Env::externs`]' key.
pub fn extern_key(sig: &compiler::native_mir::MirExternSig) -> compiler::native_mir::MirExternSig {
    compiler::native_mir::MirExternSig { symbol: String::new(), ..sig.clone() }
}

/// What a body's callers need of it.
#[derive(Clone)]
pub struct Callee {
    pub pc: Option<u32>,
    /// Its function index, when it has wasm code.
    pub func: Option<u32>,
    pub params: usize,
    pub words: usize,
    pub is_drop: bool,
    /// A call of it may park ([`crate::park::may_park`]).
    pub may_park: bool,
    pub collect_leaf: bool,
    pub collects: bool,
    pub mixed_call: bool,
}

/// A body's wasm type: `ctx`, then its parameters; one result per word.
pub fn body_type(params: usize, words: usize) -> FuncType {
    let mut p = vec![enc::I32];
    p.extend(std::iter::repeat_n(enc::I64, params));
    FuncType { params: p, results: vec![enc::I64; words] }
}

/// Words a body returns: one, or two with a `hi` word.
pub fn ret_words(f: &MirFunc) -> usize {
    if f.ret_hi_ty.is_some() { 2 } else { 1 }
}

/// Why `f` gets no wasm code, if it does not.
pub fn refusal(f: &MirFunc) -> Option<String> {
    refused(f, false)
}

/// [`refusal`], where `any_lane`s of a wide tuple compile, not only the
/// shape the runner's helpers are bound to ([`three_word_lane`]).
fn refused(f: &MirFunc, any_lane: bool) -> Option<String> {
    if let Some(why) = f.emit_refusal {
        return Some(why.to_string());
    }
    if is_generator(f) && f.ret_hi_ty.is_some() {
        return Some("a generator returning two words".to_string());
    }
    if f.home_base.is_some() {
        return Some("a cleanup pad (runs on the interpreter)".to_string());
    }
    if !f.ret_more_tys.is_empty() {
        return Some("a result of more than two words".to_string());
    }
    for b in &f.blocks {
        for i in &b.insts {
            if let Some(why) = inst_refusal(f, i, any_lane) {
                return Some(why);
            }
        }
        if b.term.is_none() {
            return Some("a block with no terminator".to_string());
        }
        if let Some(Terminator::Return { more, .. }) = &b.term
            && !more.is_empty()
        {
            return Some("a result of more than two words".to_string());
        }
    }
    None
}

/// [`refusal`] on the runtime written in Coil, where a generator's body
/// parks its frame at a yield (`crate::park::plan_yields`).
pub fn coil_rt_refusal(f: &MirFunc) -> Option<String> {
    if f.home_base.is_some() {
        // A cleanup pad: its homes are the record the runtime keeps
        // (`coil_rt::defer`), whose address its entry passes in.
        if f.cleanup.is_some() || !f.params.is_empty() {
            return Some("a cleanup pad with parameters or a `defer` of its own".to_string());
        }
        let mut f = f.clone();
        f.home_base = None;
        return refused(&f, true);
    }
    refused(f, true)
}

/// A cleanup pad on the runtime written in Coil ([`coil_rt_refusal`]).
fn coil_rt_pad(env: &Env, f: &MirFunc) -> bool {
    env.coil_rt && f.home_base.is_some()
}

/// The words of a wide lane element, in order.
fn wide(lo: ValueId, hi: ValueId, more: &[ValueId]) -> Vec<ValueId> {
    [lo, hi].iter().chain(more).copied().collect()
}

// The mask is by lane for a wide tuple. Bind the same flat shape on
// both sides of the helper boundary, including the integer word's type.
fn three_word_lane(f: &MirFunc, shape: &compiler::native_mir::MirLaneShape, array: ValueId, lo: ValueId, hi: ValueId, more: &[ValueId]) -> bool {
    let [last] = more else { return false };
    (shape.tag_mask, shape.payload_mask, shape.unit_mask) == (3, 0, 0)
        && [array, lo, hi].into_iter().all(|v| ty_of(f, v) == MirTy::HeapRef)
        && ty_of(f, *last) == MirTy::I64
}

fn inst_refusal(f: &MirFunc, i: &MirInst, any_lane: bool) -> Option<String> {
    let name = match i {
        MirInst::Const { .. }
        | MirInst::Cmp { .. }
        | MirInst::Select { .. }
        | MirInst::Unary { .. }
        | MirInst::Cast { .. }
        | MirInst::Phi { .. }
        | MirInst::KeepAlive { .. }
        | MirInst::ClearWord { .. }
        | MirInst::GcBarrier { .. }
        | MirInst::Probe { .. }
        | MirInst::RcInc { .. }
        | MirInst::RcDec { .. }
        | MirInst::Panic { .. }
        | MirInst::Print { .. }
        | MirInst::String { .. }
        | MirInst::Stringify { .. }
        | MirInst::StrEq { .. }
        | MirInst::HostInvoke { .. }
        | MirInst::ProductLoad { .. }
        | MirInst::MatchPayload { .. }
        | MirInst::LoadStatic { .. }
        | MirInst::StoreStatic { .. }
        | MirInst::FreeEarly { .. }
        | MirInst::Index { .. }
        | MirInst::StoreIndex { .. }
        | MirInst::ArrayLen { .. }
        | MirInst::HeapFieldStore { .. }
        | MirInst::ArrayPush { .. }
        | MirInst::Alloc { .. }
        | MirInst::AllocAt { .. }
        | MirInst::HomeLoad { .. }
        | MirInst::HomeStore { .. }
        | MirInst::Bin { .. }
        | MirInst::CodePtr { .. }
        | MirInst::Cow { .. }
        | MirInst::CowIndex { .. }
        | MirInst::CowPin { .. }
        | MirInst::CowUnpin { .. }
        | MirInst::RcReuse { .. }
        | MirInst::ResumeCoro { .. }
        | MirInst::Yield { .. }
        | MirInst::DoneCoro { .. }
        | MirInst::YieldWord { .. }
        | MirInst::ResumeWord { .. }
        | MirInst::LanesToWords { .. } => return None,
        // On the runtime written in Coil, but for what only a run knows.
        MirInst::ExternCall { .. } if any_lane => return None,
        MirInst::Ffi { op, .. } if any_lane && !matches!(op, compiler::native_mir::MirFfiOp::Invoke) => return None,
        MirInst::ByteScan { .. } | MirInst::VecLoop { .. } => {
            return compiler::native_mir::vector_op(i).is_none().then(|| "a vector op the runtime's encoding cannot hold".to_string());
        }
        MirInst::CallIndirect { args, .. } => {
            return (args.len() > 64).then(|| "an indirect call of more than 64 words".to_string());
        }
        MirInst::LanePush { dest, array, lo, hi, more, shape } => {
            if more.is_empty() {
                return None;
            }
            let supported = any_lane || (ty_of(f, *dest) == MirTy::HeapRef && three_word_lane(f, shape, *array, *lo, *hi, more));
            return (!supported).then(|| "unsupported wide lane push shape".to_string());
        }
        MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, shape } => {
            if dest_more.is_empty() {
                return None;
            }
            let supported = any_lane || (ty_of(f, *index) == MirTy::I64 && three_word_lane(f, shape, *array, *dest, *dest_hi, dest_more));
            return (!supported).then(|| "unsupported wide lane index shape".to_string());
        }
        MirInst::LaneStore { dest, array, index, lo, hi, more, shape } => {
            if more.is_empty() {
                return None;
            }
            let supported = any_lane || (ty_of(f, *dest) == MirTy::Bool && ty_of(f, *index) == MirTy::I64
                && three_word_lane(f, shape, *array, *lo, *hi, more));
            return (!supported).then(|| "unsupported wide lane store shape".to_string());
        }
        MirInst::Call { dest_more, .. } => {
            return (!dest_more.is_empty()).then(|| "a call of more than two result words".to_string());
        }
        other => format!("{other:?}"),
    };
    let op = name.split([' ', '{', '(']).next().unwrap_or("op").to_string();
    Some(format!("`{op}` (not compiled yet)"))
}

/// The state of one body's lowering.
pub struct Lower<'a> {
    env: &'a Env,
    f: &'a MirFunc,
    callees: &'a [Callee],
    by_label: &'a HashMap<Label, usize>,
    /// `pos_of[block id]`.
    pos_of: Vec<usize>,
    cfg: Cfg,
    /// Each value's local.
    loc: Vec<u32>,
    /// Scratch `i64` locals.
    t0: u32,
    t1: u32,
    /// The words of a helper call.
    spt: u32,
    /// [`Self::frame_cost`].
    cost: u32,
    /// Scratch `i32` locals of inline fast paths.
    u0: u32,
    u1: u32,
    u2: u32,
    u3: u32,
    /// Temporaries of φ copies.
    phi_tmp: Vec<u32>,
    /// The word views of the arrays the body indexes, by array value:
    /// locals of the view's state ([`VIEW_NONE`], [`VIEW_LOAD`],
    /// [`VIEW_STORE`], [`VIEW_OTHER`]), its `i32` element pointer and its
    /// length. A view is taken at the first access that needs it and
    /// dropped when the value is set again or after any call, which may
    /// move the array's storage.
    views: HashMap<ValueId, View>,
    /// An `i32` local counting the calls made, when the body has more than
    /// [`FEW_VIEWS`] views: one add per call drops every view.
    calls: Option<u32>,
    words: usize,
    site_pc: Option<u32>,
    /// The body's entry id.
    pc: Option<u32>,
    /// The `i32` local with the address of the body's homes on the shadow
    /// stack, and their bytes there, when it has any.
    homes: Option<(u32, u32)>,
    /// The `i32` local with the address of the frame the tracing collector
    /// reads, and its slots ([`Env::traces`]).
    roots: Option<(u32, roots::Slots)>,
    pub sites: &'a mut Vec<NativeSite>,
    /// The code table's data (`crate::TABLE_DATA`).
    data: &'a mut Vec<u64>,
    /// One synchronous spill shared by the outer main's eligible sites.
    main_scratch: Option<i32>,
    /// The headers of the loops that poll for a collector on another thread
    /// ([`Self::still_poll`]).
    stills: std::collections::HashSet<BlockId>,
    c: Code,
    /// The structured context: each open `block` / `loop` / `if`, innermost last.
    ctx: Vec<Frame>,
    park: Option<Park>,
    /// The park site of the op being lowered: a bail there may be a park.
    park_site: Option<u32>,
    // The token is local to a fresh compiled invocation. Never save it
    // in a park record or restore it from shared spill storage.
    reverse: Option<(u32, u32, u32, u32)>,
    /// Locals past the parameters, by type.
    locals: Vec<u8>,
    /// The in-place host ops' locals, once one needs them.
    maps: Option<maps::Locals>,
}

/// Indexes in [`Env::layout`] (`machine::native::wasm_layout`).
mod lay {
    pub const A_KIND_AT: usize = 0;
    pub const A_KIND: usize = 1;
    pub const A_DATA_AT: usize = 2;
    pub const A_WORDS_TAG: usize = 3;
    pub const A_PTR_AT: usize = 4;
    pub const A_LEN_AT: usize = 5;
    pub const A_CAP_AT: usize = 6;
    pub const A_REFS_AT: usize = 7;
    pub const P_KIND_AT: usize = 8;
    pub const P_KIND: usize = 9;
    pub const P_ENUM_KIND: usize = 10;
    pub const P_ENUM_TAG_AT: usize = 11;
    pub const P_STORAGE_AT: usize = 12;
    pub const P_INLINE_TAG: usize = 13;
    pub const P_INLINE_LEN_AT: usize = 14;
    pub const P_INLINE_SLOTS_AT: usize = 15;
    pub const P_SPILL_TAG: usize = 16;
    pub const P_SPILL_PTR_AT: usize = 17;
    pub const P_SPILL_LEN_AT: usize = 18;
}

/// Indexes in [`Env::string`].
mod string_at {
    pub const KIND_AT: usize = 0;
    pub const KIND: usize = 1;
    pub const HASH_AT: usize = 2;
    pub const HASH_SET_BIT: usize = 3;
}

/// Indexes in [`Env::park`].
mod park_at {
    pub const PARK: usize = 0;
    pub const PARKED: usize = 1;
    pub const RESUME: usize = 2;
    pub const RESUME_WORD: usize = 3;
    /// `resume_how`, which `coil_native_park_how` reads.
    pub const RESUME_HOW: usize = 4;
    pub const GEN_HOMES: usize = 5;
    pub const GEN_MASK: usize = 6;
}

/// The locals and routes of a body that may park ([`crate::park`]).
struct Park {
    /// `i32` locals: the park site a resume goes to (`0`: none), the park
    /// record, the site parking now and a record made before a yield.
    rp: u32,
    rec: u32,
    ps: u32,
    prec: u32,
    // The incoming caller generation, never a managed word.
    token: Option<u32>,
    /// An `i64` local: what `yield from` sends.
    send: u32,
    has_send: u32,
    /// An `i32` local: the frame's `[next, site]` record on the shadow
    /// stack, which a call that may reach the runtime links into
    /// `NativeCtx::calls` while it runs, as native code does.
    calls: u32,
    sites: u32,
    /// Block position → its park site.
    site_of: HashMap<usize, u32>,
    /// Block position → the blocks a resume goes on to from there, with
    /// the sites each leads to.
    routes: HashMap<usize, Vec<(usize, Vec<u32>)>>,
}

/// Indexes in [`Env::alloc`].
mod alloc_at {
    pub const CTX_COUNTS: usize = 0;
    pub const CTX_BUMPS: usize = 1;
    pub const GATE: usize = 2;
    pub const FIN_WORDS: usize = 3;
    pub const FIN_LEN: usize = 4;
    pub const ALLOC_BYTES: usize = 5;
    pub const LIVE_COUNT: usize = 6;
    pub const BUMP_NEXT: usize = 7;
    pub const BUMP_END: usize = 8;
    pub const BUMP_FREE: usize = 9;
    pub const FREE_LINK: usize = 10;
    pub const BUMP_BYTES: usize = 11;
}

/// Which products [`Lower::product_view`] reads in place.
#[derive(Clone, Copy, PartialEq)]
enum Products {
    Instances,
    Enums,
    Either,
}

/// An array value's word view, as locals.
#[derive(Clone, Copy)]
struct View {
    state: u32,
    ptr: u32,
    len: u32,
    /// [`Lower::calls`] when it was taken: a call since drops it.
    taken: u32,
}

/// [`View::state`]: not taken (a local's zero).
const VIEW_NONE: i32 = 0;
/// A load's view.
const VIEW_LOAD: i32 = 1;
/// A store's view (a load's too): the runtime marked the array as a store
/// does.
const VIEW_STORE: i32 = 2;
/// An array of bytes ([`machine::VIEW_BYTES`]): the pointer and length
/// are its bytes'. A byte goes in place in either direction.
const VIEW_BYTES: i32 = 3;
/// An array of `f32`s ([`machine::VIEW_SINGLES`]): a load widens a single
/// in place, a store of a double that is exactly a single narrows it.
const VIEW_SINGLES: i32 = 4;
/// Not an array: every access takes the helper.
const VIEW_OTHER: i32 = 5;

/// A call's argument word.
enum Word {
    Value(ValueId),
    Local(u32),
}

#[derive(Clone, Copy, PartialEq)]
enum Frame {
    If,
    Loop(usize),
    BlockBefore(usize),
    /// The block a parking frame leaves to save its words.
    Park,
}

impl<'a> Lower<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(env: &'a Env, f: &'a MirFunc, park_sites: Option<&[BlockId]>, callees: &'a [Callee], by_label: &'a HashMap<Label, usize>, pc: Option<u32>, site_pc: Option<u32>, sites: &'a mut Vec<NativeSite>, data: &'a mut Vec<u64>) -> Result<Self, String> {
        let pos_of = positions(f);
        let mut cfg = cfg::analyze(f, &pos_of, &[])?;
        // A resume's way to each park site: from the entry through the
        // header of each loop the site is in, outermost first, so each loop
        // is entered at its header and the flow stays reducible.
        let mut site_of = HashMap::new();
        let mut routes: HashMap<usize, Vec<(usize, Vec<u32>)>> = HashMap::new();
        if let Some(ps) = park_sites {
            let entry = pos_of[f.entry.0 as usize];
            for (j, b) in ps.iter().enumerate() {
                let j = j as u32 + 1;
                let t = pos_of[b.0 as usize];
                site_of.insert(t, j);
                let mut from = entry;
                for &to in cfg.loops_in[t].iter().chain(std::iter::once(&t)) {
                    if to == from {
                        continue;
                    }
                    let r = routes.entry(from).or_default();
                    match r.iter_mut().find(|(x, _)| *x == to) {
                        Some((_, js)) => js.push(j),
                        None => r.push((to, vec![j])),
                    }
                    from = to;
                }
            }
            let mut extra = vec![Vec::new(); f.blocks.len()];
            for (&from, r) in &routes {
                extra[from] = r.iter().map(|(to, _)| *to).collect();
            }
            cfg = cfg::analyze(f, &pos_of, &extra)?;
        }
        let nparams = f.params.len() as u32;
        let mut loc = vec![u32::MAX; f.types.len()];
        for (i, p) in f.params.iter().enumerate() {
            if let Some(l) = loc.get_mut(p.index()) {
                *l = 1 + i as u32;
            }
        }
        let mut locals = Vec::new();
        let mut next = 1 + nparams;
        for l in &mut loc {
            if *l == u32::MAX {
                *l = next;
                next += 1;
                locals.push(enc::I64);
            }
        }
        let mut alloc = |t: u8, locals: &mut Vec<u8>| {
            let i = next;
            next += 1;
            locals.push(t);
            i
        };
        let t0 = alloc(enc::I64, &mut locals);
        let t1 = alloc(enc::I64, &mut locals);
        let spt = alloc(enc::I32, &mut locals);
        let u0 = alloc(enc::I32, &mut locals);
        let u1 = alloc(enc::I32, &mut locals);
        let u2 = alloc(enc::I32, &mut locals);
        let u3 = alloc(enc::I32, &mut locals);
        let phis = f.blocks.iter().map(|b| b.insts.iter().filter(|i| matches!(i, MirInst::Phi { .. })).count()).max().unwrap_or(0);
        let phi_tmp = (0..phis).map(|_| alloc(enc::I64, &mut locals)).collect();
        let mut views = HashMap::new();
        for b in &f.blocks {
            for i in &b.insts {
                let mut arrays = Vec::new();
                match i {
                    MirInst::Index { array, .. } | MirInst::StoreIndex { array, .. } | MirInst::ArrayLen { array, .. } => arrays.push(*array),
                    // The arrays a vector loop reads and stores in place.
                    MirInst::VecLoop { kind, .. } => lanes::arrays(kind, &mut arrays),
                    _ => {}
                }
                for array in arrays {
                    views.entry(array).or_insert_with(|| View { state: alloc(enc::I32, &mut locals), ptr: alloc(enc::I32, &mut locals), len: alloc(enc::I64, &mut locals), taken: alloc(enc::I32, &mut locals) });
                }
            }
        }
        // A few views are dropped one by one (no test on access); many by
        // the call counter, so a body with many arrays and calls does not
        // grow by their product.
        let calls = (views.len() > FEW_VIEWS).then(|| alloc(enc::I32, &mut locals));
        let homes = match coil_rt_pad(env, f) {
            true => Some((alloc(enc::I32, &mut locals), 0)),
            false => (!f.homes.is_empty()).then(|| (alloc(enc::I32, &mut locals), (f.homes.len() * 8).next_multiple_of(16) as u32)),
        };
        let roots = match env.traces {
            true => Some(roots::Slots::of(f, &pos_of, &cfg)).filter(|s| s.bytes() > 0).map(|s| (alloc(enc::I32, &mut locals), s)),
            false => None,
        };
        let park = park_sites.map(|ps| Park {
            rp: alloc(enc::I32, &mut locals),
            rec: alloc(enc::I32, &mut locals),
            ps: alloc(enc::I32, &mut locals),
            prec: alloc(enc::I32, &mut locals),
            token: env.chain.and_then(|c| c.poll).map(|_| alloc(enc::I64, &mut locals)),
            send: alloc(enc::I64, &mut locals),
            has_send: alloc(enc::I64, &mut locals),
            calls: alloc(enc::I32, &mut locals),
            sites: ps.len() as u32,
            site_of,
            routes,
        });
        let reverse = env.chain.and_then(|chain| {
            let (single, finish, cancel) = chain.reverse?;
            let start = if f.params.len() == 1 { single } else { chain.arrays?.1 };
            (park.is_some() && (1..=512).contains(&f.params.len())
                && f.params.iter().any(|&p| ty_of(f, p) == MirTy::HeapRef)
                && f.params.iter().all(|&p| matches!(ty_of(f, p), MirTy::HeapRef | MirTy::I64 | MirTy::Bool | MirTy::F64))
                && f.ret_ty == Some(MirTy::I64) && ret_words(f) == 1 && f.home_base.is_none()
                && !f.opaque_words && f.types.len() + f.homes.len() <= 512
                && callees.iter().any(|c| c.func.is_none()) && explicit_collect(f))
                .then(|| (alloc(enc::I64, &mut locals), start, finish, cancel))
        });
        let stills = if env.threads { compiler::native_mir::long_headers(f).into_iter().collect() } else { Default::default() };
        Ok(Self { stills, reverse, env, f, callees, by_label, pos_of, cfg, loc, t0, t1, spt, u0, u1, u2, u3, phi_tmp, views, calls, cost: 32 + 8 * (1 + f.params.len() + locals.len()) as u32, words: ret_words(f), site_pc, pc, homes, roots, sites, data, main_scratch: None, c: Code::default(), ctx: Vec::new(), park, park_site: None, locals, maps: None })
    }

    fn l(&self, v: ValueId) -> u32 {
        self.loc[v.index()]
    }

    fn get(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_get(l);
    }

    fn set(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_set(l);
        // Another array: its view is taken again.
        if let Some(view) = self.views.get(&v) {
            self.c.i32_const(VIEW_NONE).local_set(view.state);
        }
    }

    /// Drop every view: a call may have moved an array's storage.
    fn drop_views(&mut self) {
        match self.calls {
            Some(n) => {
                self.c.local_get(n).i32_const(1).i32_add().local_set(n);
            }
            None => {
                for view in self.views.values() {
                    self.c.i32_const(VIEW_NONE).local_set(view.state);
                }
            }
        }
    }

    /// Take `array`'s view for a load (or a store) unless it has one: from
    /// `coil_native_view`, which marks the array for a store as the
    /// runtime's own stores do.
    fn take_view(&mut self, array: ValueId, store: bool) {
        let view = self.views[&array];
        let want = if store { VIEW_STORE } else { VIEW_LOAD };
        self.c.local_get(view.state).i32_const(want).raw(enc::I32_LT_U);
        if let Some(calls) = self.calls {
            self.c.local_get(view.taken).local_get(calls).raw(enc::I32_NE).raw(enc::I32_OR);
        }
        self.c.if_();
        if let Some(calls) = self.calls {
            self.c.local_get(calls).local_set(view.taken);
        }
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(16).i32_sub().local_tee(self.spt).global_set(sp);
        self.get(array);
        self.c.i64_const(i64::from(store)).local_get(self.spt);
        self.c.call(self.env.helper("coil_native_view"));
        // The helper's state as the view's: plain (`want`), bytes,
        // singles or none.
        self.c.local_tee(self.t1).i64_const(machine::VIEW_PLAIN as i64).raw(enc::I64_EQ).if_();
        self.c.i32_const(want).local_set(view.state);
        self.c.else_();
        self.c.i32_const(VIEW_BYTES).i32_const(VIEW_SINGLES);
        self.c.local_get(self.t1).i64_const(machine::VIEW_BYTES as i64).raw(enc::I64_EQ).raw(enc::SELECT);
        self.c.i32_const(VIEW_OTHER);
        self.c.local_get(self.t1).i64_const(machine::VIEW_BYTES as i64).raw(enc::I64_EQ);
        self.c.local_get(self.t1).i64_const(machine::VIEW_SINGLES as i64).raw(enc::I64_EQ).raw(enc::I32_OR).raw(enc::SELECT);
        self.c.local_set(view.state);
        self.c.end();
        self.c.local_get(self.spt).i64_load(0).raw(enc::I32_WRAP_I64).local_set(view.ptr);
        self.c.local_get(self.spt).i64_load(8).local_set(view.len);
        self.release(16);
        self.c.end();
    }

    /// Push whether `index` is in `array`'s view (of words, for a load or
    /// a store as `store` says), after [`Self::take_view`].
    fn in_view(&mut self, array: ValueId, index: ValueId, store: bool) {
        let view = self.views[&array];
        self.c.local_get(view.state);
        if store {
            self.c.i32_const(VIEW_STORE).raw(enc::I32_EQ);
        } else {
            self.c.i32_const(VIEW_LOAD).i32_sub().i32_const(1).raw(enc::I32_LE_U);
        }
        self.get(index);
        self.c.local_get(view.len).raw(enc::I64_LT_U).raw(enc::I32_AND);
    }

    /// Push whether `index` is in `array`'s view of `kind`
    /// ([`VIEW_BYTES`] or [`VIEW_SINGLES`]), after [`Self::take_view`].
    fn in_kind(&mut self, array: ValueId, index: ValueId, kind: i32) {
        let view = self.views[&array];
        self.c.local_get(view.state).i32_const(kind).raw(enc::I32_EQ);
        self.get(index);
        self.c.local_get(view.len).raw(enc::I64_LT_U).raw(enc::I32_AND);
    }

    /// Push the address of element `index` of `array`'s view of `f32`s.
    fn single_at(&mut self, array: ValueId, index: ValueId) {
        let view = self.views[&array];
        self.c.local_get(view.ptr);
        self.get(index);
        self.c.raw(enc::I32_WRAP_I64).i32_const(2).raw(enc::I32_SHL).i32_add();
    }

    /// Push the address of byte `index` of `array`'s view of bytes.
    fn byte_at(&mut self, array: ValueId, index: ValueId) {
        let view = self.views[&array];
        self.c.local_get(view.ptr);
        self.get(index);
        self.c.raw(enc::I32_WRAP_I64).i32_add();
    }

    /// Push the address of element `index` of `array`'s view.
    fn element(&mut self, array: ValueId, index: ValueId) {
        let view = self.views[&array];
        self.c.local_get(view.ptr);
        self.get(index);
        self.c.raw(enc::I32_WRAP_I64).i32_const(3).raw(enc::I32_SHL).i32_add();
    }

    /// Set `v` from the word on the stack, as the interpreter's `set_word`:
    /// a `bool` word is `1` when its low byte is.
    fn set_word(&mut self, v: ValueId) {
        if ty_of(self.f, v) == MirTy::Bool {
            self.c.i64_const(0xff).raw(enc::I64_AND).i64_const(1).raw(enc::I64_EQ).raw(enc::I64_EXTEND_I32_U);
        }
        self.set(v);
    }

    fn zero(&mut self, v: ValueId) {
        self.c.i64_const(0);
        self.set(v);
    }

    fn ctx(&mut self) {
        self.c.local_get(0);
    }

    fn site(&mut self, loc: Option<common::DebugLoc>) -> u64 {
        match self.site_pc {
            Some(body_id) => {
                self.sites.push(NativeSite { body_id, loc: loc.unwrap_or(common::DebugLoc::unknown()) });
                (self.sites.len() - 1) as u64
            }
            None => NO_SITE,
        }
    }

    /// What a frame of this body is taken to use of the engine's stack: a
    /// word per local, and some.
    /// Fixed when the body's own locals are: scratch locals added on the
    /// way ([`Self::local`]) must not make a leave give back more than the
    /// entry took.
    fn frame_cost(&self) -> u32 {
        self.cost
    }

    /// Give the frame's stack budget, homes and call record back.
    fn leave(&mut self) {
        let d = self.env.depth;
        let cost = self.frame_cost() as i32;
        self.c.global_get(d).i32_const(cost).i32_add().global_set(d);
        if let Some((_, bytes)) = self.homes {
            self.release(bytes);
        }
        if let Some((_, slots)) = &self.roots {
            let bytes = slots.bytes();
            self.release(bytes);
        }
        if self.park.is_some() {
            self.release(16);
        }
    }

    /// Write `v`'s local to its slot of the collector's frame, if it has
    /// one ([`Self::roots`]): after each op that sets it.
    fn keep(&mut self, v: ValueId) {
        if let Some((fp, slots)) = &self.roots
            && let Some(at) = slots.at(v)
        {
            let l = self.l(v);
            self.c.local_get(*fp).local_get(l).i64_store(at);
        }
    }

    /// At a loop's back edge, when this thread allocated its room: collect,
    /// as native code's safepoints do. Every live word is in its slot.
    fn loop_poll(&mut self, from: BlockId) {
        if !self.env.traces {
            return;
        }
        self.release_poll(Some(self.f.term_loc(from)));
    }

    /// Before a call at a park site: link this frame's call site into
    /// `NativeCtx::calls`, so what the runtime reports meanwhile (a
    /// backtrace, a `requires`' blame) names this frame.
    fn push_call(&mut self, site: u64) {
        let (Some(p), Some(_)) = (&self.park, self.park_site) else { return };
        let cs = p.calls;
        let at = self.env.ctx_calls;
        self.c.local_get(cs);
        self.ctx();
        self.c.i64_load(at).i64_store(0);
        self.c.local_get(cs).i64_const(site as i64).i64_store(8);
        self.ctx();
        self.c.local_get(cs).raw(enc::I64_EXTEND_I32_U).i64_store(at);
    }

    /// Unlink [`Self::push_call`]'s record.
    fn pop_call(&mut self) {
        let (Some(p), Some(_)) = (&self.park, self.park_site) else { return };
        let cs = p.calls;
        self.ctx();
        self.c.local_get(cs).i64_load(0).i64_store(self.env.ctx_calls);
    }

    /// Leave through the bail exit: record `code` at `site`, give the
    /// frame's depth back and return zeros.
    fn bail(&mut self, code: u64, site: u64) {
        self.cancel_reverse();
        self.ctx();
        self.c.i64_const(code as i64).i64_const(site as i64).call(self.env.helper("coil_native_unwind"));
        // The armed `defer`s run on the interpreter, from the homes.
        if let (Some((hp, _)), Some(pc), true) = (self.homes, self.pc, self.f.cleanup.is_some()) {
            self.ctx();
            self.c.i64_const(i64::from(pc)).local_get(hp).i64_const(self.f.homes.len() as i64);
            self.call_helper("coil_native_defer_pc");
        }
        self.leave();
        for _ in 0..self.words {
            self.c.i64_const(0);
        }
        self.c.ret();
    }

    /// Bail when the last helper set the context's flag; at a park site,
    /// park when the flag says the call parked.
    fn check(&mut self, site: u64) {
        self.ctx();
        self.c.i64_load(self.env.ctx_bail).i64_eqz().i32_eqz().if_();
        if let (Some(j), Some(p)) = (self.park_site, &self.park) {
            let ps = p.ps;
            let e = self.env;
            self.ctx();
            self.c.i64_load(e.park[park_at::PARK]).i64_eqz().i32_eqz();
            self.ctx();
            self.c.i32_load(e.park[park_at::PARKED]).i32_const(0).raw(enc::I32_NE).raw(enc::I32_OR).if_();
            self.c.i32_const(j as i32).local_set(ps);
            // Past the two `if`s.
            let depth = self.ctx.iter().rev().position(|&fr| fr == Frame::Park).expect("a park site's body has its park exit") + 2;
            self.c.br(depth as u32).end();
        }
        self.bail(TRAP_HELPER, site);
        self.c.end();
    }

    /// An inline `RcInc` / `RcDec` of the word in `w`, an object or null
    /// (a tag bit allowed): the count of an object of this heap is read and
    /// written here, an immortal object's never; the runtime counts a word
    /// outside the heap's span (another thread's heap's object, or no
    /// object), an object another heap may name (`FLAG_XHEAP`, counted
    /// atomically), and a decrement that may release the object
    /// (`coil_native_rc`, typed last owner).
    fn rc_inline(&mut self, w: u32, dec: bool) {
        let (hp, o) = (self.u0, self.u1);
        let e = self.env;
        let runtime = |this: &mut Self, how: i64| {
            this.ctx();
            this.c.local_get(w).i64_const(how);
            this.call_helper("coil_native_rc");
            this.c.drop_();
        };
        // No alignment test, as native code's: a wasm32 object may be
        // 4-aligned. A word of an object type that names none (a function
        // value's table index, a static's address) is outside the span.
        self.c.block();
        self.c.local_get(w).i64_eqz().br_if(0);
        self.ctx();
        self.c.i32_load(e.ctx_heap).local_tee(hp).i32_eqz().br_if(0);
        self.c.local_get(w).local_get(hp).i64_load(e.heap_lo).raw(enc::I64_LT_U);
        self.c.local_get(w).local_get(hp).i64_load(e.heap_hi).raw(enc::I64_GE_U).raw(enc::I32_OR).if_();
        runtime(self, i64::from(dec));
        self.c.br(1).end();
        // `hp` is free again: it holds the count from here.
        let c = hp;
        self.c.local_get(w).raw(enc::I32_WRAP_I64).i32_const(-2).raw(enc::I32_AND).local_tee(o);
        self.c.i32_load8_u(e.header_flags).i32_const(i32::from(machine::FLAG_XHEAP)).raw(enc::I32_AND).if_();
        runtime(self, i64::from(dec));
        self.c.br(1).end();
        self.c.local_get(o).i32_load(e.header_count).local_tee(c).i32_const(-1).raw(enc::I32_EQ).br_if(0);
        if dec {
            self.c.local_get(c).i32_const(1).raw(enc::I32_LE_U).if_();
            runtime(self, 3);
            self.c.else_();
            self.c.local_get(o).local_get(c).i32_const(1).i32_sub().i32_store(e.header_count);
            self.c.end();
        } else {
            self.c.local_get(o).local_get(c).i32_const(1).i32_add().i32_store(e.header_count);
        }
        self.c.end();
    }

    /// Push whether the word in `w` lies in this heap's span `[lo, hi)`
    /// (its object is this heap's); `scratch`, an `i32` local, holds the
    /// heap. With no heap, its bounds are read at address 0 and ignored.
    fn in_span(&mut self, w: u32, scratch: u32) {
        let e = self.env;
        self.ctx();
        self.c.i32_load(e.ctx_heap).local_tee(scratch).i32_eqz().i32_eqz();
        self.c.local_get(w).local_get(scratch).i64_load(e.heap_lo).raw(enc::I64_GE_U).raw(enc::I32_AND);
        self.c.local_get(w).local_get(scratch).i64_load(e.heap_hi).raw(enc::I64_LT_U).raw(enc::I32_AND);
    }

    /// The slots of the product the word in `w` names, in place: their
    /// address in `u0` and their count in `u1`, the object's address in
    /// `u2`; both `0` when it is not this heap's object of the kinds
    /// `which` asks for (the helper reads it then).
    fn product_view(&mut self, w: u32, which: Products) {
        let (ptr, len, o, k) = (self.u0, self.u1, self.u2, self.u3);
        let e = self.env;
        let l = |i: usize| e.layout[i];
        self.c.i32_const(0).local_set(ptr).i32_const(0).local_set(len);
        self.c.block();
        self.c.local_get(w).i64_eqz().br_if(0);
        self.ctx();
        self.c.i32_load(e.ctx_heap).local_tee(o).i32_eqz().br_if(0);
        self.c.local_get(w).local_get(o).i64_load(e.heap_lo).raw(enc::I64_LT_U).br_if(0);
        self.c.local_get(w).local_get(o).i64_load(e.heap_hi).raw(enc::I64_GE_U).br_if(0);
        self.c.local_get(w).raw(enc::I32_WRAP_I64).i32_const(-2).raw(enc::I32_AND).local_tee(o);
        self.c.i32_load8_u(l(lay::P_KIND_AT)).local_set(k);
        match which {
            Products::Instances => {
                self.c.local_get(k).i32_const(l(lay::P_KIND) as i32).raw(enc::I32_NE).br_if(0);
            }
            Products::Enums => {
                self.c.local_get(k).i32_const(l(lay::P_ENUM_KIND) as i32).raw(enc::I32_NE).br_if(0);
            }
            Products::Either => {
                self.c.local_get(k).i32_const(l(lay::P_KIND) as i32).raw(enc::I32_NE);
                self.c.local_get(k).i32_const(l(lay::P_ENUM_KIND) as i32).raw(enc::I32_NE).raw(enc::I32_AND).br_if(0);
            }
        }
        self.c.local_get(o).i32_load8_u(l(lay::P_STORAGE_AT)).local_tee(k).i32_const(l(lay::P_INLINE_TAG) as i32).raw(enc::I32_EQ).if_();
        self.c.local_get(o).i32_load8_u(l(lay::P_INLINE_LEN_AT)).local_set(len);
        self.c.local_get(o).i32_const(l(lay::P_INLINE_SLOTS_AT) as i32).i32_add().local_set(ptr);
        self.c.else_();
        self.c.local_get(k).i32_const(l(lay::P_SPILL_TAG) as i32).raw(enc::I32_EQ).if_();
        self.c.local_get(o).i32_load(l(lay::P_SPILL_LEN_AT)).local_set(len);
        self.c.local_get(o).i32_load(l(lay::P_SPILL_PTR_AT)).local_set(ptr);
        self.c.end().end();
        self.c.end();
    }

    /// `dest = object.slot`: in place, else through the helper.
    fn product_load(&mut self, dest: ValueId, object: ValueId, slot: u32, loc: Option<common::DebugLoc>) {
        let w = self.l(object);
        self.product_view(w, Products::Either);
        self.has_slot(slot);
        self.c.if_();
        self.c.local_get(self.u0).i64_load(8 * slot);
        self.set_word(dest);
        self.c.else_();
        self.helper1(dest, "coil_native_product_load", &[object], &[u64::from(slot)], loc);
        self.c.end();
    }

    /// Allocate a nursery object of one fixed shape in place: an enum
    /// variant with `n` payload words `elems` (`instance` false, `id` its
    /// tag) or an instance of class `id` with `n` fields, `kinds` their
    /// packed kinds. Leaves `1` in `u1` and the object in `t0` when it did,
    /// `0` in `u1` when the helper must (no inline layout for the shape,
    /// the nursery gate closed, a class with a `drop`, a spent chunk with
    /// no freed slot). The shape's layout comes from the runtime at the
    /// site's first run (`coil_native_inline_image`) and stays in the
    /// code table's data: `[state, class, slot, size, words_at, image..]`,
    /// state `1` inline, `2` not.
    fn inline_alloc(&mut self, instance: bool, id: u32, kinds: u32, n: usize, elems: &[ValueId], owned: u32) {
        use alloc_at as a;
        let e = self.env;
        let rec = e.data_at + 8 * self.data.len() as u32;
        self.data.extend(std::iter::repeat_n(0, 5 + machine::native::WASM_IMAGE_WORDS));
        let (at, ok, cnt, cur) = (self.u0, self.u1, self.u2, self.u3);
        // The site's first run asks the runtime.
        self.c.i32_const(rec as i32).i64_load(0).i64_eqz().if_();
        self.c.i32_const(rec as i32).i64_const(2);
        self.c.i64_const(i64::from(instance)).i64_const(i64::from(id)).i64_const(i64::from(kinds)).i64_const(n as i64).i32_const(rec as i32 + 8);
        self.c.call(e.helper("coil_native_inline_image"));
        self.c.raw(enc::I64_SUB).i64_store(0);
        self.c.end();
        self.c.i32_const(0).local_set(ok);
        self.c.block();
        self.c.i32_const(rec as i32).i64_load(0).i64_const(1).raw(enc::I64_NE).br_if(0);
        self.ctx();
        self.c.i32_load(e.alloc[a::CTX_COUNTS]).local_tee(cnt).i32_eqz().br_if(0);
        self.c.local_get(cnt).i64_load(e.alloc[a::GATE]).i64_eqz().br_if(0);
        // A class with a `drop` stays out of the nursery: the helper
        // allocates it old and lists it.
        if instance {
            let word = i64::from(id / 64);
            self.c.local_get(cnt).i64_load(e.alloc[a::FIN_LEN]).i64_const(word).raw(enc::I64_GT_U).if_();
            self.c.local_get(cnt).i64_load(e.alloc[a::FIN_WORDS]).raw(enc::I32_WRAP_I64).i64_load((word * 8) as u32);
            self.c.i64_const(1_i64 << (id % 64)).raw(enc::I64_AND).i64_eqz().i32_eqz().br_if(1);
            self.c.end();
        }
        self.ctx();
        self.c.i32_load(e.alloc[a::CTX_BUMPS]);
        self.c.i32_const(rec as i32).i32_load(8).i32_const(e.alloc[a::BUMP_BYTES] as i32).raw(enc::I32_MUL).i32_add().local_set(cur);
        // The bump pointer first; when its chunk is spent, a slot freed
        // early since the last minor, else the helper.
        self.c.local_get(cur).i64_load(e.alloc[a::BUMP_NEXT]).local_tee(self.t0);
        self.c.i32_const(rec as i32).i64_load(16).raw(enc::I64_ADD).local_tee(self.t1);
        self.c.local_get(cur).i64_load(e.alloc[a::BUMP_END]).raw(enc::I64_LE_U).if_();
        self.c.local_get(cur).local_get(self.t1).i64_store(e.alloc[a::BUMP_NEXT]);
        self.c.else_();
        self.c.local_get(cur).i64_load(e.alloc[a::BUMP_FREE]).local_tee(self.t0).i64_eqz().br_if(1);
        self.c.local_get(cur).local_get(self.t0).raw(enc::I32_WRAP_I64).i64_load(e.alloc[a::FREE_LINK]).i64_store(e.alloc[a::BUMP_FREE]);
        self.c.end();
        self.c.local_get(self.t0).raw(enc::I32_WRAP_I64).local_tee(at);
        self.c.i32_const(rec as i32 + 40).i32_const(rec as i32).i32_load(16).memory_copy();
        // The payload words, after the image's first payload word.
        self.c.local_get(at).i32_const(rec as i32).i32_load(32).i32_const(3).raw(enc::I32_SHL).i32_add().local_set(at);
        for (k, v) in elems.iter().enumerate() {
            self.c.local_get(at);
            self.get(*v);
            self.c.i64_store(8 * k as u32);
        }
        for (off, by) in [(a::ALLOC_BYTES, None), (a::LIVE_COUNT, Some(1))] {
            self.c.local_get(cnt).local_get(cnt).i32_load(e.alloc[off]);
            match by {
                Some(b) => {
                    self.c.i32_const(b);
                }
                None => {
                    self.c.i32_const(rec as i32).i32_load(24);
                }
            }
            self.c.i32_add().i32_store(e.alloc[off]);
        }
        self.c.i32_const(1).local_set(ok);
        self.c.end();
        // Each payload word that names an object gains an owner, as the
        // runtime's allocation counts them, but for one the frame's owner
        // moves into.
        if !instance && !elems.is_empty() {
            self.c.local_get(ok).if_();
            for (k, v) in elems.iter().enumerate() {
                let word_kind = if k < 16 { ((kinds >> (2 * k)) & 3) as u8 } else { common::WORD_UNKNOWN };
                let vt = ty_of(self.f, *v);
                if matches!(word_kind, common::WORD_SCALAR | common::WORD_BYTE) || matches!(vt, MirTy::F64 | MirTy::Bool) || (k < 32 && owned & (1 << k) != 0) {
                    continue;
                }
                let l = self.l(*v);
                if counted_inline(vt) {
                    self.rc_inline(l, false);
                } else {
                    let scratch = self.u3;
                    self.in_span(l, scratch);
                    self.c.if_();
                    self.ctx();
                    self.c.local_get(l).i64_const(0);
                    self.call_helper("coil_native_rc");
                    self.c.drop_().end();
                }
            }
            // `rc_inline` used `u1`: the allocation went inline here.
            self.c.i32_const(1).local_set(ok);
            self.c.end();
        }
    }

    /// Push whether slot `index` is in the [`Self::product_view`] taken.
    fn has_slot(&mut self, index: u32) {
        self.c.i32_const(index as i32).local_get(self.u1).raw(enc::I32_LT_U);
    }

    fn call_helper(&mut self, name: &str) {
        self.c.call(self.env.helper(name));
        self.drop_views();
    }

    /// Put `words` on the shadow stack and push its address; `release`
    /// gives the space back.
    fn words(&mut self, words: &[Option<ValueId>], extra: &[u64]) -> u32 {
        let n = words.len() + extra.len();
        let bytes = (n * 8).next_multiple_of(16) as i32;
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(bytes).i32_sub().local_tee(self.spt).global_set(sp);
        for (i, w) in words.iter().enumerate() {
            self.c.local_get(self.spt);
            match w {
                Some(v) => self.get(*v),
                None => {
                    self.c.i64_const(0);
                }
            }
            self.c.i64_store((i * 8) as u32);
        }
        for (k, &x) in extra.iter().enumerate() {
            self.c.local_get(self.spt).i64_const(x as i64).i64_store(((words.len() + k) * 8) as u32);
        }
        self.c.local_get(self.spt);
        bytes as u32
    }

    fn release(&mut self, bytes: u32) {
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(bytes as i32).i32_add().global_set(sp);
    }

    /// Words of this body's park record past its head: every value, then
    /// the homes.
    fn park_words(&self) -> usize {
        self.f.types.len().saturating_add(self.f.homes.len())
    }

    /// Byte offset of value `i` in the park record.
    fn park_off(i: usize) -> u32 {
        (8 * (machine::native::PARK_HEAD + i)) as u32
    }

    /// A resumed frame (its record in [`Park::rec`]) takes its words and
    /// the site it goes to back, and frees the record.
    fn restore(&mut self) {
        let Some(p) = &self.park else { return };
        let (rec, rp) = (p.rec, p.rp);
        self.c.local_get(rec).if_();
        self.c.local_get(rec).i64_load((8 * machine::native::PARK_SITE) as u32).raw(enc::I32_WRAP_I64).local_set(rp);
        for i in 0..self.f.types.len() {
            let l = self.loc[i];
            self.c.local_get(rec).i64_load(Self::park_off(i)).local_set(l);
        }
        // Their slots again (the record goes below).
        for i in 0..self.f.types.len() {
            self.keep(ValueId(i as u32));
        }
        if let Some((hp, _)) = self.homes {
            self.c.local_get(hp).local_get(rec).i32_const(Self::park_off(self.f.types.len()) as i32).i32_add();
            self.c.i32_const((self.f.homes.len() * 8) as i32).memory_copy();
        }
        self.c.local_get(rec).raw(enc::I64_EXTEND_I32_U);
        self.c.call(self.env.helper("coil_native_park_drop"));
        self.c.end();
    }

    /// Where a parking frame goes ([`Frame::Park`]): its words and homes
    /// into a park record that takes its callee's state, then out with the
    /// flag still set, so its caller parks too.
    fn park_exit(&mut self, pc: u32) {
        self.cancel_reverse();
        let Some(p) = &self.park else { return };
        let (rec, ps, prec) = (p.rec, p.ps, p.prec);
        let words = self.park_words();
        self.ctx();
        self.c.local_get(prec).raw(enc::I64_EXTEND_I32_U).i64_const(words as i64);
        self.c.local_get(ps).raw(enc::I64_EXTEND_I32_U).i64_const(i64::from(pc));
        self.c.call(self.env.helper("coil_native_park_frame"));
        self.c.raw(enc::I32_WRAP_I64).local_set(rec);
        for i in 0..self.f.types.len() {
            let l = self.loc[i];
            self.c.local_get(rec).local_get(l).i64_store(Self::park_off(i));
        }
        if let Some((hp, _)) = self.homes {
            self.c.local_get(rec).i32_const(Self::park_off(self.f.types.len()) as i32).i32_add().local_get(hp);
            self.c.i32_const((self.f.homes.len() * 8) as i32).memory_copy();
        }
        // Only after every local and home has reached the record.
        // Direct waits still require a fully compiled package.
        // PARK_BELOW only describes a potential task segment.
        if let (Some(offer), Some(p)) = (self.env.offer_park, &self.park) {
            let direct = words <= 512 && self.callees.iter().all(|c| c.func.is_some());
            for (i, b) in self.f.blocks.iter().enumerate() {
                let Some(&site) = p.site_of.get(&i) else { continue };
                let mut nested_wait = false;
                let mut helper = offer;
                let mut wrapper = false;
                let kind = match b.insts.first() {
                    Some(MirInst::ResumeCoro { handle, send: None, .. })
                        if !self.f.opaque_words && ty_of(self.f, *handle) == MirTy::HeapRef => machine::native::PARK_BELOW,
                    Some(MirInst::CallIndirect { args, dicts: 0, pair: None, .. })
                        if args.is_empty() => machine::native::PARK_BELOW,
                    Some(MirInst::Call { target, args, dest_hi, .. }) if self.by_label.get(target)
                        .is_some_and(|&i| {
                            let c = &self.callees[i];
                            c.func.is_some() || (c.pc.is_some() && c.words == 2 && dest_hi.is_some()
                                && c.params == 1 && args.len() == 1 && ty_of(self.f, args[0]) == MirTy::HeapRef)
                        }) => {
                        wrapper = true;
                        machine::native::PARK_WAIT
                    }
                    // The direct yield record is self-contained even when an
                    // unrelated callee needs MIR. The runner still has to
                    // certify the active stack and every parked owner.
                    Some(MirInst::Yield { from: false, .. }) if words <= 512 => machine::native::PARK_YIELD,
                    Some(MirInst::Yield { from: true, value, .. })
                        if words <= 512 && !self.f.opaque_words && ty_of(self.f, *value) == MirTy::HeapRef => {
                        let Some(delegate) = self.env.offer_delegate else { continue };
                        helper = delegate;
                        value.index() as u64
                    }
                    Some(MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID | common::TASK_JOIN_ID, args, dest_hi: None, .. })
                        if direct && self.f.params.len() == 1 && args.as_slice() == self.f.params.as_slice()
                            && ty_of(self.f, self.f.params[0]) == MirTy::I64 && !self.f.opaque_words => machine::native::PARK_WAIT,
                    Some(MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID, args, dest_hi: None, .. })
                        if args.len() == 1 && ty_of(self.f, args[0]) == MirTy::I64 && !self.f.opaque_words => {
                        nested_wait = true;
                        machine::native::PARK_WAIT
                    }
                    _ => continue,
                };
                self.c.local_get(ps).i32_const(site as i32).raw(enc::I32_EQ);
                // Older runners reject these offers because they have
                // either a linked caller or an owned child record.
                if nested_wait {
                    self.c.local_get(0).i64_load(self.env.ctx_calls).i64_eqz().i32_eqz().raw(enc::I32_AND);
                }
                if wrapper {
                    self.c.local_get(rec).i64_load(4 * 8).i64_eqz().i32_eqz().raw(enc::I32_AND);
                }
                self.c.if_();
                self.c.local_get(0).local_get(rec).i32_const(pc as i32).i32_const(site as i32);
                self.c.i32_const(kind as i32).call(helper).end();
            }
        }
        self.leave();
        for _ in 0..self.words {
            self.c.i64_const(0);
        }
        self.c.ret();
    }

    /// Run this call on the interpreter (with every call it makes) and
    /// return what it returns.
    fn interp_fallback(&mut self, pc: u32) {
        if self.env.coil_rt {
            // No interpreter: past the budget the call stops as native
            // code's does at its stack limit.
            self.ctx();
            self.c.i64_const(machine::native::TRAP_STACK as i64).i64_const(NO_SITE as i64);
            self.call_helper("coil_native_unwind");
            for _ in 0..self.words {
                self.c.i64_const(0);
            }
            self.c.ret();
            return;
        }
        let params: Vec<_> = self.f.params.iter().map(|p| Some(*p)).collect();
        self.ctx();
        self.c.i64_const(i64::from(pc));
        let bytes = self.words(&params, &[]);
        self.c.i64_const(params.len() as i64);
        self.call_helper("coil_native_interp_pc");
        self.release(bytes);
        if self.words == 2 {
            self.ctx();
            self.c.i64_load(self.env.ctx_ret_hi);
        }
        self.c.ret();
    }

    /// The whole function body: locals, then code.
    pub fn lower(mut self) -> Result<Vec<u8>, String> {
        let pc = self.pc.ok_or("a body with no entry id")?;
        let d = self.env.depth;
        let cost = self.frame_cost() as i32;
        if let Some(rec) = self.park.as_ref().map(|p| p.rec) {
            // A resume: this frame's park record, unless the call parked
            // on the interpreter (past the stack budget), which goes on
            // there. A resumed frame takes no budget test: its callers
            // already stand where they stood when it parked.
            self.ctx();
            self.c.i32_load(self.env.park[park_at::RESUME]).if_();
            self.ctx();
            self.c.i64_const(i64::from(pc));
            self.call_helper("coil_native_park_take");
            self.c.raw(enc::I32_WRAP_I64).local_tee(rec).i32_eqz().if_();
            self.ctx();
            self.c.i64_load(self.env.ctx_bail).i64_eqz().i32_eqz().if_();
            for _ in 0..self.words {
                self.c.i64_const(0);
            }
            self.c.ret().end();
            self.interp_fallback(pc);
            self.c.end().else_();
        }
        // The stack check: past the budget, this call and every call it
        // makes run on the interpreter, whose frames are on the heap.
        self.c.global_get(d).i32_const(cost).raw(enc::I32_LT_S).if_();
        self.interp_fallback(pc);
        self.c.end();
        if self.park.is_some() {
            self.c.end();
        }
        self.c.global_get(d).i32_const(cost).i32_sub().global_set(d);
        // After the stack check: an interpreter fallback must not count
        // as a compiled call of the private entry.
        if machine::native::PUSH_ROUTE_CHECK && self.site_pc.is_some_and(|source| source != pc) {
            self.ctx();
            self.c.i64_const(machine::native::TWIN_ROUTE_BASE + i64::from(pc));
            self.call_helper("coil_native_probe");
            self.c.drop_();
        }
        // A pad's homes: where its entry left their address.
        if let (Some((hp, _)), true) = (self.homes, coil_rt_pad(self.env, self.f)) {
            self.ctx();
            self.c.i64_load(self.env.ctx_ret_hi).raw(enc::I32_WRAP_I64).local_set(hp);
        } else if let Some((hp, bytes)) = self.homes {
            let sp = self.env.sp;
            self.c.global_get(sp).i32_const(bytes as i32).i32_sub().local_tee(hp).global_set(sp);
            for i in 0..self.f.homes.len() {
                self.c.local_get(hp).i64_const(0).i64_store((i * 8) as u32);
            }
        }
        if let Some((fp, bytes)) = self.roots.as_ref().map(|(fp, s)| (*fp, s.bytes())) {
            let sp = self.env.sp;
            self.c.global_get(sp).i32_const(bytes as i32).i32_sub().local_tee(fp).global_set(sp);
            // No word an older call left may keep an object.
            self.c.local_get(fp).i32_const(0).i32_const(bytes as i32).fc(11).raw(0);
            for &p in &self.f.params {
                self.keep(p);
            }
        }
        if let Some(cs) = self.park.as_ref().map(|p| p.calls) {
            let sp = self.env.sp;
            self.c.global_get(sp).i32_const(16).i32_sub().local_tee(cs).global_set(sp);
        }
        if let (Some((token, start, _, _)), Some(record)) = (self.reverse, self.park.as_ref().map(|p| p.calls)) {
            self.c.global_get(d).i32_const(crate::STACK_BUDGET - cost).raw(enc::I32_EQ).if_();
            self.ctx();
            self.c.i32_const(pc as i32).local_get(record);
            if self.f.params.len() == 1 {
                self.get(self.f.params[0]);
            } else {
                // Publish every parameter local in order, including aliases.
                let at = self.env.data_at as i32;
                for (i, &p) in self.f.params.iter().enumerate() {
                    self.c.i32_const(at);
                    self.get(p);
                    self.c.i64_store((8 * i) as u32);
                }
                self.c.i32_const(at).i32_const(self.f.params.len() as i32);
            }
            self.c.call(start).local_set(token).end();
        }
        let entry = self.pos_of[self.f.entry.0 as usize];
        if self.park.is_some() {
            if let Some(token) = self.park.as_ref().and_then(|p| p.token) {
                self.c.i32_const(self.env.data_at as i32).i64_load(512 * 8).local_set(token);
            }
            self.restore();
            self.c.block();
            self.ctx.push(Frame::Park);
            self.do_tree(entry)?;
            self.c.unreachable();
            self.ctx.pop();
            self.c.end();
            self.park_exit(pc);
            self.c.end();
        } else {
            self.do_tree(entry)?;
            // Every path ended in a return or a branch.
            self.c.unreachable().end();
        }
        let mut out = Vec::new();
        // Locals, one run per type change.
        let mut runs: Vec<(u32, u8)> = Vec::new();
        for &t in &self.locals {
            match runs.last_mut() {
                Some((n, lt)) if *lt == t => *n += 1,
                _ => runs.push((1, t)),
            }
        }
        enc::uleb(&mut out, runs.len() as u64);
        for (n, t) in runs {
            enc::uleb(&mut out, u64::from(n));
            out.push(t);
        }
        out.extend_from_slice(&self.c.b);
        if out.len() > MAX_BODY_BYTES {
            return Err(format!("a body of {} bytes of wasm code (engines take at most about 7 MB)", out.len()));
        }
        Ok(out)
    }

    fn merge_children(&self, x: usize) -> Vec<usize> {
        let mut ys: Vec<usize> = self.cfg.children[x].iter().copied().filter(|&c| self.cfg.merge[c]).collect();
        ys.sort_by_key(|&y| std::cmp::Reverse(self.cfg.rpo[y]));
        ys
    }

    fn do_tree(&mut self, x: usize) -> Result<(), String> {
        let ys = self.merge_children(x);
        if self.cfg.loop_header[x] {
            self.c.loop_();
            self.ctx.push(Frame::Loop(x));
            self.node_within(x, &ys)?;
            self.ctx.pop();
            self.c.end();
        } else {
            self.node_within(x, &ys)?;
        }
        Ok(())
    }

    fn node_within(&mut self, x: usize, ys: &[usize]) -> Result<(), String> {
        if let Some((&y0, rest)) = ys.split_first() {
            self.c.block();
            self.ctx.push(Frame::BlockBefore(y0));
            self.node_within(x, rest)?;
            self.ctx.pop();
            self.c.end();
            return self.do_tree(y0);
        }
        self.dispatch(x)?;
        let f = self.f;
        let blk = &f.blocks[x];
        if self.stills.contains(&blk.id) {
            self.still_poll();
        }
        // A `may_release` op's poll, owed until the count bookkeeping after
        // it is done ([`MirInst::defers_release_poll`]): a `drop` its release
        // left due runs where the last owner went (#3524, #3536, #3658).
        let polls = self.callees.iter().any(|c| c.is_drop);
        let mut owed = false;
        for (k, inst) in blk.insts.iter().enumerate() {
            if owed && !inst.defers_release_poll() {
                owed = false;
                self.release_poll(Some(f.op_loc(inst.dest())));
            }
            self.inst(x, k, inst)?;
            for d in inst.dests() {
                self.keep(d);
            }
            owed |= polls && inst.may_release();
        }
        if owed {
            self.release_poll(Some(f.term_loc(blk.id)));
        }
        let term_site = || Some(f.term_loc(blk.id));
        match blk.term.as_ref().ok_or("no terminator")? {
            Terminator::Jump { dest } => self.branch(x, *dest),
            Terminator::Br { cond, taken, not_taken } => {
                self.get(*cond);
                self.c.raw(enc::I32_WRAP_I64).if_();
                self.ctx.push(Frame::If);
                self.branch(x, *taken)?;
                self.c.else_();
                self.branch(x, *not_taken)?;
                self.ctx.pop();
                self.c.end();
                Ok(())
            }
            Terminator::JumpIfMatch { scrutinee, tag, payloads, taken, not_taken } => {
                let site = self.site(term_site());
                let s = self.l(*scrutinee);
                match ty_of(f, *scrutinee) {
                    MirTy::NicheOpt => {
                        // `None` is 0 (tag 0).
                        self.c.local_get(s).i64_eqz();
                        if *tag != 0 {
                            self.c.i32_eqz();
                        }
                    }
                    MirTy::NicheRes => {
                        // `Err` has the low bit set (tag 1).
                        self.c.local_get(s).i64_const(1).raw(enc::I64_AND).i64_eqz();
                        if *tag == 1 {
                            self.c.i32_eqz();
                        }
                    }
                    _ => {
                        // A boxed enum: `tag | payload length << 32`, read in
                        // place from one of this heap's.
                        self.product_view(s, Products::Enums);
                        self.c.local_get(self.u0).if_();
                        self.c.local_get(self.u2).i32_load(self.env.layout[lay::P_ENUM_TAG_AT]).raw(enc::I64_EXTEND_I32_U);
                        self.c.local_get(self.u1).raw(enc::I64_EXTEND_I32_U).i64_const(32).raw(enc::I64_SHL).raw(enc::I64_OR).local_set(self.t0);
                        self.c.else_();
                        self.c.local_get(s);
                        self.call_helper("coil_native_enum_tag");
                        self.c.local_set(self.t0);
                        self.c.end();
                        self.c.local_get(self.t0).i64_const(NOT_AN_ENUM as i64).raw(enc::I64_EQ).if_();
                        self.bail(TRAP_HELPER, site);
                        self.c.end();
                        // hit = low word == tag
                        self.c.local_get(self.t0).i64_const(0xffff_ffff).raw(enc::I64_AND).i64_const(i64::from(*tag)).raw(enc::I64_EQ).if_();
                        self.c.local_get(self.t0).i64_const(32).raw(0x88).i64_const(payloads.len() as i64).raw(enc::I64_NE).if_();
                        self.bail(TRAP_HELPER, site);
                        self.c.end().end();
                        self.c.local_get(self.t0).i64_const(0xffff_ffff).raw(enc::I64_AND).i64_const(i64::from(*tag)).raw(enc::I64_EQ);
                    }
                }
                self.c.if_();
                self.ctx.push(Frame::If);
                let niche = matches!(ty_of(f, *scrutinee), MirTy::NicheOpt | MirTy::NicheRes);
                for (i, p) in payloads.iter().enumerate() {
                    if niche {
                        self.c.local_get(s);
                        self.set_word(*p);
                        self.keep(*p);
                    } else {
                        // In the enum's view when the tag was read in place.
                        self.c.local_get(self.u0).if_();
                        self.c.local_get(self.u0).i64_load(8 * i as u32);
                        self.set_word(*p);
                        self.c.else_();
                        self.ctx();
                        self.c.local_get(s).i64_const(i as i64);
                        self.call_helper("coil_native_product_load");
                        self.set_word(*p);
                        self.check(site);
                        self.c.end();
                        self.keep(*p);
                    }
                }
                self.branch(x, *taken)?;
                self.c.else_();
                self.branch(x, *not_taken)?;
                self.ctx.pop();
                self.c.end();
                Ok(())
            }
            Terminator::Return { lo, hi, .. } => {
                self.ret_tail(*lo, *hi);
                Ok(())
            }
            Terminator::Unreachable => {
                let site = self.site(term_site());
                self.bail(TRAP_HELPER, site);
                Ok(())
            }
        }
    }

    /// On a resume's way through block `x` ([`Park::routes`]): go on to the
    /// block that leads to the site it goes to. The values are the ones
    /// the frame parked with, so the edge copies no φ.
    fn dispatch(&mut self, x: usize) -> Result<(), String> {
        let Some(p) = &self.park else { return Ok(()) };
        let Some(routes) = p.routes.get(&x).cloned() else { return Ok(()) };
        let (rp, n) = (p.rp, p.sites as usize);
        self.c.local_get(rp).if_();
        self.ctx.push(Frame::If);
        self.c.block();
        self.ctx.push(Frame::If);
        let mut table = vec![0u32; n + 1];
        for (to, js) in &routes {
            let depth = self.ctx.iter().rev().position(|&fr| fr == Frame::BlockBefore(*to)).ok_or("a resume's way with no enclosing label")?;
            for &j in js {
                table[j as usize] = depth as u32;
            }
        }
        self.c.local_get(rp).br_table(&table, 0);
        self.ctx.pop();
        self.c.end();
        self.ctx.pop();
        self.c.end();
        Ok(())
    }

    /// At the header of a long loop: while a collector on another thread
    /// waits (`coil_rt::ask_still` marks every context), stand still for it.
    fn still_poll(&mut self) {
        self.ctx();
        self.c.i32_const(self.env.ctx_gc_due as i32).i32_add().atomic(enc::ATOMIC_LOAD64, 3);
        self.c.i64_eqz().i32_eqz().if_();
        self.ctx();
        self.call_helper("coil_native_still");
        self.c.end();
    }

    /// After an op that may let go of an object's last owner: when the
    /// `drop` it owes is due (or a collection), run it here. Its code may
    /// resize an array, so the views go ([`Self::call_helper`]).
    fn release_poll(&mut self, loc: Option<common::DebugLoc>) {
        let site = self.site(loc);
        self.ctx();
        self.c.i64_load(self.env.ctx_gc_due).i64_eqz().i32_eqz().if_();
        self.ctx();
        self.call_helper("coil_native_collect");
        self.check(site);
        self.c.end();
    }

    fn ret_tail(&mut self, lo: Option<ValueId>, hi: Option<ValueId>) {
        // A `drop` this body's last owners left due runs before it returns.
        self.ctx();
        self.c.i64_load(self.env.ctx_gc_due).i64_eqz().i32_eqz().if_();
        self.ctx();
        self.call_helper("coil_native_collect");
        self.c.end();
        self.leave();
        match lo {
            Some(v) => self.get(v),
            None => {
                self.c.i64_const(0);
            }
        }
        if self.words == 2 {
            match hi {
                Some(v) => self.get(v),
                None => {
                    self.c.i64_const(0);
                }
            }
        }
        self.c.ret();
    }

    /// The φ copies of edge `from` → `to`, then the jump.
    fn branch(&mut self, from: usize, to: BlockId) -> Result<(), String> {
        let to = self.pos_of[to.0 as usize];
        let from_id = self.f.blocks[from].id;
        let f = self.f;
        let mut moves = Vec::new();
        for i in &f.blocks[to].insts {
            if let MirInst::Phi { dest, args, .. } = i
                && let Some((_, v)) = args.iter().find(|(b, _)| *b == from_id)
            {
                moves.push((*dest, *v));
            }
        }
        for (k, (_, v)) in moves.iter().enumerate() {
            self.get(*v);
            self.c.local_set(self.phi_tmp[k]);
        }
        for (k, (d, _)) in moves.iter().enumerate() {
            self.c.local_get(self.phi_tmp[k]);
            self.set(*d);
            self.keep(*d);
        }
        let back = self.cfg.rpo[to] <= self.cfg.rpo[from];
        if back {
            self.loop_poll(from_id);
            // All phi destinations now own their values. No operation
            // scratch, call operand or temporary is live across this jump.
            self.poll_main(from_id);
            self.poll_chain(from_id);
        }
        if back || self.cfg.merge[to] {
            let want = if back { Frame::Loop(to) } else { Frame::BlockBefore(to) };
            let depth = self.ctx.iter().rev().position(|&fr| fr == want).ok_or("a branch with no enclosing label")?;
            self.c.br(depth as u32);
            Ok(())
        } else {
            self.do_tree(to)
        }
    }

    fn spill_words(&mut self, at: i32) {
        self.write_spill(Some(at));
    }

    // Both transports write the same locals followed by the same homes.
    // A dynamic base in u0 has already passed the non-null check.
    fn write_spill(&mut self, at: Option<i32>) {
        let base = |c: &mut enc::Code| {
            if let Some(addr) = at { c.i32_const(addr); } else { c.local_get(self.u0); }
        };
        for (i, &local) in self.loc.iter().enumerate() {
            base(&mut self.c);
            self.c.local_get(local).i64_store(i as u32 * 8);
        }
        if let Some((hp, _)) = self.homes {
            base(&mut self.c);
            self.c.i32_const((self.loc.len() * 8) as i32).i32_add().local_get(hp);
            self.c.i32_const((self.f.homes.len() * 8) as i32).memory_copy();
        }
    }

    fn active_spill_fits(&self, n: usize) -> bool {
        n > 0 && (n <= 512 || (self.env.chain.and_then(|c| c.wide).is_some()
            && n <= (i32::MAX as usize) / 8))
    }

    // Leave the address in u0. A failed reservation writes nothing and
    // passes null to the normal helper, which cannot publish a prefix.
    // The generation slot and package data stay at their v1 offsets.
    fn spill_active(&mut self, at: i32) {
        let n = self.park_words();
        if n <= 512 {
            self.spill_words(at);
            self.c.i32_const(at).local_set(self.u0);
            return;
        }
        let helper = self.env.chain.and_then(|c| c.wide).expect("checked wide spill");
        self.ctx();
        self.c.i32_const(self.pc.expect("compiled entry") as i32).i32_const(n as i32)
            .call(helper).local_tee(self.u0).if_();
        self.write_spill(None);
        self.c.end();
    }

    // Only an ordinary, fully compiled direct edge with a linked call
    // site can extend the chain. The outgoing operand words are copies
    // of locals. The same scratch can be reused as soon as enter returns.
    fn chain_site(&self) -> Option<(Chain, u32, u32, u32)> {
        let chain = self.env.chain?;
        let (main, _) = self.env.collect_main?;
        self.park_site?;
        let n = self.park_words();
        if !self.active_spill_fits(n) || (!chain.active_chain && self.callees.iter().any(|c| c.func.is_none())) { return None }
        Some((chain, main, self.pc?, self.park.as_ref()?.calls))
    }

    fn chain_enter(&mut self, child: u32) -> Option<Chain> {
        let (chain, main, pc, record) = self.chain_site()?;
        if child == main { return None }
        self.spill_caller(chain, main, pc, record, child);
        if chain.poll.is_some() {
            // Publish zero on refusal, including a recursive main.
            self.c.i32_const(self.env.data_at as i32).local_get(self.t1).i64_store(512 * 8);
        }
        Some(chain)
    }

    fn leave_chain(&mut self, chain: Chain) {
        // The result stays on the operand stack. Withdraw this
        // exact generation before unlink, bail or park handling.
        self.ctx();
        self.c.local_get(self.t1).call(chain.leave);
        if let Some(token) = self.park.as_ref().and_then(|p| p.token) {
            self.c.i32_const(self.env.data_at as i32).local_get(token).i64_store(512 * 8);
        }
    }

    // Only direct typed arguments from main. The runner checks the
    // source of each integer before excluding it from the root copy. A receiver
    // without the optional helper keeps the ordinary call_pc path.
    fn mixed_enter(&mut self, child: u32, n: usize) -> Option<u32> {
        let chain = self.env.chain?;
        let helper = match n { 0 => chain.empty?, 1 => chain.mixed?, _ => chain.arrays?.0 };
        let (main, _) = self.env.collect_main?;
        self.park_site?;
        if self.pc != Some(main) || child == main || self.f.opaque_words
            || self.f.home_base.is_some() || !(1..=512).contains(&self.park_words())
        {
            return None;
        }
        self.spill_caller(chain, main, main, self.park.as_ref()?.calls, child);
        Some(helper)
    }

    fn spill_caller(&mut self, chain: Chain, main: u32, pc: u32, record: u32, child: u32) {
        if pc == main {
            let budget = crate::STACK_BUDGET - self.frame_cost() as i32;
            self.c.i64_const(0).local_set(self.t1);
            self.c.global_get(self.env.depth).i32_const(budget).raw(enc::I32_EQ);
            self.c.local_get(record).i64_load(0).i64_eqz().raw(enc::I32_AND).if_();
        }
        self.spill_active(self.env.data_at as i32);
        self.ctx();
        let n = self.park_words() as i32;
        self.c.i32_const(pc as i32).i32_const(child as i32).local_get(record);
        self.c.local_get(self.u0).i32_const(n).call(chain.enter).local_set(self.t1);
        if pc == main { self.c.end(); }
    }

    fn cancel_reverse(&mut self) {
        if let Some((token, _, _, cancel)) = self.reverse {
            self.c.local_get(token).i64_eqz().i32_eqz().if_();
            self.ctx();
            self.c.local_get(token).call(cancel).i64_const(0).local_set(token).end();
        }
    }

    fn collect_reverse(&mut self, layout: u8, site: u64) -> bool {
        let (Some((token, _, finish, _)), Some(p), Some(_), Some(pc)) =
            (self.reverse, &self.park, self.park_site, self.pc) else { return false };
        let record = p.calls;
        self.spill_words(self.env.data_at as i32);
        self.push_call(site);
        self.ctx();
        let n = self.park_words() as i32;
        self.c.i32_const(pc as i32).i64_const(i64::from(layout)).local_get(record);
        self.c.i32_const(self.env.data_at as i32).i32_const(n).local_get(token);
        self.c.i64_const(0).local_set(token).call(finish).local_set(self.t0);
        self.drop_views();
        self.pop_call();
        self.check(site);
        true
    }

    fn collect_chain(&mut self, layout: u8, site: u64) -> bool {
        let Some((chain, main, pc, record)) = self.chain_site() else { return false };
        if pc == main { return false }
        self.spill_active(self.env.data_at as i32);
        self.push_call(site);
        self.ctx();
        let n = self.park_words() as i32;
        self.c.i32_const(pc as i32).i64_const(i64::from(layout)).local_get(record);
        self.c.local_get(self.u0).i32_const(n).call(chain.collect).local_set(self.t0);
        self.drop_views();
        self.pop_call();
        self.check(site);
        true
    }

    /// A normal push_call already saved the previous link. Only the
    /// outermost main may substitute a record with a complete spill.
    /// pop_call still restores from the original record before any bail.
    fn publish_caller(&mut self, site: u64) {
        let (Some((main, _)), Some((n, _)), Some(p), Some(_)) =
            (self.env.collect_main, self.env.collect_pair, &self.park, self.park_site) else { return };
        if self.pc != Some(main) || self.park_words() + 1 != n
            || self.callees.iter().any(|c| c.func.is_none()) { return }
        let at = self.env.data_at as i32;
        let budget = crate::STACK_BUDGET - self.frame_cost() as i32;
        self.c.global_get(self.env.depth).i32_const(budget).raw(enc::I32_EQ);
        self.c.local_get(p.calls).i64_load(0).i64_eqz().raw(enc::I32_AND).if_();
        self.c.i32_const(at).i64_const(0).i64_store(0);
        self.c.i32_const(at).i64_const(site as i64).i64_store(8);
        self.spill_words(at.wrapping_add(16));
        self.ctx();
        self.c.i64_const(i64::from(self.env.data_at)).i64_store(self.env.ctx_calls);
        self.c.end();
    }

    /// Only this zero-argument, single-instruction leaf can borrow the
    /// caller record. Its result local is still zero. The runner matches
    /// both links before reading any published words.
    fn collect_pair(&mut self, layout: u8, site: u64) -> bool {
        let (Some((main, _)), Some((n, helper)), Some(pc), Some(p), Some(_)) =
            (self.env.collect_main, self.env.collect_pair, self.pc, &self.park, self.park_site) else { return false };
        if pc == main || !self.f.is_collect_leaf() || self.callees.iter().any(|c| c.func.is_none()) {
            return false;
        }
        let record = p.calls;
        self.push_call(site);
        self.ctx();
        self.c.i64_const(i64::from(main)).i64_const(i64::from(layout));
        self.c.i32_const(self.env.data_at as i32).i32_const(n as i32).local_get(record).i64_const(i64::from(pc));
        self.c.call(helper).local_set(self.t0);
        self.drop_views();
        self.pop_call();
        self.check(site);
        true
    }

    /// Explicit main collection and automatic back edges use the same
    /// words. Each runner copies them synchronously before calling out.
    fn main_spill(&mut self) -> Option<(u32, u32, usize, i32)> {
        let (pc, helper) = self.env.collect_main?;
        let n = self.park_words();
        if self.pc != Some(pc) || !self.f.params.is_empty() || !self.active_spill_fits(n)
            || (!self.env.chain.is_some_and(|c| c.active_chain) && self.callees.iter().any(|c| c.func.is_none()))
        {
            return None;
        }
        if n > 512 { return Some((pc, helper, n, 0)) }
        if let Some(at) = self.main_scratch { return Some((pc, helper, n, at)) }
        // Fixed, aligned scratch in this package's data, like an inline
        // image. No shadow stack growth. Nested calls never write it.
        let end = self.data.len().checked_add(n).and_then(|i| u32::try_from(i).ok())
            .and_then(|i| i.checked_mul(8)).and_then(|bytes| self.env.data_at.checked_add(bytes))?;
        let at = (end - n as u32 * 8) as i32;
        self.data.try_reserve_exact(n).ok()?;
        self.data.resize(self.data.len() + n, 0);
        self.main_scratch = Some(at);
        Some((pc, helper, n, at))
    }

    fn outer_main(&mut self) {
        let budget = crate::STACK_BUDGET - self.frame_cost() as i32;
        self.c.global_get(self.env.depth).i32_const(budget).raw(enc::I32_EQ);
        self.ctx();
        self.c.i64_load(self.env.ctx_calls).i64_eqz().raw(enc::I32_AND);
    }

    // Only frames with real linked incoming calls can participate.
    // No synthetic host call record or live operand at this boundary.
    fn poll_chain(&mut self, from: BlockId) {
        let (Some(poll), Some((main, _)), Some(pc), Some(p)) =
            (self.env.chain.and_then(|c| c.poll), self.env.collect_main, self.pc, &self.park) else { return };
        let Some(token) = p.token else { return };
        let n = self.park_words();
        if pc == main || !self.active_spill_fits(n) || self.callees.iter().any(|c| c.func.is_none()) { return }
        let at = self.env.data_at as i32;
        let rec = p.rec;
        self.ctx();
        self.c.i64_load(self.env.ctx_gc_due).i64_eqz().i32_eqz();
        self.c.local_get(rec).i32_eqz().raw(enc::I32_AND);
        self.c.local_get(token).i64_eqz().i32_eqz().raw(enc::I32_AND).if_();
        self.spill_active(at);
        self.ctx();
        self.c.i32_const(pc as i32).local_get(self.u0).i32_const(n as i32).local_get(token).call(poll);
        self.drop_views();
        let site = self.site(Some(self.f.term_loc(from)));
        self.check(site);
        self.c.end();
    }

    fn poll_main(&mut self, from: BlockId) {
        let Some(poll) = self.env.poll_main else { return };
        if self.callees.iter().any(|c| c.func.is_none()) { return }
        let Some((pc, _, n, at)) = self.main_spill() else { return };
        self.ctx();
        self.c.i64_load(self.env.ctx_gc_due).i64_eqz().i32_eqz().if_();
        self.outer_main();
        if let Some(p) = &self.park {
            // A resumed frame may have skipped the stack budget check.
            self.c.local_get(p.rec).i32_eqz().raw(enc::I32_AND);
        }
        self.c.if_();
        self.spill_active(at);
        self.ctx();
        self.c.i64_const(i64::from(pc)).local_get(self.u0).i32_const(n as i32).call(poll);
        self.drop_views();
        let site = self.site(Some(self.f.term_loc(from)));
        self.check(site);
        self.c.end().end();
    }

    fn collect_main(&mut self, layout: u8, site: u64) -> bool {
        let Some((pc, helper, n, at)) = self.main_spill() else { return false };
        self.c.i32_const(0).local_set(self.u0);
        self.outer_main();
        self.c.if_();
        self.spill_active(at);
        self.c.end();
        self.push_call(site);
        self.ctx();
        self.c.i64_const(i64::from(pc)).i64_const(i64::from(layout)).local_get(self.u0).i32_const(n as i32);
        if let (Some(p), Some(_)) = (&self.park, self.park_site) {
            self.c.local_get(p.calls);
        } else {
            self.c.i32_const(0);
        }
        self.c.call(helper).local_set(self.t0);
        self.drop_views();
        self.pop_call();
        self.check(site);
        true
    }

    fn inst(&mut self, block: usize, k: usize, inst: &MirInst) -> Result<(), String> {
        let j = if k == 0 { self.park.as_ref().and_then(|p| p.site_of.get(&block).copied()) } else { None };
        let Some(j) = j else { return self.inst_op(block, k, inst) };
        self.park_site = Some(j);
        let out = self.parked_op(block, k, inst);
        self.park_site = None;
        out
    }

    /// An op a frame may park at ([`crate::park::parks_at`]). A resume
    /// comes here with [`Park::rp`] set: a call runs again, and its callee
    /// goes on with the state it parked with; the op that parked itself
    /// takes how the resume goes on ([`machine::native::coil_native_park_how`]):
    /// a word in its place, its run again, or the unwind of a close or a
    /// cancel.
    fn parked_op(&mut self, block: usize, k: usize, inst: &MirInst) -> Result<(), String> {
        let Some(p) = &self.park else { return self.inst_op(block, k, inst) };
        let (rp, send, has_send) = (p.rp, p.send, p.has_send);
        let f = self.f;
        match inst {
            MirInst::Call { .. } | MirInst::CallIndirect { .. } => {
                self.c.i32_const(0).local_set(rp);
                self.inst_op(block, k, inst)
            }
            MirInst::Yield { from: true, .. } => {
                self.c.i64_const(0).local_set(send).i64_const(0).local_set(has_send);
                self.resume_how(|s| {
                    s.ctx();
                    s.c.i64_load(s.env.park[park_at::RESUME_WORD]).local_set(send);
                    s.ctx();
                    s.c.i64_load(s.env.ctx_ret_hi).i64_eqz().raw(enc::I64_EXTEND_I32_U).local_set(has_send);
                    false
                }, inst);
                self.inst_op(block, k, inst)
            }
            _ => {
                self.c.block();
                self.ctx.push(Frame::If);
                self.resume_how(|s| {
                    let (dest, hi) = match inst {
                        MirInst::HostInvoke { dest, dest_hi, .. } => (*dest, *dest_hi),
                        other => (other.dest(), None),
                    };
                    s.ctx();
                    s.c.i64_load(s.env.park[park_at::RESUME_WORD]);
                    s.set_word(dest);
                    if let MirInst::Yield { missing: Some(flag), .. } = inst {
                        s.ctx();
                        s.c.i64_load(s.env.ctx_ret_hi);
                        s.set_word(*flag);
                    }
                    if let Some(h) = hi {
                        s.zero(h);
                    }
                    let _ = f;
                    true
                }, inst);
                let out = self.inst_op(block, k, inst);
                self.ctx.pop();
                self.c.end();
                out
            }
        }
    }

    /// At the op a frame parked at, resumed: how it goes on. `value` puts
    /// the resume's word in place; `true` from it leaves the op (the
    /// enclosing `block`), which does not run.
    fn resume_how(&mut self, value: impl FnOnce(&mut Self) -> bool, inst: &MirInst) {
        let Some(p) = &self.park else { return };
        let rp = p.rp;
        let site = self.site(Some(self.f.op_loc(inst.dest())));
        self.c.local_get(rp).if_();
        self.ctx.push(Frame::If);
        self.c.i32_const(0).local_set(rp);
        self.ctx();
        self.call_helper("coil_native_park_how");
        self.c.local_set(self.t0);
        if let MirInst::Yield { from: true, value, .. } = inst {
            self.close_delegate(*value, site);
        }
        // A close or a cancel unwinds from here.
        self.check(site);
        self.c.local_get(self.t0).i64_const(machine::native::RESUME_VALUE as i64).raw(enc::I64_EQ).if_();
        self.ctx.push(Frame::If);
        if value(self) {
            // Past this `if`, the resume's, to the op's `block`'s end.
            self.c.br(2);
        }
        self.ctx.pop();
        self.c.end();
        self.ctx.pop();
        self.c.end();
    }

    /// A `yield from h` resumed with a close (`t0` is
    /// [`machine::native::RESUME_CLOSE`]): close the delegate `h` first, so
    /// its `defer`s run before this frame's, innermost first, as the MIR
    /// interpreter's parked frames unwind (#3529, coil-native's
    /// `close_delegate` for #3489). The close then goes on from this frame;
    /// a panic in a delegate's `defer` leaves as one.
    fn close_delegate(&mut self, h: ValueId, site: u64) {
        let close = machine::native::RESUME_CLOSE as i64;
        self.c.local_get(self.t0).i64_const(close).raw(enc::I64_EQ).if_();
        self.ctx.push(Frame::If);
        self.ctx();
        self.c.i64_const(0).i64_store(self.env.ctx_bail);
        self.host_call(common::CORO_CLOSE_ID, 0, &[h], site);
        // Raise the close again, as `coil_native_park_how` did.
        self.ctx();
        self.c.i64_const(close).i64_store(self.env.park[park_at::RESUME_HOW]);
        self.ctx();
        self.call_helper("coil_native_park_how");
        self.c.local_set(self.t0);
        self.ctx.pop();
        self.c.end();
    }

    /// Before a yield: name the frame's counted homes to the runtime
    /// ([`machine::native::NativeCtx::gen_homes`]), so the cycle collector
    /// sees what the generator owns while it is suspended. They are copied
    /// into the park record the yield parks with, which outlives this
    /// frame's shadow stack.
    fn note_gen_frame(&mut self) {
        let Some(mask) = self.f.counted_homes() else { return };
        let Some(p) = &self.park else { return };
        let prec = p.prec;
        let e = self.env;
        match self.homes {
            Some((hp, _)) => {
                let at = Self::park_off(self.f.types.len()) as i32;
                self.c.i64_const(self.park_words() as i64).call(e.helper("coil_native_park_new"));
                self.c.raw(enc::I32_WRAP_I64).local_set(prec);
                self.c.local_get(prec).i32_const(at).i32_add().local_get(hp);
                self.c.i32_const((self.f.homes.len() * 8) as i32).memory_copy();
                self.ctx();
                self.c.local_get(prec).i32_const(at).i32_add().raw(enc::I64_EXTEND_I32_U).i64_store(e.park[park_at::GEN_HOMES]);
            }
            None if mask == 0 => {
                self.ctx();
                self.c.i64_const(machine::native::GEN_FRAME_EMPTY as i64).i64_store(e.park[park_at::GEN_HOMES]);
            }
            None => return,
        }
        self.ctx();
        self.c.i64_const(mask as i64).i64_store(e.park[park_at::GEN_MASK]);
    }

    fn inst_op(&mut self, block: usize, k: usize, inst: &MirInst) -> Result<(), String> {
        let _ = k;
        let f = self.f;
        let loc = Some(f.op_loc(inst.dest()));
        match inst {
            MirInst::Const { dest, c } => {
                let v = match *c {
                    MirConst::I64(v) => v,
                    MirConst::F64(bits) => bits as i64,
                    MirConst::Bool(b) => i64::from(b),
                };
                self.c.i64_const(v);
                self.set(*dest);
            }
            MirInst::Bin { dest, op, ty, lhs, rhs } => self.bin(*dest, *op, *ty, *lhs, *rhs, loc),
            MirInst::Cmp { dest, op, ty, lhs, rhs } => {
                let float = *ty == MirTy::F64;
                self.get(*lhs);
                if float {
                    self.c.raw(enc::F64_REINTERPRET_I64);
                }
                self.get(*rhs);
                if float {
                    self.c.raw(enc::F64_REINTERPRET_I64);
                }
                let code = match (op, float) {
                    (MirCmpOp::Lt, false) => enc::I64_LT_S,
                    (MirCmpOp::Le, false) => enc::I64_LE_S,
                    (MirCmpOp::Gt, false) => enc::I64_GT_S,
                    (MirCmpOp::Ge, false) => enc::I64_GE_S,
                    (MirCmpOp::Eq, false) => enc::I64_EQ,
                    (MirCmpOp::Ne, false) => enc::I64_NE,
                    (MirCmpOp::ULt, _) => enc::I64_LT_U,
                    (MirCmpOp::ULe, _) => enc::I64_LE_U,
                    (MirCmpOp::UGt, _) => enc::I64_GT_U,
                    (MirCmpOp::UGe, _) => enc::I64_GE_U,
                    (MirCmpOp::Lt, true) => enc::F64_LT,
                    (MirCmpOp::Le, true) => enc::F64_LE,
                    (MirCmpOp::Gt, true) => enc::F64_GT,
                    (MirCmpOp::Ge, true) => enc::F64_GE,
                    (MirCmpOp::Eq, true) => enc::F64_EQ,
                    (MirCmpOp::Ne, true) => enc::F64_NE,
                };
                self.c.raw(code).raw(enc::I64_EXTEND_I32_U);
                self.set(*dest);
            }
            // Every word is an `i64` here, a float's bits included.
            MirInst::Select { dest, cond, then, els, .. } => {
                self.get(*then);
                self.get(*els);
                self.get(*cond);
                self.c.raw(enc::I32_WRAP_I64).raw(enc::SELECT);
                self.set(*dest);
            }
            MirInst::Unary { dest, op, src } => match (op, ty_of(f, *src)) {
                (MirUnaryOp::Neg, MirTy::F64) => {
                    self.get(*src);
                    self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F64_NEG).raw(enc::I64_REINTERPRET_F64);
                    self.set(*dest);
                }
                (MirUnaryOp::Neg, _) => {
                    self.get(*src);
                    self.c.i64_const(i64::MIN).raw(enc::I64_EQ).if_();
                    let site = self.site(loc);
                    self.bail(TRAP_OVERFLOW, site);
                    self.c.end();
                    self.c.i64_const(0);
                    self.get(*src);
                    self.c.raw(enc::I64_SUB);
                    self.set(*dest);
                }
                (MirUnaryOp::Not, _) => {
                    self.get(*src);
                    self.c.i64_eqz().raw(enc::I64_EXTEND_I32_U);
                    self.set(*dest);
                }
            },
            MirInst::Cast { dest, kind, src, .. } => {
                self.get(*src);
                match kind {
                    MirCastKind::IntToFloat => {
                        self.c.raw(enc::F64_CONVERT_I64_S).raw(enc::I64_REINTERPRET_F64);
                    }
                    // Rust `as`: saturating, NaN is 0, as the runtime.
                    MirCastKind::FloatToInt => {
                        self.c.raw(enc::F64_REINTERPRET_I64).fc(enc::TRUNC_SAT_F64_S_I64);
                    }
                    MirCastKind::RoundF32 => {
                        self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
                    }
                    MirCastKind::Word => {}
                }
                self.set(*dest);
            }
            MirInst::Phi { .. } => {}
            MirInst::KeepAlive { dest, .. } | MirInst::ClearWord { dest, .. } => self.zero(*dest),
            MirInst::GcBarrier { dest, .. } => {
                // It names the object the op right before it made.
                match k.checked_sub(1).map(|i| f.blocks[block].insts[i].dest()) {
                    Some(prev) => {
                        self.get(prev);
                        self.set(*dest);
                    }
                    None => self.zero(*dest),
                }
            }
            MirInst::Probe { dest, id } => {
                self.ctx();
                self.c.i64_const(i64::from(*id));
                self.call_helper("coil_native_probe");
                self.c.drop_();
                self.zero(*dest);
            }
            // A word that is an object or null by its type: the count is
            // read and written inline, as native code does.
            MirInst::RcInc { dest, src, guard: None } | MirInst::RcDec { dest, src, guard: None } if counted_inline(ty_of(f, *src)) => {
                self.get(*src);
                self.c.local_set(self.t0);
                self.rc_inline(self.t0, matches!(inst, MirInst::RcDec { .. }));
                self.zero(*dest);
            }
            MirInst::RcInc { dest, src, guard } | MirInst::RcDec { dest, src, guard } => {
                let dec = matches!(inst, MirInst::RcDec { .. });
                if let Some(g) = guard {
                    self.get(*g);
                    self.c.i64_eqz().i32_eqz().if_();
                }
                self.ctx();
                self.get(*src);
                self.c.i64_const(i64::from(dec));
                self.call_helper("coil_native_rc");
                self.c.drop_();
                if guard.is_some() {
                    self.c.end();
                }
                self.zero(*dest);
            }
            MirInst::Panic { msg, explicit, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*msg);
                self.c.i64_const(i64::from(*explicit));
                self.call_helper("coil_native_panic");
                self.c.drop_();
                self.bail(TRAP_HELPER, site);
            }
            MirInst::Print { dest, src } => self.helper1(*dest, "coil_native_print", &[*src], &[], loc),
            MirInst::String { dest, idx } => self.helper1(*dest, "coil_native_string", &[], &[u64::from(*idx)], loc),
            MirInst::Stringify { dest, src, tag } => {
                let op = common::stringify_instruction_operand(*tag);
                self.helper1(*dest, "coil_native_stringify", &[*src], &[u64::from(op)], loc);
            }
            MirInst::StrEq { dest, lhs, rhs, ne, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*lhs);
                self.get(*rhs);
                self.call_helper("coil_native_eq");
                if *ne {
                    self.c.i64_const(1).raw(enc::I64_XOR);
                }
                self.set(*dest);
                self.check(site);
            }
            MirInst::HostInvoke { dest, native_id, .. } if *native_id == common::UNWIND_RESUME_ID => self.zero(*dest),
            // `prelude::num` (#3275): the instruction itself.
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. }
                if matches!(
                    (*native_id, args.len()),
                    (common::NUM_SQRT_ID | common::NUM_WRAPPING_NEG_ID, 1)
                        | (common::NUM_WRAPPING_ADD_ID | common::NUM_WRAPPING_SUB_ID | common::NUM_WRAPPING_MUL_ID | common::NUM_MUL_FITS_ID, 2)
                ) =>
            {
                match *native_id {
                    common::NUM_SQRT_ID => {
                        self.get(args[0]);
                        self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F64_SQRT).raw(enc::I64_REINTERPRET_F64);
                    }
                    common::NUM_WRAPPING_NEG_ID => {
                        self.c.i64_const(0);
                        self.get(args[0]);
                        self.c.raw(enc::I64_SUB);
                    }
                    common::NUM_MUL_FITS_ID => {
                        let (a, b) = (self.l(args[0]), self.l(args[1]));
                        self.c.mul_fits(a, b);
                    }
                    id => {
                        self.get(args[0]);
                        self.get(args[1]);
                        self.c.raw(match id {
                            common::NUM_WRAPPING_ADD_ID => enc::I64_ADD,
                            common::NUM_WRAPPING_SUB_ID => enc::I64_SUB,
                            _ => enc::I64_MUL,
                        });
                    }
                }
                self.set(*dest);
            }
            // A C function's address, an index of the function table, and
            // its arguments' words, to the function of its signature.
            MirInst::ExternCall { dest, sig, args } => {
                let site = self.site(loc);
                let f = *self.env.externs.get(&extern_key(sig)).ok_or("an extern call of no known signature")?;
                self.ctx();
                self.get(args[2]);
                self.c.raw(enc::I32_WRAP_I64);
                for a in &args[3..] {
                    self.get(*a);
                }
                self.push_call(site);
                self.c.call(f);
                self.drop_views();
                self.set_word(*dest);
                self.pop_call();
                self.check(site);
            }
            MirInst::Ffi { dest, op, operand, args } => {
                let site = self.site(loc);
                let words: Vec<_> = args.iter().copied().map(Some).collect();
                let bytes = self.words(&words, &[]);
                let at = self.spt;
                self.c.drop_();
                self.ctx();
                self.c.i64_const(op.code() as i64).i64_const(i64::from(*operand)).local_get(at).i64_const(args.len() as i64);
                self.call_helper("coil_native_ffi");
                self.set_word(*dest);
                self.release(bytes);
                self.check(site);
            }
            // `mem::raw` on the runtime written in Coil (`crate::coil_rt`),
            // which has no host natives: the access itself, on one thread.
            MirInst::HostInvoke { dest, dest_hi: None, native_id, args, .. }
                if self.env.coil_rt
                    && matches!(
                        (*native_id, args.len()),
                        (common::MEM_HEAP_ID, 0)
                            | (common::MEM_LOAD8_ID | common::MEM_LOAD32_ID | common::MEM_LOAD64_ID, 1)
                            | (common::MEM_STORE8_ID | common::MEM_STORE32_ID | common::MEM_STORE64_ID | common::MEM_FETCH_ADD64_ID, 2)
                            | (common::MEM_CAS64_ID, 3)
                    ) =>
            {
                let addr = |s: &mut Self| {
                    s.get(args[0]);
                    s.c.raw(enc::I32_WRAP_I64);
                };
                match *native_id {
                    // The context's heap, as native code reads it.
                    common::MEM_HEAP_ID => {
                        self.ctx();
                        self.c.i64_load(machine::native::NATIVE_CTX_HEAP as u32);
                    }
                    common::MEM_LOAD8_ID => {
                        addr(self);
                        self.c.i64_load8_u(0);
                    }
                    common::MEM_LOAD32_ID => {
                        addr(self);
                        self.c.i64_load32_u(0);
                    }
                    common::MEM_LOAD64_ID => {
                        addr(self);
                        self.c.i64_load_unaligned(0);
                    }
                    common::MEM_CAS64_ID if self.env.threads => {
                        addr(self);
                        self.get(args[1]);
                        self.get(args[2]);
                        self.c.atomic(enc::ATOMIC_CAS64, 3);
                    }
                    common::MEM_FETCH_ADD64_ID if self.env.threads => {
                        addr(self);
                        self.get(args[1]);
                        self.c.atomic(enc::ATOMIC_ADD64, 3);
                    }
                    common::MEM_CAS64_ID => {
                        addr(self);
                        self.c.i64_load_unaligned(0).local_tee(self.t0);
                        self.get(args[1]);
                        self.c.raw(enc::I64_EQ).if_();
                        addr(self);
                        self.get(args[2]);
                        self.c.i64_store(0).end().local_get(self.t0);
                    }
                    common::MEM_FETCH_ADD64_ID => {
                        addr(self);
                        self.c.i64_load_unaligned(0).local_set(self.t0);
                        addr(self);
                        self.c.local_get(self.t0);
                        self.get(args[1]);
                        self.c.raw(enc::I64_ADD).i64_store(0).local_get(self.t0);
                    }
                    id => {
                        addr(self);
                        self.get(args[1]);
                        match id {
                            common::MEM_STORE8_ID => self.c.i64_store8(0),
                            common::MEM_STORE32_ID => self.c.i64_store32(0),
                            _ => self.c.i64_store(0),
                        };
                        self.c.i64_const(0);
                    }
                }
                self.set(*dest);
            }
            MirInst::HostInvoke { dest, dest_hi, native_id, layout, args } => {
                let site = self.site(loc);
                if let Some(op) = maps::map_op(f, *native_id, args, dest_hi.is_some()) {
                    self.map_op(op, *dest, *native_id, *layout, args, site);
                    return Ok(());
                }
                if !(args.is_empty() && dest_hi.is_none()
                    && common::host_native_id(common::GC_COLLECT_NATIVE) == Some(usize::from(*native_id))
                    && (self.collect_main(*layout, site) || self.collect_reverse(*layout, site) || self.collect_chain(*layout, site) || self.collect_pair(*layout, site)))
                {
                    self.host_call(*native_id, *layout, args, site);
                }
                self.c.local_get(self.t0);
                self.set(*dest);
                if let Some(h) = dest_hi {
                    self.ctx();
                    self.c.i64_load(self.env.ctx_ret_hi);
                    self.set(*h);
                }
            }
            // An instance's field or an enum's payload word, in place.
            MirInst::ProductLoad { dest, object, slot } => self.product_load(*dest, *object, *slot, loc),
            MirInst::MatchPayload { dest, scrutinee, index } => {
                // One the block's `JumpIfMatch` binds belongs to the taken edge.
                if matches!(&f.blocks[block].term, Some(Terminator::JumpIfMatch { payloads, .. }) if payloads.contains(dest)) {
                    return Ok(());
                }
                if matches!(ty_of(f, *scrutinee), MirTy::NicheOpt | MirTy::NicheRes) {
                    self.get(*scrutinee);
                    self.set_word(*dest);
                } else {
                    self.product_load(*dest, *scrutinee, *index, loc);
                }
            }
            MirInst::LoadStatic { dest, slot } => {
                let site = self.site(loc);
                self.statics_bound(*slot, site);
                self.ctx();
                self.c.raw(0x28).raw(2);
                enc::uleb(&mut self.c.b, u64::from(self.env.ctx_statics));
                self.c.i64_load(*slot * 8);
                self.set_word(*dest);
            }
            MirInst::StoreStatic { dest, slot, value } => {
                let site = self.site(loc);
                self.statics_bound(*slot, site);
                self.ctx();
                self.c.raw(0x28).raw(2);
                enc::uleb(&mut self.c.b, u64::from(self.env.ctx_statics));
                self.get(*value);
                self.c.i64_store(*slot * 8);
                self.zero(*dest);
            }
            MirInst::FreeEarly { dest, value, deep } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*value);
                self.c.i64_const(i64::from(*deep));
                self.call_helper("coil_native_free_early");
                self.c.drop_();
                self.check(site);
                self.zero(*dest);
            }
            // In the array's word view when it has one and the index is in
            // it; the helper otherwise (bytes, singles, lanes, a bad index).
            MirInst::Index { dest, array, index, .. } => {
                let site = self.site(loc);
                self.take_view(*array, false);
                self.in_view(*array, *index, false);
                self.c.if_();
                self.element(*array, *index);
                self.c.i64_load(0);
                self.set_word(*dest);
                self.c.else_();
                // A byte of a byte array, a number of an `f32` array.
                let kind = if f.byte_loads.contains(dest) {
                    Some(VIEW_BYTES)
                } else if ty_of(f, *dest) == MirTy::F64 {
                    Some(VIEW_SINGLES)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    self.in_kind(*array, *index, kind);
                    self.c.if_();
                    if kind == VIEW_BYTES {
                        self.byte_at(*array, *index);
                        self.c.i64_load8_u(0);
                    } else {
                        self.single_at(*array, *index);
                        self.c.f32_load(0).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
                    }
                    self.set(*dest);
                    self.c.else_();
                }
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_index");
                self.set_word(*dest);
                self.check(site);
                if kind.is_some() {
                    self.c.end();
                }
                self.c.end();
            }
            MirInst::ArrayLen { dest, array } => {
                let view = self.views[array];
                self.take_view(*array, false);
                // Any view but none has the array's length.
                self.c.local_get(view.state).i32_const(VIEW_LOAD).i32_sub().i32_const(VIEW_SINGLES - VIEW_LOAD).raw(enc::I32_LE_U).if_();
                self.c.local_get(view.len);
                self.set(*dest);
                self.c.else_();
                self.get(*array);
                self.call_helper("coil_native_len");
                self.set(*dest);
                self.c.end();
            }
            MirInst::StoreIndex { dest, array, index, value, owned, scalar, .. } => {
                let site = self.site(loc);
                let vt = ty_of(f, *value);
                // A number's old and new words are numbers; an object's
                // (or null's) are counted here: the new one gains an owner
                // (the frame's moves in when it is owned) and the old one
                // loses one. Anything else may or may not be an object:
                // the helper counts it.
                let number = !counted_inline(vt) && (*scalar || matches!(vt, MirTy::F64 | MirTy::Bool));
                let inline = number || counted_inline(vt);
                if inline {
                    self.take_view(*array, true);
                    self.in_view(*array, *index, true);
                    self.c.if_();
                    if number {
                        self.element(*array, *index);
                        self.get(*value);
                        self.c.i64_store(0);
                    } else {
                        self.element(*array, *index);
                        self.c.local_tee(self.spt).i64_load(0).local_set(self.t1);
                        self.c.local_get(self.spt);
                        self.get(*value);
                        self.c.i64_store(0);
                        let plan = machine::native::field_transfer(*value, *owned);
                        if plan.acquire {
                            let l = self.l(*value);
                            self.rc_inline(l, false);
                        }
                        if plan.discharge {
                            self.release_owned(*owned);
                        }
                        if plan.retire {
                            self.rc_inline(self.t1, true);
                        }
                        if machine::native::PUSH_ROUTE_CHECK {
                            self.ctx();
                            self.c.i64_const(machine::native::INDEX_ROUTE_BASE + plan.route());
                            self.call_helper("coil_native_probe");
                            self.c.drop_();
                        }
                    }
                    self.c.else_();
                }
                // A double that is exactly a single into an `f32` array; a
                // byte into a byte array. Anything else takes the helper,
                // which may move the storage to words (and drops every view).
                let kind = match vt {
                    MirTy::F64 if inline => Some(VIEW_SINGLES),
                    MirTy::I64 if number => Some(VIEW_BYTES),
                    _ => None,
                };
                if let Some(kind) = kind {
                    self.in_kind(*array, *index, kind);
                    if kind == VIEW_SINGLES {
                        self.get(*value);
                        self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
                    } else {
                        self.c.i64_const(255);
                    }
                    self.get(*value);
                    self.c.raw(if kind == VIEW_SINGLES { enc::I64_EQ } else { enc::I64_GE_U }).raw(enc::I32_AND);
                    self.c.if_();
                    if kind == VIEW_SINGLES {
                        self.single_at(*array, *index);
                        self.get(*value);
                        self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F32_DEMOTE_F64).f32_store(0);
                    } else {
                        self.byte_at(*array, *index);
                        self.get(*value);
                        self.c.i64_store8(0);
                    }
                    self.c.else_();
                }
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.get(*value);
                self.call_helper("coil_native_store_index");
                self.c.drop_();
                self.check(site);
                self.release_owned(*owned);
                if kind.is_some() {
                    self.c.end();
                }
                if inline {
                    self.c.end();
                }
                self.get(*value);
                self.set(*dest);
            }
            MirInst::HeapFieldStore { dest, object, value, index, owned, scalar } => {
                let site = self.site(loc);
                let vt = ty_of(f, *value);
                // In place into an instance when the word's type says
                // whether it is an object: an object's (or null's) new word
                // gains an owner (the frame's moves in when it is owned) and
                // the old one loses one; a number's are numbers.
                let inline = counted_inline(vt) || *scalar || matches!(vt, MirTy::F64 | MirTy::Bool);
                if inline {
                    let w = self.l(*object);
                    self.product_view(w, Products::Instances);
                    self.has_slot(*index);
                    self.c.if_();
                    if counted_inline(vt) {
                        self.c.local_get(self.u0).i64_load(8 * index).local_set(self.t1);
                        self.c.local_get(self.u0);
                        self.get(*value);
                        self.c.i64_store(8 * index);
                        let plan = machine::native::field_transfer(*value, *owned);
                        if plan.acquire {
                            let l = self.l(*value);
                            self.rc_inline(l, false);
                        }
                        if plan.discharge {
                            self.release_owned(*owned);
                        }
                        if plan.retire {
                            self.rc_inline(self.t1, true);
                        }
                        if machine::native::FIELD_ROUTE_CHECK {
                            self.ctx();
                            self.c.i64_const(machine::native::FIELD_ROUTE_BASE + i64::from(*index));
                            self.call_helper("coil_native_probe");
                            self.c.drop_();
                        }
                    } else {
                        self.c.local_get(self.u0);
                        self.get(*value);
                        self.c.i64_store(8 * index);
                    }
                    self.c.else_();
                }
                self.ctx();
                self.get(*object);
                self.c.i64_const(i64::from(*index));
                self.get(*value);
                self.call_helper("coil_native_set_field");
                self.c.drop_();
                self.check(site);
                self.release_owned(*owned);
                if inline {
                    self.c.end();
                }
                self.get(*value);
                self.set(*dest);
            }
            // In place when the array holds words and has room: the
            // element goes after the last, the length grows by one and the
            // element gains an owner, as the helper does. Otherwise (bytes,
            // lanes, a full `Vec`) the helper, which may move the storage.
            MirInst::ArrayPush { dest, array, value, owned } => {
                let site = self.site(loc);
                let (len, ok, o) = (self.u0, self.u1, self.u2);
                let e = self.env;
                let l = |i: usize| e.layout[i];
                let a = self.l(*array);
                self.c.i32_const(0).local_set(ok);
                self.c.block();
                self.c.local_get(a).i64_eqz().br_if(0);
                self.in_span(a, o);
                self.c.i32_eqz().br_if(0);
                self.c.local_get(a).raw(enc::I32_WRAP_I64).local_tee(o).i32_load8_u(l(lay::A_KIND_AT)).i32_const(l(lay::A_KIND) as i32).raw(enc::I32_NE).br_if(0);
                self.c.local_get(o).i32_load8_u(l(lay::A_DATA_AT)).i32_const(l(lay::A_WORDS_TAG) as i32).raw(enc::I32_NE).br_if(0);
                self.c.local_get(o).i32_load(l(lay::A_LEN_AT)).local_tee(len).local_get(o).i32_load(l(lay::A_CAP_AT)).raw(enc::I32_GE_U).br_if(0);
                self.c.i32_const(1).local_set(ok);
                self.c.end();
                self.c.local_get(ok).if_();
                self.c.local_get(o).i32_load(l(lay::A_PTR_AT)).local_get(len).i32_const(3).raw(enc::I32_SHL).i32_add();
                self.get(*value);
                self.c.i64_store(0);
                self.c.local_get(o).local_get(len).i32_const(1).i32_add().i32_store(l(lay::A_LEN_AT));
                self.c.local_get(o).i32_const(1).i32_store8(l(lay::A_REFS_AT));
                let vt = ty_of(f, *value);
                if counted_inline(vt) {
                    let plan = machine::native::push_transfer(*value, *owned);
                    let v = self.l(*value);
                    if plan.acquire {
                        self.rc_inline(v, false);
                    }
                    if plan.discharge {
                        self.release_owned(*owned);
                    }
                    if machine::native::PUSH_ROUTE_CHECK {
                        self.ctx();
                        self.c.i64_const(machine::native::PUSH_ROUTE_BASE + i64::from(plan.acquire));
                        self.call_helper("coil_native_probe");
                        self.c.drop_();
                    }
                } else if *owned != Some(*value) {
                    let v = self.l(*value);
                    if !matches!(vt, MirTy::F64 | MirTy::Bool) {
                        // A word that may name an object: the runtime counts
                        // one in the heap's span.
                        let scratch = self.u3;
                        self.in_span(v, scratch);
                        self.c.if_();
                        self.ctx();
                        self.c.local_get(v).i64_const(0);
                        self.call_helper("coil_native_rc");
                        self.c.drop_().end();
                    }
                    self.release_owned(*owned);
                }
                // Another name of this storage has its old length.
                self.drop_views();
                self.get(*array);
                self.set(*dest);
                self.c.else_();
                self.ctx();
                self.get(*array);
                self.get(*value);
                self.call_helper("coil_native_array_push");
                self.c.local_set(self.t0);
                self.check(site);
                self.release_owned(*owned);
                self.c.local_get(self.t0);
                self.set(*dest);
                self.c.end();
            }
            MirInst::Alloc { dest, kind, elems, kinds } | MirInst::AllocAt { dest, kind, elems, kinds, .. } => {
                let site = self.site(loc);
                if let MirInst::AllocAt { slot: Some(slot), .. } = inst {
                    self.ctx();
                    self.get(*slot);
                    self.call_helper("coil_native_offer_slot");
                    self.c.drop_();
                }
                let pc_of = |t: Label| self.by_label.get(&t).and_then(|&i| self.callees[i].pc);
                let packed = || {
                    common::pack_word_kinds(elems.iter().map(|w| match ty_of(f, *w) {
                        MirTy::I64 | MirTy::MaybeObj if f.opaque_words => common::WORD_UNKNOWN,
                        t => word_kind(t),
                    }))
                };
                let Ok(AllocCall { code, n, extra, last }) = alloc_call(*kind, elems.len(), *kinds, packed, pc_of) else {
                    return Err("an allocation of a function with no entry".to_string());
                };
                let _: &MirAllocKind = kind;
                let ws: Vec<_> = elems.iter().map(|e| Some(*e)).collect();
                let extra_words: Vec<u64> = last.into_iter().collect();
                // A unit variant is one shared immortal object per tag: read
                // from the heap's table once it is there, without a call.
                let unit = match kind {
                    MirAllocKind::Enum { tag } if elems.is_empty() && (*tag as usize) < machine::UNIT_ENUM_FAST && !matches!(inst, MirInst::AllocAt { slot: Some(_), .. }) => Some(*tag),
                    _ => None,
                };
                // A fixed-size nursery object: bumped from its class's
                // cursor and filled from its image, as native code does.
                let shape = match kind {
                    // A user strategy owns the cursor. The runtime helper
                    // invokes its program-bound alloc and take_young hooks.
                    _ if self.env.custom_strategy => None,
                    _ if matches!(inst, MirInst::AllocAt { slot: Some(_), .. }) => None,
                    MirAllocKind::Enum { tag } if (1..=4).contains(&elems.len()) => Some((false, *tag, elems.len())),
                    MirAllocKind::Object { type_id, nfields } if elems.is_empty() && *type_id != 0 && (1..=4).contains(nfields) => Some((true, *type_id, *nfields as usize)),
                    _ => None,
                };
                if let Some((instance, id, n)) = shape {
                    let owned = match inst {
                        MirInst::AllocAt { owned, .. } => *owned,
                        _ => 0,
                    };
                    self.inline_alloc(instance, id, (extra >> 32) as u32, n, elems, owned);
                    self.c.local_get(self.u1).if_();
                    self.c.local_get(self.t0);
                    self.set(*dest);
                    self.c.else_();
                }
                if let Some(tag) = unit {
                    self.c.i64_const(0).local_set(self.t0);
                    self.ctx();
                    self.c.i32_load(self.env.ctx_heap).local_tee(self.u0).if_();
                    self.c.local_get(self.u0).i64_load(self.env.unit_enums + 8 * tag).local_set(self.t0);
                    self.c.end();
                    self.c.local_get(self.t0).i64_eqz().if_();
                }
                self.ctx();
                self.c.i64_const(code as i64);
                let bytes = self.words(&ws, &extra_words);
                self.c.i64_const(n as i64).i64_const(extra as i64);
                self.call_helper("coil_native_alloc");
                self.set(*dest);
                self.release(bytes);
                self.check(site);
                if unit.is_some() {
                    self.c.else_().local_get(self.t0);
                    self.set(*dest);
                    self.c.end();
                }
                let inline = shape.is_some();
                if let MirInst::AllocAt { owned, .. } = inst {
                    for (i, e) in elems.iter().enumerate() {
                        if i < 32 && owned & (1 << i) != 0 {
                            self.ctx();
                            self.get(*e);
                            self.c.i64_const(1);
                            self.call_helper("coil_native_rc");
                            self.c.drop_();
                        }
                    }
                }
                if inline {
                    self.c.end();
                }
            }
            MirInst::HomeLoad { dest, home } => {
                let (hp, _) = self.homes.ok_or("a home in a body with none")?;
                self.c.local_get(hp).i64_load(u32::from(*home) * 8);
                self.set_word(*dest);
            }
            MirInst::HomeStore { dest, home, value } => {
                let (hp, _) = self.homes.ok_or("a home in a body with none")?;
                self.c.local_get(hp);
                self.get(*value);
                self.c.i64_store(u32::from(*home) * 8);
                self.zero(*dest);
            }
            MirInst::CodePtr { dest, target } => {
                let pc = self.by_label.get(target).and_then(|&i| self.callees[i].pc).ok_or("a code pointer to a body with no entry")?;
                self.c.i64_const(i64::from(pc));
                self.set(*dest);
            }
            MirInst::Cow { dest, src, unique, field } => {
                let site = self.site(loc);
                self.cow_mark();
                self.ctx();
                self.get(*src);
                match field {
                    Some(i) => {
                        self.c.i64_const(i64::from(*i));
                        self.call_helper("coil_native_cow_field");
                    }
                    None => {
                        self.c.i64_const(i64::from(*unique));
                        self.call_helper("coil_native_cow");
                    }
                }
                self.c.local_set(self.t0);
                self.check(site);
                self.cow_note(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::CowIndex { dest, array, index } => {
                let site = self.site(loc);
                self.cow_mark();
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_cow_index");
                self.c.local_set(self.t0);
                self.check(site);
                self.cow_note(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::CowPin { dest, src } => {
                self.ctx();
                self.get(*src);
                self.call_helper("coil_native_cow_pin");
                self.set(*dest);
            }
            MirInst::CowUnpin { dest, src, saved } => {
                self.ctx();
                self.get(*src);
                self.get(*saved);
                self.call_helper("coil_native_cow_unpin");
                self.c.drop_();
                self.zero(*dest);
            }
            MirInst::RcReuse { dest, src, moved } => {
                self.ctx();
                self.get(*src);
                self.c.i64_const(i64::from(*moved));
                self.call_helper("coil_native_rc_reuse");
                self.set(*dest);
            }
            MirInst::ResumeCoro { dest, handle, send } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*handle);
                match send {
                    Some(v) => {
                        self.get(*v);
                        self.c.i64_const(1);
                    }
                    None => {
                        self.c.i64_const(0).i64_const(0);
                    }
                }
                self.push_call(site);
                self.call_helper("coil_native_resume");
                self.pop_call();
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::DoneCoro { dest, handle } => {
                self.ctx();
                self.get(*handle);
                self.call_helper("coil_native_coro_done");
                self.set_word(*dest);
            }
            // The context's yield area, as native code uses it.
            MirInst::YieldWord { dest, idx, value } => {
                let at = self.env.ctx_yield_more + 8 * (u32::from(*idx) - 1);
                self.ctx();
                self.get(*value);
                self.c.i64_store(at);
                self.c.i64_const(0);
                self.set_word(*dest);
            }
            MirInst::ResumeWord { dest, idx } => {
                let at = self.env.ctx_yield_more + 8 * (u32::from(*idx) - 1);
                self.ctx();
                self.c.i64_load(at);
                self.set_word(*dest);
                self.ctx();
                self.c.i64_const(0);
                self.c.i64_store(at);
            }
            MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, shape } if !dest_more.is_empty() => {
                let site = self.site(loc);
                self.index_wide(*array, *index, &wide(*dest, *dest_hi, dest_more), shape, site)?;
            }
            MirInst::LaneIndex { dest, dest_hi, array, index, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_lane_index");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
                self.ctx();
                self.c.i64_load(self.env.ctx_ret_hi);
                self.set_word(*dest_hi);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, more, shape } if !more.is_empty() => {
                let site = self.site(loc);
                self.write_wide(*array, Some(*index), &wide(*lo, *hi, more), shape, site)?;
                self.c.i64_eqz().if_();
                self.bail(TRAP_HELPER, site);
                self.c.end();
                self.check(site);
                self.c.i64_const(1);
                self.set(*dest);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, shape, .. } => {
                let site = self.site(loc);
                self.ctx();
                for v in [array, index, lo, hi] {
                    self.get(*v);
                }
                self.shape(shape);
                self.call_helper("coil_native_lane_store");
                self.c.drop_();
                self.check(site);
                self.c.i64_const(1);
                self.set(*dest);
            }
            MirInst::LanePush { dest, array, lo, hi, more, shape } => {
                let site = self.site(loc);
                if more.is_empty() {
                    self.ctx();
                    for v in [array, lo, hi] {
                        self.get(*v);
                    }
                    self.shape(shape);
                    self.call_helper("coil_native_lane_push");
                } else {
                    self.write_wide(*array, None, &wide(*lo, *hi, more), shape, site)?;
                }
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::LanesToWords { dest, array, shape } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.shape(shape);
                self.call_helper("coil_native_lanes_to_words");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::ByteScan { from, bound, .. } | MirInst::VecLoop { from, to: bound, .. } => {
                let op = compiler::native_mir::vector_op(inst).ok_or("a vector op the runtime's encoding cannot hold")?;
                let site = self.site(loc);
                if self.vec_loop(inst, site)? {
                    return Ok(());
                }
                let at = self.env.data_at + 8 * self.data.len() as u32;
                self.data.extend_from_slice(&op.body);
                // The frame: the start value, the position, then the inputs.
                let mut frame = vec![op.start, None];
                frame.extend(op.inputs.iter().map(|v| Some(*v)));
                self.ctx();
                self.c.i64_const(op.kind as i64).i64_const(i64::from(op.flags)).i32_const(at as i32).i64_const(op.body.len() as i64);
                let bytes = self.words(&frame, &[]);
                self.c.i64_const(frame.len() as i64);
                self.get(*from);
                self.get(*bound);
                self.call_helper("coil_native_vector");
                self.c.local_set(self.t0);
                match inst {
                    MirInst::ByteScan { dest, .. } => {
                        self.c.local_get(self.t0);
                        self.set(*dest);
                    }
                    MirInst::VecLoop { dest, pos, stop, .. } => {
                        self.c.local_get(self.spt).i64_load(0);
                        self.set(*dest);
                        if let Some(p) = pos {
                            self.c.local_get(self.spt).i64_load(8);
                            self.set(*p);
                        }
                        if let Some(st) = stop {
                            self.c.local_get(self.t0);
                            self.set(*st);
                        }
                    }
                    _ => unreachable!(),
                }
                self.release(bytes);
                self.check(site);
            }
            MirInst::CallIndirect { dest, callee, args, dicts, pair } => {
                let site = self.site(loc);
                let ws: Vec<_> = args.iter().map(|a| Some(*a)).collect();
                self.ctx();
                self.get(*callee);
                let bytes = self.words(&ws, &[]);
                self.c.i64_const(args.len() as i64).i64_const(i64::from(*dicts));
                self.push_call(site);
                // An unresolved link cannot name a real child. Only the
                // runner's exact-arity resolver can bind this generation.
                let helper = self.env.chain.and_then(|chain| chain.apply);
                if pair.is_none() && *dicts == 0 && let Some(helper) = helper
                    && (self.callees.iter().all(|c| c.func.is_some())
                        || (self.env.chain.is_some_and(|c| c.mixed_apply)
                            && !self.f.opaque_words && self.f.home_base.is_none()
                            && self.env.collect_main.is_some_and(|(main, _)| self.pc != Some(main))))
                    && let Some(chain) = self.chain_enter(u32::MAX)
                {
                    self.c.local_get(self.t1).call(helper);
                    self.drop_views();
                    self.leave_chain(chain);
                } else {
                    self.call_helper("coil_native_call_apply");
                }
                self.pop_call();
                self.c.local_set(self.t0);
                self.release(bytes);
                self.check(site);
                match pair {
                    // A two-word result: `unpair` on the one word.
                    Some((hi, unpair)) => {
                        if self.by_label.get(unpair).is_some_and(|&ci| self.callees[ci].may_park) {
                            return Err("an indirect call whose `unpair` may park".to_string());
                        }
                        let tmp = self.t0;
                        self.call_words(*unpair, &[Word::Local(tmp)], *dest, Some(*hi), site, false)?;
                    }
                    None => {
                        self.c.local_get(self.t0);
                        self.set_word(*dest);
                    }
                }
            }
            MirInst::Call { dest, dest_hi, target, args, .. } => self.call(block, inst, *dest, *dest_hi, *target, args, loc)?,
            MirInst::Yield { dest, value, from: false, .. } => {
                let site = self.site(loc);
                self.note_gen_frame();
                self.ctx();
                self.get(*value);
                self.push_call(site);
                self.call_helper("coil_native_yield");
                self.pop_call();
                self.c.local_set(self.t0);
                // Parks: a yield always does here.
                self.check(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::Yield { dest, value, from: true, receive, .. } => {
                // `yield from h`: resume `h` (sending what this generator's
                // resumer sent) and yield what it yields until it is done.
                let site = self.site(loc);
                let park = self.park.as_ref().ok_or("a yield outside a body that parks")?;
                let (send, has_send) = (park.send, park.has_send);
                self.c.block();
                self.ctx.push(Frame::If);
                self.c.loop_();
                self.ctx.push(Frame::If);
                self.ctx();
                self.get(*value);
                self.c.local_get(send).local_get(has_send);
                self.push_call(site);
                self.call_helper("coil_native_resume");
                self.pop_call();
                self.c.local_set(self.t0);
                self.check(site);
                self.ctx();
                self.get(*value);
                self.call_helper("coil_native_coro_done");
                self.c.raw(enc::I32_WRAP_I64).br_if(1);
                self.note_gen_frame();
                self.ctx();
                self.c.local_get(self.t0);
                self.push_call(site);
                self.call_helper("coil_native_yield");
                self.pop_call();
                self.c.local_set(send);
                self.check(site);
                self.ctx();
                self.c.i64_load(self.env.ctx_ret_hi).i64_eqz().raw(enc::I64_EXTEND_I32_U).local_set(has_send);
                self.c.br(0);
                self.ctx.pop();
                self.c.end();
                self.ctx.pop();
                self.c.end();
                if *receive {
                    self.c.local_get(self.t0);
                    self.set_word(*dest);
                } else {
                    self.zero(*dest);
                }
            }
        }
        Ok(())
    }

    /// Before a copy-on-write op: the copy report's mark, in `t1`.
    fn cow_mark(&mut self) {
        self.ctx();
        self.call_helper("coil_native_cow_mark");
        self.c.local_set(self.t1);
    }

    /// After it: the copies it made, noted at `site`.
    fn cow_note(&mut self, site: u64) {
        self.ctx();
        self.c.local_get(self.t1).i64_const(site as i64);
        self.call_helper("coil_native_cow_note");
        self.c.drop_();
    }

    fn check_lane_scratch(&mut self, bytes: i32, site: u64) {
        let sp = self.env.sp;
        // Check before moving the shadow stack. Compare the last byte's
        // page so that a full wasm32 memory cannot wrap the upper bound.
        self.c.global_get(sp).i32_const(bytes).raw(enc::I32_LE_U);
        self.c.global_get(sp).i32_const(15).raw(enc::I32_AND).raw(enc::I32_OR);
        self.c.global_get(sp).i32_const(1).i32_sub().i32_const(16).raw(enc::I32_SHR_U);
        self.c.memory_size().raw(enc::I32_GE_U).raw(enc::I32_OR).if_();
        self.bail(machine::native::TRAP_STACK, site);
        self.c.end();
    }

    /// A shaped wide read starts with the shape in the output buffer.
    /// Only a successful call replaces it with the element's borrowed words.
    fn index_wide(&mut self, array: ValueId, index: ValueId, dest: &[ValueId], shape: &compiler::native_mir::MirLaneShape, site: u64) -> Result<(), String> {
        if !self.env.helpers.contains_key(WIDE_INDEX) {
            return Err("runner has no wide index helper".into());
        }
        let mut out = vec![0; dest.len()];
        let k = machine::native::wide_lane_k(dest.len(), shape.tag_mask, shape.payload_mask, shape.unit_mask, &mut out, 0);
        self.check_lane_scratch((8 * out.len()).next_multiple_of(16) as i32, site);
        if machine::native::PUSH_ROUTE_CHECK && dest.len() == 3 {
            self.ctx();
            self.c.i64_const(machine::native::THREE_INDEX_ROUTE);
            self.call_helper("coil_native_probe");
            self.c.drop_();
        }
        self.ctx();
        self.get(array);
        self.get(index);
        self.c.i64_const(k as i64);
        let bytes = self.words(&[], &out);
        self.call_helper(WIDE_INDEX);
        // LaneIndex is synchronous. Release scratch before unwinding the
        // frame, and never consume the shape as output on a failed read.
        self.c.i64_eqz();
        self.ctx();
        self.c.i64_load(self.env.ctx_bail).i64_eqz().i32_eqz().raw(enc::I32_OR).if_();
        self.release(bytes);
        self.bail(TRAP_HELPER, site);
        self.c.end();
        for (i, &d) in dest.iter().enumerate() {
            self.c.local_get(self.spt).i64_load(8 * i as u32);
            self.set_word(d);
        }
        self.release(bytes);
        Ok(())
    }

    /// One synchronous helper call. The buffer holds the element's words
    /// and the three-word trailer that wide_lane_k writes for this shape.
    fn write_wide(&mut self, array: ValueId, index: Option<ValueId>, values: &[ValueId], shape: &compiler::native_mir::MirLaneShape, site: u64) -> Result<(), String> {
        let (helper, route) = match index {
            Some(_) => (WIDE_STORE, machine::native::THREE_STORE_ROUTE),
            None => (WIDE_PUSH, machine::native::THREE_PUSH_ROUTE),
        };
        if !self.env.helpers.contains_key(helper) {
            return Err(format!("runner has no {helper} helper"));
        }
        let mut trailer = [0; 3];
        let k = machine::native::wide_lane_k(values.len(), shape.tag_mask, shape.payload_mask, shape.unit_mask, &mut trailer, 0);
        self.check_lane_scratch((8 * (values.len() + trailer.len())).next_multiple_of(16) as i32, site);
        if machine::native::PUSH_ROUTE_CHECK && values.len() == 3 {
            self.ctx();
            self.c.i64_const(route);
            self.call_helper("coil_native_probe");
            self.c.drop_();
        }
        self.ctx();
        self.get(array);
        if let Some(i) = index {
            self.get(i);
        }
        let bytes = self.words(&values.iter().map(|v| Some(*v)).collect::<Vec<_>>(), &trailer);
        self.c.i64_const(k as i64);
        self.call_helper(helper);
        // Restore even when the caller's subsequent bail check unwinds.
        self.release(bytes);
        Ok(())
    }

    fn shape(&mut self, shape: &compiler::native_mir::MirLaneShape) {
        self.c.i64_const(shape.tag_mask as i64).i64_const(shape.payload_mask as i64).i64_const(shape.unit_mask as i64);
    }

    fn statics_bound(&mut self, slot: u32, site: u64) {
        self.ctx();
        self.c.i64_load(self.env.ctx_statics_len).i64_const(i64::from(slot)).raw(enc::I64_LE_U).if_();
        self.bail(TRAP_HELPER, site);
        self.c.end();
    }

    /// The frame's owner of a stored word goes (the store took its own).
    fn release_owned(&mut self, owned: Option<ValueId>) {
        if let Some(o) = owned {
            self.ctx();
            self.get(o);
            self.c.i64_const(1);
            self.call_helper("coil_native_rc");
            self.c.drop_();
        }
    }

    /// `dest = helper(ctx, values.., consts..)`, then the bail check.
    fn helper1(&mut self, dest: ValueId, name: &str, values: &[ValueId], consts: &[u64], loc: Option<common::DebugLoc>) {
        let site = self.site(loc);
        self.ctx();
        for v in values {
            self.get(*v);
        }
        for &c in consts {
            self.c.i64_const(c as i64);
        }
        self.call_helper(name);
        self.set_word(dest);
        self.check(site);
    }

    fn bin(&mut self, dest: ValueId, op: MirBinOp, ty: MirTy, lhs: ValueId, rhs: ValueId, loc: Option<common::DebugLoc>) {
        if ty == MirTy::F64 {
            let f = |s: &mut Self, v| {
                s.get(v);
                s.c.raw(enc::F64_REINTERPRET_I64);
            };
            f(self, lhs);
            f(self, rhs);
            match op {
                MirBinOp::Add => {
                    self.c.raw(enc::F64_ADD);
                }
                MirBinOp::Sub => {
                    self.c.raw(enc::F64_SUB);
                }
                MirBinOp::Mul => {
                    self.c.raw(enc::F64_MUL);
                }
                MirBinOp::Div => {
                    self.c.raw(enc::F64_DIV);
                }
                MirBinOp::Rem => self.call_helper("coil_native_fmod"),
                MirBinOp::Pow => self.call_helper("coil_native_powf"),
                // Nothing lowers a float bit op.
                _ => {
                    self.c.drop_().drop_();
                    self.c.i64_const(f64::NAN.to_bits() as i64).raw(enc::F64_REINTERPRET_I64);
                }
            }
            self.c.raw(enc::I64_REINTERPRET_F64);
            self.set(dest);
            return;
        }
        let (a, b, d) = (self.l(lhs), self.l(rhs), self.l(dest));
        match op {
            MirBinOp::Add | MirBinOp::Sub => {
                let add = op == MirBinOp::Add;
                self.c.local_get(a).local_get(b).raw(if add { enc::I64_ADD } else { enc::I64_SUB }).local_set(self.t0);
                // Overflow: add when both operands differ in sign from the
                // result; sub when they differ in sign and the result's
                // differs from `a`'s.
                if add {
                    self.c.local_get(a).local_get(self.t0).raw(enc::I64_XOR).local_get(b).local_get(self.t0).raw(enc::I64_XOR);
                } else {
                    self.c.local_get(a).local_get(b).raw(enc::I64_XOR).local_get(a).local_get(self.t0).raw(enc::I64_XOR);
                }
                self.c.raw(enc::I64_AND).i64_const(0).raw(enc::I64_LT_S).if_();
                let site = self.site(loc);
                self.bail(TRAP_OVERFLOW, site);
                self.c.end();
                self.c.local_get(self.t0).local_set(d);
            }
            MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor => {
                let code = match op {
                    MirBinOp::BitAnd => enc::I64_AND,
                    MirBinOp::BitOr => enc::I64_OR,
                    _ => enc::I64_XOR,
                };
                self.c.local_get(a).local_get(b).raw(code).local_set(d);
            }
            _ => {
                let code = match op {
                    MirBinOp::Mul => machine::native::WASM_INT_MUL,
                    MirBinOp::Div => machine::native::WASM_INT_DIV,
                    MirBinOp::Rem => machine::native::WASM_INT_REM,
                    MirBinOp::Shl => machine::native::WASM_INT_SHL,
                    MirBinOp::Shr => machine::native::WASM_INT_SHR,
                    _ => machine::native::WASM_INT_POW,
                };
                let site = self.site(loc);
                self.ctx();
                self.c.i64_const(code as i64).local_get(a).local_get(b);
                self.call_helper("coil_native_int_op");
                self.c.local_set(d);
                self.check(site);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn call(&mut self, block: usize, inst: &MirInst, dest: ValueId, dest_hi: Option<ValueId>, target: Label, args: &[ValueId], loc: Option<common::DebugLoc>) -> Result<(), String> {
        let f = self.f;
        let site = self.site(loc);
        let words: Vec<Word> = args.iter().map(|a| Word::Value(*a)).collect();
        let tail = is_tail_call_inst(f, &f.blocks[block], inst);
        self.call_words(target, &words, dest, dest_hi, site, tail)
    }

    /// A direct call of `target` on `args`, its words to `dest` and
    /// `dest_hi`. `tail`: the call is the body's result, which a callee
    /// with code returns in its place (`return_call`).
    fn call_words(&mut self, target: Label, args: &[Word], dest: ValueId, dest_hi: Option<ValueId>, site: u64, tail: bool) -> Result<(), String> {
        let &ci = self.by_label.get(&target).ok_or("a call of a body with no code")?;
        let callee = self.callees[ci].clone();
        if callee.is_drop {
            // Resuming a parked call re-enters this op and would claim twice.
            // Keep those callers on MIR, including any interpreted callee.
            let (Some(pc), Some(func), [Word::Value(receiver)]) = (callee.pc, callee.func, args) else {
                return Err("a drop without a compiled entry and receiver".to_string());
            };
            if pc == u32::MAX || callee.may_park || self.park_site.is_some() || callee.words != 1 || dest_hi.is_some() {
                return Err("a drop that may park or requires a different call shape".to_string());
            }
            self.ctx();
            self.c.i64_const(i64::from(pc));
            self.get(*receiver);
            self.call_helper("coil_native_claim");
            self.c.i64_eqz().if_();
            self.zero(dest);
            self.c.else_();
            // Keep the frame even in tail position for the normal bail exit.
            self.ctx();
            self.get(*receiver);
            self.c.call(func);
            self.drop_views();
            self.set_word(dest);
            self.check(site);
            self.c.end();
            return Ok(());
        }
        let push = |s: &mut Self, w: Option<&Word>| match w {
            Some(Word::Value(v)) => s.get(*v),
            Some(Word::Local(l)) => {
                s.c.local_get(*l);
            }
            None => {
                s.c.i64_const(0);
            }
        };
        match callee.func {
            Some(func) => {
                // A frame with homes stays for its cleanup pad.
                // A callee that may park returns here: its park record
                // follows this frame's.
                let tail = tail && callee.words == self.words && self.homes.is_none() && !callee.may_park;
                self.ctx();
                for i in 0..callee.params {
                    push(self, args.get(i));
                }
                if tail {
                    self.leave();
                    self.c.return_call(func);
                    // The block's own return never runs; it stays valid code.
                    return Ok(());
                }
                let record = callee.may_park;
                if record {
                    self.push_call(site);
                    if callee.collect_leaf && args.is_empty() {
                        self.publish_caller(site);
                    }
                }
                let chain = if record && callee.collects && args.iter().all(|a| matches!(a, Word::Value(_))) {
                    callee.pc.and_then(|pc| self.chain_enter(pc))
                } else { None };
                self.c.call(func);
                if let Some(chain) = chain {
                    self.leave_chain(chain);
                }
                if record {
                    self.pop_call();
                }
                self.drop_views();
                if callee.words == 2 {
                    match dest_hi {
                        Some(h) => self.set(h),
                        None => {
                            self.c.drop_();
                        }
                    }
                }
                self.set(dest);
                self.check(site);
            }
            None => {
                let pc = callee.pc.ok_or("a call of a body with no entry")?;
                let n = callee.params.max(args.len());
                self.ctx();
                self.c.i64_const(i64::from(pc));
                let bytes = (n * 8).next_multiple_of(16) as i32;
                let sp = self.env.sp;
                self.c.global_get(sp).i32_const(bytes).i32_sub().local_tee(self.spt).global_set(sp);
                for i in 0..n {
                    self.c.local_get(self.spt);
                    push(self, args.get(i));
                    self.c.i64_store((i * 8) as u32);
                }
                self.c.local_get(self.spt).i64_const(n as i64);
                self.push_call(site);
                if site != NO_SITE && callee.mixed_call && callee.params == args.len() && n <= 512
                    && callee.words == 1 && dest_hi.is_none()
                    && (n == 0 || args.iter().any(|w| matches!(w, Word::Value(v) if ty_of(self.f, *v) == MirTy::HeapRef)))
                    && args.iter().all(|w| matches!(w, Word::Value(v)
                        if matches!(ty_of(self.f, *v), MirTy::HeapRef | MirTy::I64 | MirTy::Bool | MirTy::F64)))
                    && let Some(helper) = self.mixed_enter(pc, n)
                {
                    self.c.local_get(self.t1);
                    if let [Word::Value(v)] = args {
                        self.c.i32_const(v.index() as i32);
                    } else if n != 0 {
                        // enter copied the caller. Reuse its scratch for
                        // the ordered MIR source slots, never a deduped set.
                        let at = self.env.data_at as i32;
                        for (i, word) in args.iter().enumerate() {
                            let Word::Value(v) = word else { unreachable!() };
                            self.c.i32_const(at).i32_const(v.index() as i32).i32_store((4 * i) as u32);
                        }
                        self.c.i32_const(at).i32_const(n as i32);
                    }
                    self.c.call(helper);
                } else {
                    self.call_helper("coil_native_call_pc");
                }
                self.pop_call();
                self.set_word(dest);
                self.release(bytes as u32);
                self.check(site);
                if let Some(h) = dest_hi {
                    self.ctx();
                    self.c.i64_load(self.env.ctx_ret_hi);
                    self.set_word(h);
                }
            }
        }
        Ok(())
    }
}

/// The entry the runtime calls: `(ctx, *const u64 words) -> u64`, which
/// unpacks the words, calls body function `func` and leaves a second word
/// in `ctx.ret_hi`.
pub fn entry_body(env: &Env, f: &MirFunc, func: u32) -> Vec<u8> {
    let mut c = Code::default();
    let words = ret_words(f);
    // On the runtime written in Coil an entry is `(i64, i64) -> i64`, as
    // its calls through a pointer are.
    let wrap = |c: &mut Code| {
        if env.coil_rt {
            c.raw(enc::I32_WRAP_I64);
        }
    };
    if coil_rt_pad(env, f) {
        c.local_get(0);
        wrap(&mut c);
        c.local_get(1).i64_store(env.ctx_ret_hi);
    }
    c.local_get(0);
    wrap(&mut c);
    for (i, &p) in f.params.iter().enumerate() {
        c.local_get(1);
        wrap(&mut c);
        c.i64_load((i * 8) as u32);
        if ty_of(f, p) == MirTy::Bool {
            c.i64_const(0xff).raw(enc::I64_AND).i64_const(1).raw(enc::I64_EQ).raw(enc::I64_EXTEND_I32_U);
        }
    }
    c.call(func);
    // Locals: one i64 for the high word.
    let mut out = Vec::new();
    if words == 2 {
        c.local_set(2);
        c.local_get(0);
        wrap(&mut c);
        c.local_get(2).i64_store(env.ctx_ret_hi);
        out.extend_from_slice(&[1, 1, enc::I64]);
    } else {
        out.push(0);
    }
    c.end();
    out.extend_from_slice(&c.b);
    out
}

/// A word type whose count native code updates inline: an object or null.
fn counted_inline(t: MirTy) -> bool {
    matches!(t, MirTy::HeapRef | MirTy::NicheOpt | MirTy::NicheRes)
}

/// `fold_mul(a, b)`, `machine::hash_seed::fold_mul`: the low word of the
/// 128-bit product of `a` and `b` xored with its high word, which wasm has
/// no instruction for; the in-place map ops call it.
pub fn fold_mul_body() -> Vec<u8> {
    const M: i64 = 0xFFFF_FFFF;
    let (a, b, a0, a1, b0, b1, p01, p10) = (0, 1, 2, 3, 4, 5, 6, 7);
    let mut c = Code::default();
    c.local_get(a).i64_const(M).raw(enc::I64_AND).local_set(a0);
    c.local_get(a).i64_const(32).raw(enc::I64_SHR_U).local_set(a1);
    c.local_get(b).i64_const(M).raw(enc::I64_AND).local_set(b0);
    c.local_get(b).i64_const(32).raw(enc::I64_SHR_U).local_set(b1);
    c.local_get(a0).local_get(b1).raw(enc::I64_MUL).local_set(p01);
    c.local_get(a1).local_get(b0).raw(enc::I64_MUL).local_set(p10);
    // The low product's carry into the high word: `a0` holds the middle sum.
    c.local_get(a0).local_get(b0).raw(enc::I64_MUL).i64_const(32).raw(enc::I64_SHR_U);
    c.local_get(p01).i64_const(M).raw(enc::I64_AND).raw(enc::I64_ADD);
    c.local_get(p10).i64_const(M).raw(enc::I64_AND).raw(enc::I64_ADD).local_set(a0);
    c.local_get(a).local_get(b).raw(enc::I64_MUL);
    c.local_get(a1).local_get(b1).raw(enc::I64_MUL);
    c.local_get(p01).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD);
    c.local_get(p10).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD);
    c.local_get(a0).i64_const(32).raw(enc::I64_SHR_U).raw(enc::I64_ADD);
    c.raw(enc::I64_XOR).end();
    let mut out = vec![1, 6, enc::I64];
    out.extend_from_slice(&c.b);
    out
}
