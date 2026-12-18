//! Native code entry points.
//!
//! A backend (`coil-native`, or the interpreter on the same ABI) installs
//! each body here, keyed by its entry id, and the driver runs them.
//!
//! A trap panics natively: the first frame raises it and every frame on the
//! way out adds its site to the trace ([`coil_native_unwind`]). See
//! `docs/internals/native.md`.

/// Shared state between the runtime and native code. `#[repr(C)]`: the native
/// code reads and writes these fields at fixed offsets.
#[repr(C)]
#[derive(Debug)]
pub struct NativeCtx {
    /// Non-zero once a helper stopped the call, or it is unwinding
    /// ([`BAIL_PANIC`]).
    pub bail: u64,
    /// Native code traps when its stack pointer drops below this address,
    /// near the real end of the stack it runs on ([`stack_limit_at`]).
    pub stack_limit: u64,
    /// The machine's heap, for helpers that allocate (null: they bail).
    pub heap: *mut crate::memory::Heap,
    /// Objects helpers allocated during this call. No collection runs
    /// while native code holds raw heap words, so the runtime collects after
    /// the call returns; with a collection due, it collects at its next
    /// safepoint.
    pub allocs: u64,
    /// The second result word of a body that returns two
    /// ([`NativeEntry::ret_words`] `2`): the entry stores it here.
    pub ret_hi: u64,
    /// The program's string table and the machine's cache of its
    /// interned objects (`STRING`), `strings_len` entries each.
    pub strings: *const String,
    pub string_cache: *mut common::Value,
    pub strings_len: u64,
    /// Non-zero when the program has `drop` finalizers: an early free may
    /// then run one, so `FreeEarly` bails and the runtime runs it.
    pub has_finalizers: u64,
    /// The machine's statics (`LoadStatic` / `StoreStatic`), `statics_len`
    /// words.
    pub statics: *mut common::Value,
    pub statics_len: u64,
    /// The [`TRAP_OVERFLOW`]-style code of the trap a helper hit (`0`: an
    /// operation native code does not model).
    pub trap: u64,
    /// While native code unwinds a panic: the site of each native frame,
    /// innermost first (indexes into [`NativeCode::sites`]).
    pub trace: *mut Vec<u32>,
    /// The message of a [`TRAP_MESSAGE`] panic.
    pub message: *mut String,
    /// The machine running the call, for [`NativeHost`] (null: helpers
    /// that need it bail).
    pub machine: *mut std::ffi::c_void,
    pub host: NativeHost,
    /// runtime calls the call made: the runtime then checks for a collection.
    pub host_calls: u64,
    /// Non-zero when a collection is due and the call can no longer bail
    /// for the runtime to run it: native code collects at its next safepoint
    /// ([`coil_native_collect`]).
    pub gc_due: u64,
    /// Bumped by every point where a collection may have run (a safepoint
    /// collection, a runtime call): native code then reloads its rooted words.
    pub gc_epoch: u64,
    /// Cleanup pads of the frames a panic unwound, innermost
    /// first ([`coil_native_defer`]): the runtime runs them once it reported
    /// the panic, as it runs its own frames' pads.
    pub pads: *mut Vec<NativePad>,
    /// While a native frame makes a call that may run interpreted code (which may
    /// panic and print a backtrace): a chain of `[next, site]` records on
    /// the native stack, innermost first, `0`-terminated, naming each such
    /// frame's call site ([`NativeCode::sites`]).
    pub calls: u64,
    /// The heap's counters and nursery cursors, which inline allocation
    /// reads and bumps ([`crate::memory::inline_object`]); null without a
    /// heap.
    pub alloc_counts: *mut crate::memory::HeapCounts,
    pub alloc_bumps: *mut crate::memory::Bump,
    /// The running entry's [`NativeEntry::data`] (or a pad's
    /// [`NativePad::data`]): an engine with one entry function for every
    /// body reads which body to run here.
    pub entry_data: u64,
    /// The runtime's step budget (`Runtime::set_step_budget`), for
    /// an engine that counts steps: a charge that reaches zero stops the
    /// call with [`TRAP_BUDGET`].
    pub fuel: *mut u64,
    /// The runtime's host natives: what [`coil_native_host`] may call
    /// (null: no runtime, the standard ones).
    pub natives: *const crate::ffi::Natives,
    /// The runtime's coverage counters ([`coil_native_probe`]).
    pub probes: *mut Vec<u32>,
    /// Non-zero when the call is to park instead of unwinding: see
    /// [`ParkedCall`].
    pub park: u64,
    /// The word a parking call yields. For PARK_WAIT only, the exact
    /// parked state lending certified homes, or zero for an opaque wait.
    pub park_word: u64,
    /// Why the call parked (`PARK_*`), once it did.
    pub park_kind: u64,
    /// What a parked call left, for [`ParkedCall`] (null: it did not park).
    pub parked: *mut std::ffi::c_void,
    pub park_free: Option<unsafe fn(*mut std::ffi::c_void)>,
    /// A parked call this one goes on with (null: a new call), and how.
    pub resume: *mut std::ffi::c_void,
    pub resume_word: u64,
    pub resume_how: u64,
    /// The program's compiled bodies, for [`coil_native_call_value`] to
    /// enter a plain function value's body on this context (null: through
    /// the runtime).
    pub code: *const NativeCode,
    /// A direct MIR wait may name a stable home array here with its mask
    /// and the matching parked state in park_word. This grants no close.
    /// A generator body about to yield names its frame's homes here, and
    /// in [`Self::gen_mask`] the ones that own a count (`0`: unknown, so
    /// the cycle collector keeps the generator; [`GEN_FRAME_EMPTY`] when it
    /// has no homes). These travel with the yielding continuation.
    pub gen_homes: u64,
    pub gen_mask: u64,
    /// [`NativeCode::fast`] of [`Self::code`] when a function value may
    /// enter its body from native code with no runtime call (code, heap
    /// and machine set, no engine entry data), with its length; null and
    /// `0` otherwise.
    pub fast: *const u64,
    pub fast_len: u64,
    /// Function values that live as long as the program (a lambda with
    /// nothing captured), by `(addr >> 4) % FN_CACHE_SLOTS`: the address
    /// and its [`NativeCode::fast`] word, filled by
    /// [`coil_native_fn_entry`]; native code enters a hit's body as it
    /// does a code offset's.
    pub fn_cache: [[u64; 2]; FN_CACHE_SLOTS],
    /// The process's hash seed (`crate::hash_seed::seed`), which inline
    /// `hash_combine` mixes with.
    pub hash_seed: u64,
}

/// Slots of [`NativeCtx::fn_cache`].
pub const FN_CACHE_SLOTS: usize = 16;
pub const NATIVE_CTX_FN_CACHE: i32 = std::mem::offset_of!(NativeCtx, fn_cache) as i32;
/// Byte offset of [`NativeCtx::hash_seed`].
pub const NATIVE_CTX_HASH_SEED: i32 = std::mem::offset_of!(NativeCtx, hash_seed) as i32;

/// Byte offsets of [`NativeCtx::string_cache`] and [`NativeCtx::strings_len`].
pub const NATIVE_CTX_STRING_CACHE: i32 = std::mem::offset_of!(NativeCtx, string_cache) as i32;
pub const NATIVE_CTX_STRINGS_LEN: i32 = std::mem::offset_of!(NativeCtx, strings_len) as i32;

/// [`NativeCtx::gen_homes`] of a generator frame without homes: it owns
/// nothing while suspended.
pub const GEN_FRAME_EMPTY: u64 = 8;
pub const NATIVE_CTX_GEN_HOMES: i32 = std::mem::offset_of!(NativeCtx, gen_homes) as i32;
pub const NATIVE_CTX_GEN_MASK: i32 = std::mem::offset_of!(NativeCtx, gen_mask) as i32;
/// Byte offsets of [`NativeCtx::fast`], [`NativeCtx::fast_len`],
/// [`NativeCtx::host_calls`] and [`NativeCtx::gc_epoch`].
pub const NATIVE_CTX_FAST: i32 = std::mem::offset_of!(NativeCtx, fast) as i32;
pub const NATIVE_CTX_FAST_LEN: i32 = std::mem::offset_of!(NativeCtx, fast_len) as i32;
pub const NATIVE_CTX_HOST_CALLS: i32 = std::mem::offset_of!(NativeCtx, host_calls) as i32;

/// The host-native groups an AOT executable links ([`install_aot_host_groups`]).
static AOT_HOST_GROUPS: std::sync::OnceLock<Vec<(crate::host_natives::HostPush, u32, u32)>> =
    std::sync::OnceLock::new();

/// Install the host-native groups an AOT executable's object lists
/// (`coil_aot_host_groups`): its program calls no native outside them.
///
/// # Safety
/// `groups` points at `n` records whose `push` is a `coil_host_group_K` symbol.
pub unsafe fn install_aot_host_groups(groups: *const crate::host_natives::AotHostGroup, n: usize) {
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups, n) };
    let groups = groups
        .iter()
        .map(|g| {
            (
                unsafe { *g.push.cast::<crate::host_natives::HostPush>() },
                g.first,
                g.count,
            )
        })
        .collect();
    let _ = AOT_HOST_GROUPS.set(groups);
}

/// The host table of an AOT executable: the natives of the groups its
/// object links ([`install_aot_host_groups`]), absent slots elsewhere.
pub fn aot_host_natives() -> Vec<std::sync::Arc<dyn crate::ffi::NativeFn>> {
    crate::host_natives::host_natives_of_groups(AOT_HOST_GROUPS.get().map_or(&[], Vec::as_slice))
}

/// A `defer` cleanup pad: called with its frame's homes.
pub type NativePadFn = unsafe extern "C" fn(ctx: *mut NativeCtx, homes: *const u64) -> u64;

/// Walks an engine's own frames for [`NativeCtx::call_sites`]: `data` is
/// the record's, and each frame's call site goes to `out`, innermost first.
pub type SiteScanFn = unsafe fn(data: *mut std::ffi::c_void, out: &mut Vec<u32>);

/// The pad of one native frame a panic unwound, with a copy of its homes.
pub struct NativePad {
    pub func: NativePadFn,
    pub homes: Vec<u64>,
    /// Copied to [`NativeCtx::entry_data`] for the pad.
    pub data: usize,
}

/// In a [`NativeCtx::calls`] record's site word: `[next, SITES_SCAN,
/// SiteScanFn, data]`, a record of an engine that keeps its frames itself
/// and names their call sites only when asked.
pub const SITES_SCAN: u64 = u64::MAX;

/// Fresh JIT condition wait: [next, WAIT_SITE_TAG | site, homes, mask].
/// Only the high half distinguishes it from a normal two-word record.
/// Backtraces still read the low 32 bits as the original site.
pub const WAIT_SITE_TAG: u64 = 0x5741_4954_0000_0000;
/// A helper wait has the same layout but requires exactly one caller.
pub const WAIT_HELPER_TAG: u64 = 0x5741_4948_0000_0000;
/// A direct task call adds a fifth word, the statically called helper PC.
pub const WAIT_CALLER_TAG: u64 = 0x5741_4943_0000_0000;

/// Byte offset of [`NativeCtx::heap`].
pub const NATIVE_CTX_HEAP: i32 = std::mem::offset_of!(NativeCtx, heap) as i32;

/// Byte offset of [`NativeCtx::gc_epoch`].
pub const NATIVE_CTX_GC_EPOCH: i32 = std::mem::offset_of!(NativeCtx, gc_epoch) as i32;

/// Byte offset of [`NativeCtx::gc_due`].
pub const NATIVE_CTX_GC_DUE: i32 = std::mem::offset_of!(NativeCtx, gc_due) as i32;
/// Byte offset of [`NativeCtx::has_finalizers`].
pub const NATIVE_CTX_HAS_FINALIZERS: i32 = std::mem::offset_of!(NativeCtx, has_finalizers) as i32;

/// Byte offset of [`NativeCtx::calls`].
pub const NATIVE_CTX_CALLS: i32 = std::mem::offset_of!(NativeCtx, calls) as i32;

pub use crate::memory::{
    ArraySlots, InlineObject, InlineShape, ProductSlots, StringAlloc, StringFree, StringSlots,
    array_slots, inline_object, layout_fingerprint, product_slots, string_alloc, string_free,
    string_slots,
};

/// Byte offsets of [`NativeCtx::alloc_counts`] and [`NativeCtx::alloc_bumps`].
pub const NATIVE_CTX_ALLOC_COUNTS: i32 = std::mem::offset_of!(NativeCtx, alloc_counts) as i32;
pub const NATIVE_CTX_ALLOC_BUMPS: i32 = std::mem::offset_of!(NativeCtx, alloc_bumps) as i32;

/// Byte offsets in [`crate::memory::HeapCounts`] and [`crate::memory::Bump`]
/// inline allocation reads and writes.
pub const COUNTS_INLINE_GATE: i32 =
    std::mem::offset_of!(crate::memory::HeapCounts, inline_gate) as i32;
pub const COUNTS_FIN_WORDS: i32 = std::mem::offset_of!(crate::memory::HeapCounts, fin_words) as i32;
pub const COUNTS_FIN_LEN: i32 = std::mem::offset_of!(crate::memory::HeapCounts, fin_len) as i32;
pub const COUNTS_ALLOC_BYTES: i32 =
    std::mem::offset_of!(crate::memory::HeapCounts, alloc_bytes) as i32;
pub const COUNTS_LIVE_COUNT: i32 =
    std::mem::offset_of!(crate::memory::HeapCounts, live_count) as i32;
/// A lock object's cells word (`thread::Atomic`, `thread::SharedBuffer`).
pub const MUTEX_CELLS: i32 = crate::memory::MUTEX_CELLS_OFFSET;
pub const BUMP_NEXT: i32 = std::mem::offset_of!(crate::memory::Bump, next) as i32;
pub const BUMP_END: i32 = std::mem::offset_of!(crate::memory::Bump, end) as i32;
/// Head of a nursery class's early-freed slots ([`crate::memory::Bump::free`]).
pub const BUMP_FREE: i32 = std::mem::offset_of!(crate::memory::Bump, free) as i32;
/// Where a freed young slot links the next one ([`crate::memory::FREE_LINK`]).
pub const BUMP_FREE_LINK: i32 = crate::memory::FREE_LINK as i32;
pub const BUMP_BYTES: i32 = std::mem::size_of::<crate::memory::Bump>() as i32;

impl NativeCtx {
    /// The sites of [`Self::calls`], innermost first.
    pub(crate) fn call_sites(&self) -> Vec<u32> {
        let mut out = Vec::new();
        let mut at = self.calls as *const u64;
        while !at.is_null() {
            // SAFETY: native code links only live records of its frames.
            unsafe {
                let site = *at.add(1);
                if site == SITES_SCAN {
                    let scan = std::mem::transmute::<usize, SiteScanFn>(*at.add(2) as usize);
                    scan(*at.add(3) as *mut std::ffi::c_void, &mut out);
                } else {
                    out.push(site as u32);
                }
                at = *at as *const u64;
            }
        }
        out
    }
}

/// What native code asks of the machine that runs it, type-erased over its
/// stack size. Each takes [`NativeCtx::machine`].
#[derive(Clone, Copy, Debug)]
pub struct NativeHost {
    /// Write `text` as `PRINT` does.
    pub print: unsafe fn(*mut std::ffi::c_void, &str),
    /// The running task and the live ones, for a debugger: see
    /// [`debug_tasks`].
    pub tasks: unsafe fn(*mut std::ffi::c_void) -> DebugTasks,
    /// What a call of function word `callee` on the words comes to, the last
    /// `usize` of them dictionaries: see [`apply_value`].
    pub apply: unsafe fn(*mut std::ffi::c_void, u64, &[common::Value], usize) -> Applied,
    /// Call the function value (or code pointer) word on `args`, the last
    /// `u32` of them instance dictionaries, as `CallIndirect` does; same
    /// result and panic rules as `call`.
    pub call_value: unsafe fn(
        *mut std::ffi::c_void,
        *mut NativeCtx,
        u64,
        &[common::Value],
        u32,
        &mut bool,
    ) -> u64,
    /// Before a call of the body at `pc` on `word`: `1` when `pc` is no
    /// `drop`; else, claiming the finalizer, `2` when this
    /// call claimed it and `0` when it ran already (skip the call).
    pub claim: unsafe fn(*mut std::ffi::c_void, u32, u64) -> u64,
    /// Resume the generator word (with the sent word when the `bool` says
    /// so), as `ResumeCoro` does: its body runs on the runtime until it yields
    /// or returns, and that word comes back; same panic rules as `call`.
    pub resume:
        unsafe fn(*mut std::ffi::c_void, *mut NativeCtx, u64, Option<u64>, &mut bool) -> u64,
    /// Collect, with the context's roots pinned.
    pub collect: unsafe fn(*mut std::ffi::c_void, *mut NativeCtx),
    /// `gc_collect`: a full collection, with the context's roots pinned;
    /// returns the bytes freed and sets the `bool` when a `drop` panicked.
    pub gc: unsafe fn(*mut std::ffi::c_void, *mut NativeCtx, &mut bool) -> u64,
    /// `FreeEarly` now, running the `drop`s it owes (with the context's
    /// roots pinned); `false` when one panicked (the runtime reported it).
    pub free: unsafe fn(*mut std::ffi::c_void, *mut NativeCtx, u64, bool) -> bool,
    /// Run the FFI op (`FfiLoad` / `DeclareFFI` / `FfiInvoke`, by opcode
    /// byte) with its operand on `args`, on the runtime.
    pub ffi: MachineHostFn,
    /// A direct extern call's struct ([`coil_native_ffi_struct_in`],
    /// [`coil_native_ffi_struct_out`], [`coil_native_ffi_arg`]), by mode:
    /// [`FFI_STRUCT_PACK`] packs the record word into struct id's C bytes at
    /// the pointer (`Some(1)`, or `Some(0)` when it cannot);
    /// [`FFI_STRUCT_NEW`] makes a new record of the bytes there;
    /// [`FFI_STRUCT_INTO`] writes them into the record word's fields
    /// (`Some(1)`, or `Some(0)`). `None`: nothing ran.
    pub ffi_struct: unsafe fn(*mut std::ffi::c_void, u32, u64, *mut u8, u8) -> Option<u64>,
    /// A direct extern call that a C callback may interrupt
    /// ([`coil_native_cb_enter`], [`coil_native_cb_leave`],
    /// [`coil_native_callback`]), by op ([`CB_ENTER`], [`CB_LEAVE`],
    /// [`CB_CALL`]) on two operands and a callback's argument words.
    pub callback:
        unsafe fn(*mut std::ffi::c_void, *mut NativeCtx, u8, u64, u64, *const u64, usize) -> u64,
    /// Run the ordinary host native `id` on `args` in `layout` as the runtime's
    /// `HostInvoke` does, without interpreting a body: a native that would block the
    /// task parks the fiber the call runs on. `None`: it is no ordinary
    /// native (nothing ran).
    pub invoke: InvokeFn,
}

/// [`NativeHost::invoke`]: machine, context, native id, layout, arguments.
pub type InvokeFn =
    unsafe fn(*mut std::ffi::c_void, *mut NativeCtx, u64, u64, &[common::Value]) -> Option<Invoked>;

/// What [`NativeHost::invoke`] did.
pub enum Invoked {
    /// It returned this word.
    Value(u64),
    /// It panicked with this message (not reported yet).
    Panic(String),
    /// The task was cancelled while it waited: the runtime armed the unwind.
    Unwound,
}

/// What calling a function value comes to.
pub enum Applied {
    /// A value at once (a partial application).
    Value(u64),
    /// A call of the body at `pc` on these words, for an engine to run as
    /// one of its own frames.
    Call { pc: usize, args: Vec<common::Value> },
    /// Anything else: [`coil_native_call_value`] does it.
    Other,
}

/// See [`Applied`].
///
/// # Safety
/// `ctx` is a live call's [`NativeCtx`]; `args` points at `n` words.
pub unsafe fn apply_value(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    dicts: u64,
) -> Applied {
    let c = unsafe { &*ctx };
    if c.machine.is_null() {
        return Applied::Other;
    }
    // SAFETY: as this function's.
    let words: Vec<common::Value> = (0..n as usize)
        .map(|i| common::Value::from(unsafe { *args.add(i) }))
        .collect();
    // SAFETY: `machine` is the live machine `host` was made for.
    unsafe { (c.host.apply)(c.machine, callee, &words, dicts as usize) }
}

/// The running task's id and each live task's `(id, name, state)`.
pub type DebugTasks = (u64, Vec<(u64, String, String)>);

/// The tasks of the run `ctx` belongs to. No scheduler: task `0` and no list.
///
/// # Safety
/// `ctx` is a live call's [`NativeCtx`].
pub unsafe fn debug_tasks(ctx: *mut NativeCtx) -> DebugTasks {
    let c = unsafe { &*ctx };
    if c.machine.is_null() {
        return (0, Vec::new());
    }
    // SAFETY: `machine` is the live machine `host` was made for.
    unsafe { (c.host.tasks)(c.machine) }
}

/// The message of the trap `code` stopped the call with.
///
/// # Safety
/// `ctx` is a live call's [`NativeCtx`].
pub unsafe fn trap_text(ctx: *mut NativeCtx, code: u64) -> String {
    let c = unsafe { &*ctx };
    let code = if code == TRAP_HELPER { c.trap } else { code };
    // SAFETY: `call` set `message` for the call.
    let message = if c.message.is_null() {
        String::new()
    } else {
        unsafe { (*c.message).clone() }
    };
    NativePanic {
        code,
        message,
        trace: Vec::new(),
        pads: Vec::new(),
    }
    .message()
    .to_string()
}

/// [`NativeHost::host`]: machine, context, native id, layout, arguments,
/// panicked flag.
pub type MachineHostFn = unsafe fn(
    *mut std::ffi::c_void,
    *mut NativeCtx,
    u64,
    u64,
    &[common::Value],
    &mut bool,
) -> Option<u64>;

impl NativeHost {
    const NONE: Self = Self {
        print: |_, _| {},
        tasks: |_| (0, Vec::new()),
        apply: |_, _, _, _| Applied::Other,
        call_value: |_, _, _, _, _, _| 0,
        resume: |_, _, _, _, _| 0,
        claim: |_, _, _| 1,
        collect: |_, _| {},
        gc: |_, _, _| 0,
        free: |_, _, _, _| true,
        ffi: |_, _, _, _, _, _| None,
        ffi_struct: |_, _, _, _, _| None,
        callback: |_, _, _, _, _, _, _| 0,
        invoke: |_, _, _, _, _| None,
    };
}

/// The machine a native call runs on, as raw pointers: native code and the
/// runtime calls it makes reach the machine while the call runs, so `call`
/// holds no Rust borrow of it.
pub(crate) struct NativeEnv {
    pub(crate) heap: *mut crate::memory::Heap,
    pub(crate) strings: *const String,
    pub(crate) string_cache: *mut common::Value,
    pub(crate) strings_len: usize,
    pub(crate) has_finalizers: bool,
    pub(crate) statics: *mut common::Value,
    pub(crate) statics_len: usize,
    pub(crate) machine: *mut std::ffi::c_void,
    pub(crate) host: NativeHost,
    pub(crate) fuel: *mut u64,
    pub(crate) natives: *const crate::ffi::Natives,
    pub(crate) probes: *mut Vec<u32>,
    /// The compiled bodies ([`NativeCtx::code`]).
    pub(crate) code: *const NativeCode,
}

/// [`coil_native_unwind`] codes: why native code stopped. `TRAP_HELPER`
/// takes the code a helper left in [`NativeCtx::trap`].
pub const TRAP_HELPER: u64 = 0;
pub const TRAP_OVERFLOW: u64 = 1;
pub const TRAP_DIV_ZERO: u64 = 2;
pub const TRAP_NEGATIVE_EXPONENT: u64 = 3;
pub const TRAP_SHIFT: u64 = 4;
pub const TRAP_OUT_OF_BOUNDS: u64 = 5;
pub const TRAP_STACK: u64 = 6;
/// The stack limit of a call another thread cancelled: a stop
/// ([`crate::thread::stop_calls`]) or a cancelled speculative job. Native
/// code traps on it at function entry and polled loop headers; the MIR
/// interpreter looks for it at each frame start and taken back-edge.
pub const CANCELLED_STACK_LIMIT: u64 = crate::thread::CANCELLED_STACK_LIMIT;
/// A panic with the message in [`NativeCtx::message`].
pub const TRAP_MESSAGE: u64 = 7;
/// A runtime call native code made panicked; the runtime already reported it.
pub const TRAP_PANICKED: u64 = 8;
/// An explicit `panic(msg)`: the message in [`NativeCtx::message`].
pub const TRAP_EXPLICIT: u64 = 9;
/// Not a panic: the call's fiber parked (its task suspended inside it);
/// the task suspends at the `CALL` (`driver.rs`).
pub const TRAP_PARKED: u64 = 10;
/// Not a panic: a generator's close unwinds its body from the yield it is
/// suspended at, collecting its armed `defer`s (`gen_fiber.rs`).
pub const TRAP_CLOSE: u64 = 11;
/// The step budget ran out, or the heap outgrew its cap, which drains it.
pub const TRAP_BUDGET: u64 = 12;
/// No site: a frame that pushes nothing onto the panic's trace.
pub const NO_SITE: u64 = u32::MAX as u64;

/// [`NativeCtx::bail`] of a call that is unwinding (`1`: a helper stopped it).
pub const BAIL_PANIC: u64 = 2;

/// [`NativeCtx::bail`] of a call that parked ([`NativeCtx::parked`] holds
/// its frames): not a panic. Each frame on the way out sees a flag, as it
/// would for a panic, and leaves its own state with the callee's instead
/// of unwinding.
pub const BAIL_PARKED: u64 = 3;

/// Byte offsets of [`NativeCtx::statics`] and [`NativeCtx::statics_len`].
pub const NATIVE_CTX_STATICS: i32 = std::mem::offset_of!(NativeCtx, statics) as i32;
pub const NATIVE_CTX_STATICS_LEN: i32 = std::mem::offset_of!(NativeCtx, statics_len) as i32;

/// Byte offset of [`NativeCtx::ret_hi`].
pub const NATIVE_CTX_RET_HI: i32 = std::mem::offset_of!(NativeCtx, ret_hi) as i32;

/// Byte offset of [`NativeCtx::bail`].
pub const NATIVE_CTX_BAIL: i32 = 0;

/// What wasm code compiled for this runtime reads at fixed places, as this
/// build lays them out: the version of the layout, then the [`NativeCtx`]
/// offsets of `bail`, `ret_hi`, `gc_due`, `statics` and `statics_len`,
/// then what inline count updates read: the context's `heap`, the heap's
/// span `[lo, hi)` and an object header's count; the heap's unit enums;
/// a header's flags; what inline allocation reads (the context's counts
/// and cursors, [`crate::memory::HeapCounts`] and
/// [`crate::memory::Bump`] offsets); what compiled parking reads (the
/// context's `park`, `parked`, `resume`, `resume_word`, `resume_how`,
/// `gen_homes` and `gen_mask`); the context's `calls`; what in-place map
/// ops read (the context's `hash_seed`, a header's kind byte, a string's
/// kind, a string's hash word and its `HASH_SET` bit); the length of
/// [`COIL_WASM_DIRECT`]; then [`WASM32_LAYOUT`].
/// `coil package --target wasm32-wasip1` reads it from the runner, so
/// the offsets are the wasm32 build's, not the packaging host's
/// (`docs/internals/wasm.md`, "Compiled code").
pub const WASM_ABI: [u32; WASM_ABI_HEAD + WASM_LAYOUT_LEN] = {
    let head = [
        WASM_ABI_VERSION,
        NATIVE_CTX_BAIL as u32,
        NATIVE_CTX_RET_HI as u32,
        NATIVE_CTX_GC_DUE as u32,
        NATIVE_CTX_STATICS as u32,
        std::mem::offset_of!(NativeCtx, statics_len) as u32,
        NATIVE_CTX_HEAP as u32,
        crate::HEAP_SLAB_LO_OFFSET as u32,
        crate::HEAP_SLAB_HI_OFFSET as u32,
        crate::HEADER_COUNT_OFFSET as u32,
        crate::HEAP_UNIT_ENUMS_OFFSET as u32,
        crate::HEADER_FLAGS_OFFSET as u32,
        NATIVE_CTX_ALLOC_COUNTS as u32,
        NATIVE_CTX_ALLOC_BUMPS as u32,
        COUNTS_INLINE_GATE as u32,
        COUNTS_FIN_WORDS as u32,
        COUNTS_FIN_LEN as u32,
        COUNTS_ALLOC_BYTES as u32,
        COUNTS_LIVE_COUNT as u32,
        BUMP_NEXT as u32,
        BUMP_END as u32,
        BUMP_FREE as u32,
        BUMP_FREE_LINK as u32,
        BUMP_BYTES as u32,
        std::mem::offset_of!(NativeCtx, park) as u32,
        std::mem::offset_of!(NativeCtx, parked) as u32,
        std::mem::offset_of!(NativeCtx, resume) as u32,
        std::mem::offset_of!(NativeCtx, resume_word) as u32,
        std::mem::offset_of!(NativeCtx, resume_how) as u32,
        std::mem::offset_of!(NativeCtx, gen_homes) as u32,
        std::mem::offset_of!(NativeCtx, gen_mask) as u32,
        NATIVE_CTX_CALLS as u32,
        NATIVE_CTX_HASH_SEED as u32,
        crate::HEADER_KIND_OFFSET as u32,
        crate::KIND_STRING as u32,
        crate::memory::STRING_HASH_OFFSET,
        crate::memory::STRING_HASH_SET_BIT,
        WASM_DIRECT_LEN as u32,
    ];
    let mut out = [0; WASM_ABI_HEAD + WASM_LAYOUT_LEN];
    let mut i = 0;
    while i < head.len() {
        out[i] = head[i];
        i += 1;
    }
    while i < out.len() {
        out[i] = WASM32_LAYOUT[i - head.len()];
        i += 1;
    }
    out
};

/// What wasm code reads in place of the runtime's objects, probed from
/// real objects as native code's offsets are ([`array_slots`],
/// [`product_slots`]): an array's kind byte and kind, its storage's
/// discriminant byte and word storage's, that `RawBuf`'s pointer, length and
/// capacity, its `may_hold_refs` byte; a product's kind byte, an
/// instance's and an enum's kind, an enum's tag, the storage's
/// discriminant byte, inline storage's discriminant, length byte and
/// slots, spilled storage's discriminant, pointer and length.
#[must_use]
pub fn wasm_layout() -> [u32; WASM_LAYOUT_LEN] {
    let a = array_slots();
    let p = product_slots();
    [
        a.kind_at,
        u32::from(a.kind),
        a.data_at,
        u32::from(a.words_tag),
        a.ptr_at,
        a.len_at,
        a.cap_at,
        a.refs_at,
        p.kind_at,
        u32::from(p.kind),
        u32::from(p.enum_kind),
        p.enum_tag_at,
        p.storage_at,
        u32::from(p.inline_tag),
        p.inline_len_at,
        p.inline_slots_at,
        u32::from(p.spill_tag),
        p.spill_ptr_at,
        p.spill_len_at,
    ]
}

/// Words of [`WASM_ABI`] before [`WASM32_LAYOUT`].
pub const WASM_ABI_HEAD: usize = 38;

/// Words of [`wasm_layout`].
pub const WASM_LAYOUT_LEN: usize = 19;

/// [`wasm_layout`] as the wasm32 runtime probes it. Compiled wasm code is
/// built against these (they are in [`WASM_ABI`], which packaging reads
/// from the runner); the runner checks them against its own probe before
/// it runs compiled code, and names the probed values when they differ:
/// a change to an array's or a product's layout updates them.
pub const WASM32_LAYOUT: [u32; WASM_LAYOUT_LEN] = [
    0, 6, 8, 0, 12, 20, 16, 38, 0, 2, 3, 8, 16, 0, 17, 24, 1, 20, 24,
];

/// [`WASM_ABI`]'s first word: bumped when compiled wasm code and the
/// runtime stop agreeing on anything it does not list.
pub const WASM_ABI_VERSION: u32 = 4;

/// Image words [`coil_native_inline_image`] writes at most.
pub const WASM_IMAGE_WORDS: usize = 8;

/// What compiled wasm code's inline allocation of one shape copies, as
/// this runtime lays it out ([`inline_object`]): writes its nursery class,
/// slot bytes, accounted bytes, first payload word and image (at most
/// [`WASM_IMAGE_WORDS`] words) to `out` and returns `1`, or `0` when the
/// shape is not allocated inline. Compiled code asks once per allocation
/// site and keeps the answer: packaging cannot probe the wasm32 layout.
/// `instance` says whether `id` is a class's type id (`n` its field
/// count) or an enum's tag (`n` its payload words).
///
/// # Safety
/// `out` has room for `4 + WASM_IMAGE_WORDS` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_inline_image(
    instance: u64,
    id: u64,
    kinds: u64,
    n: u64,
    out: *mut u64,
) -> u64 {
    let (Ok(id), Ok(n)) = (u32::try_from(id), u8::try_from(n)) else {
        return 0;
    };
    let kinds = kinds as common::PackedKinds;
    let shape = if instance != 0 {
        InlineShape::Instance {
            type_id: id,
            kinds,
            n,
        }
    } else {
        InlineShape::Enum { tag: id, kinds, n }
    };
    let Some(obj) = inline_object(shape) else {
        return 0;
    };
    // A wide instance's image names its own slot, which wasm code does
    // not write: the helper allocates it.
    if obj.image.len() > WASM_IMAGE_WORDS
        || obj.slot as usize != obj.image.len() * 8
        || obj.self_ptr.is_some()
    {
        return 0;
    }
    let head = [
        u64::from(obj.class),
        u64::from(obj.slot),
        u64::from(obj.size),
        u64::from(obj.words_at),
    ];
    // SAFETY: the caller's.
    unsafe {
        for (i, w) in head.iter().chain(obj.image.iter()).enumerate() {
            out.add(i).write(*w);
        }
    }
    1
}

/// A host native compiled wasm code may call straight, as the runner
/// registers it: its name and its function (a table index in wasm32's
/// data, which packaging reads from the runner).
#[repr(C)]
pub struct WasmDirect {
    pub name: *const u8,
    pub name_len: usize,
    pub func: crate::HostValueFn,
}

// SAFETY: the name is a `'static` string's bytes.
unsafe impl Sync for WasmDirect {}

/// The wirings [`COIL_WASM_DIRECT`] lists: the plain natives whose result
/// is a number (`common::host_returns_number`), which compiled wasm code
/// may call without `coil_native_host` (`docs/internals/wasm.md`, "Host
/// natives"). Packaging takes only those the shared tables say are plain.
const WASM_DIRECT_WIRINGS: &[&[(&str, usize, crate::HostValueFn)]] = &[
    crate::map_table::MAP_TABLE_WIRING,
    crate::key_index::KEY_INDEX_WIRING,
    crate::hash_seed::HASH_COMBINE_WIRING,
];

const WASM_DIRECT_LEN: usize = {
    let mut n = 0;
    let mut i = 0;
    while i < WASM_DIRECT_WIRINGS.len() {
        n += WASM_DIRECT_WIRINGS[i].len();
        i += 1;
    }
    n
};

/// Every native of [`WASM_DIRECT_WIRINGS`], at the address this export
/// names in the wasm runtime's data.
#[cfg_attr(target_family = "wasm", unsafe(no_mangle))]
pub static COIL_WASM_DIRECT: [WasmDirect; WASM_DIRECT_LEN] = {
    let mut out = [const {
        WasmDirect {
            name: std::ptr::null(),
            name_len: 0,
            func: crate::map_table::host_map_word_mode,
        }
    }; WASM_DIRECT_LEN];
    let (mut i, mut k) = (0, 0);
    while i < WASM_DIRECT_WIRINGS.len() {
        let w = WASM_DIRECT_WIRINGS[i];
        let mut j = 0;
        while j < w.len() {
            out[k] = WasmDirect {
                name: w[j].0.as_ptr(),
                name_len: w[j].0.len(),
                func: w[j].2,
            };
            k += 1;
            j += 1;
        }
        i += 1;
    }
    out
};

/// [`WASM_ABI`] in the wasm runtime's data, at the address this export
/// names.
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub static COIL_WASM_ABI: [u32; WASM_ABI.len()] = WASM_ABI;
/// Byte offset of [`NativeCtx::stack_limit`].
pub const NATIVE_CTX_STACK_LIMIT: i32 = 8;

impl NativeCtx {
    /// A context for one call from the runtime.
    pub fn new(stack_limit: u64) -> Self {
        Self {
            bail: 0,
            stack_limit,
            heap: std::ptr::null_mut(),
            allocs: 0,
            ret_hi: 0,
            strings: std::ptr::null(),
            string_cache: std::ptr::null_mut(),
            strings_len: 0,
            has_finalizers: 0,
            statics: std::ptr::null_mut(),
            statics_len: 0,
            trap: 0,
            trace: std::ptr::null_mut(),
            message: std::ptr::null_mut(),
            machine: std::ptr::null_mut(),
            host: NativeHost::NONE,
            host_calls: 0,
            gc_due: 0,
            gc_epoch: 0,
            pads: std::ptr::null_mut(),
            calls: 0,
            alloc_counts: std::ptr::null_mut(),
            alloc_bumps: std::ptr::null_mut(),
            entry_data: 0,
            fuel: std::ptr::null_mut(),
            natives: std::ptr::null(),
            probes: std::ptr::null_mut(),
            park: 0,
            park_word: 0,
            park_kind: 0,
            parked: std::ptr::null_mut(),
            park_free: None,
            resume: std::ptr::null_mut(),
            resume_word: 0,
            resume_how: 0,
            code: std::ptr::null(),
            gen_homes: 0,
            gen_mask: 0,
            fast: std::ptr::null(),
            fast_len: 0,
            fn_cache: [[0; 2]; FN_CACHE_SLOTS],
            hash_seed: crate::hash_seed::seed(),
        }
    }

    /// As [`Self::new`], with `heap` for the helpers that allocate.
    ///
    /// # Safety
    /// `heap` is null or the live heap the call runs on.
    pub(crate) unsafe fn with_heap(stack_limit: u64, heap: *mut crate::memory::Heap) -> Self {
        // SAFETY: the caller's.
        let (alloc_counts, alloc_bumps) = if heap.is_null() {
            (std::ptr::null_mut(), std::ptr::null_mut())
        } else {
            unsafe { (*heap).inline_alloc_ptrs() }
        };
        Self {
            heap,
            alloc_counts,
            alloc_bumps,
            ..Self::new(stack_limit)
        }
    }
}

/// How much stack a call may use when the stack's real end is not known.
pub const NATIVE_STACK_BUDGET: u64 = 256 * 1024;

/// Stack native code leaves unused at the stack's real end.
pub const NATIVE_STACK_GUARD: u64 = 128 * 1024;

/// Entry of a native function: `args` holds `arity` words, the result
/// is one word. Sets `ctx.bail` instead of returning a result when it
/// panics.
pub type NativeEntryFn = unsafe extern "C" fn(ctx: *mut NativeCtx, args: *const u64) -> u64;

/// The program's strategy's `alloc` as a function the runtime calls
/// (`docs/internals/memory-in-coil.md`, step 7b): `(ctx, class, slot) ->
/// addr`, `0` to allocate another way; it counts the object live, not its
/// bytes, and leaves a type's `drop` to the caller. `ctx` points at a
/// context of [`NativeCtx`]'s layout whose heap, counters and cursors are
/// the allocating heap's ([`crate::memory::Heap::set_strategy`]).
pub type StrategyAllocFn = unsafe extern "C" fn(ctx: *mut u64, class: i64, slot: i64) -> i64;

/// The pc of the pseudo entry that carries [`StrategyAllocFn`] through the
/// code's entry tables (JIT, code image and AOT alike): no body has it, and
/// [`NativeCode::new`] takes it out of the entries.
pub const STRATEGY_ALLOC_PC: u32 = u32::MAX;

/// The pc of the pseudo entry that carries the strategy's `refill`
/// (`mem_slab::refill`, `docs/internals/memory-in-coil.md` step 9a) as a
/// [`StrategyAllocFn`]: `(ctx, class, slot) -> addr`, the first slot of
/// the class's next spare nursery chunk, now its current one; `0` when no
/// spare chunk waits.
pub const STRATEGY_REFILL_PC: u32 = u32::MAX - 3;

/// Whether `pc` is a strategy entry's pseudo pc, not a body's.
pub fn is_strategy_pc(pc: u32) -> bool {
    STRATEGY_PCS.contains(&pc)
}

/// OS service for a restricted MIR stack hook, independent of any heap.
///
/// # Safety
/// Protect and unmap must name live pages from this stack provider.
#[cfg(not(target_family = "wasm"))]
pub unsafe fn stack_page(id: u16, [a, b, c]: [u64; 3]) -> u64 {
    // SAFETY: the caller supplies the same arguments as a compiled stack hook.
    unsafe { crate::os_pages::stack_pages(id.into(), a, b, c) }
}

/// Interpreter entry for one built-in operation. The body belongs to
/// the program kept by NativeCode. Running it must not enter the driver.
pub type InterpretHook = unsafe fn(usize, *const u64, u64, u64) -> u64;

pub(crate) type NativeSlabFn = unsafe extern "C" fn(*const u64, u64, u64) -> u64;

#[derive(Clone, Copy, Debug)]
pub(crate) enum SlabFn {
    Native(NativeSlabFn),
    Interpreted(InterpretHook, usize),
}

impl SlabFn {
    #[inline]
    pub(crate) unsafe fn call(self, ctx: *const u64, a: u64, b: u64) -> u64 {
        // SAFETY: the owner keeps the program and the operation's context alive.
        unsafe {
            match self {
                Self::Native(run) => run(ctx, a, b),
                Self::Interpreted(run, body) => run(body, ctx, a, b),
            }
        }
    }
}

#[path = "bootstrap.rs"]
pub mod bootstrap;

macro_rules! strategy_table {
    ($($name:ident),*) => {
        /// Runtime entries compiled from Coil. An absent entry uses the
        /// corresponding fallback for engines without native code.
        #[derive(Clone, Copy, Debug, Default)]
        pub struct StrategyTable {
            pub(crate) alloc: Option<SlabFn>,
            pub(crate) refill: Option<SlabFn>,
            $(pub(crate) $name: Option<SlabFn>,)*
        }

        impl StrategyTable {
            fn interpreted(run: InterpretHook, body: impl Fn(&str) -> Option<usize>) -> Self {
                let hook = |name| body(name).map(|p| SlabFn::Interpreted(run, p));
                Self {
                    alloc: hook("mem_rc::alloc").or_else(|| hook("mem_arena::alloc")).or_else(|| hook("mem_gc::alloc")),
                    refill: hook("mem_slab::refill"),
                    $($name: hook(concat!("mem_slab::", stringify!($name))),)*
                }
            }

            fn extract(entries: &mut Vec<NativeEntry>) -> (Self, Option<NativeEntryFn>, Option<NativeEntryFn>) {
                let [alloc, stack, free_stack, refill, $($name),*] = STRATEGY_PCS.map(|pc| {
                    entries.iter().position(|e| e.pc == pc).map(|k| entries.swap_remove(k).entry)
                });
                // SAFETY: define_strategy_entries emits these C ABIs in
                // the same order. Remove them before indexing by pc.
                let to_slab = |f| unsafe { SlabFn::Native(std::mem::transmute::<NativeEntryFn, NativeSlabFn>(f)) };
                let table = Self {
                    alloc: alloc.map(to_slab),
                    refill: refill.map(to_slab),
                    $($name: $name.map(to_slab),)*
                };
                (table, stack, free_stack)
            }
        }
    };
}
common::slab_entries!(strategy_table);

/// Reserved entries in order: alloc, stack, free_stack, then SLAB_HOOKS.
pub const STRATEGY_PCS: [u32; 3 + common::SLAB_HOOKS.len()] = {
    let mut pcs = [0; 3 + common::SLAB_HOOKS.len()];
    let mut i = 0;
    while i < pcs.len() {
        pcs[i] = u32::MAX - i as u32;
        i += 1;
    }
    assert!(pcs[0] == STRATEGY_ALLOC_PC && pcs[3] == STRATEGY_REFILL_PC);
    pcs
};

/// The strategy context is a word array. Native targets mirror
/// NativeCtx. Two adjacent wasm32 pointers would otherwise alias.
pub const STRATEGY_COUNTS: usize = NATIVE_CTX_ALLOC_COUNTS as usize / 8;
pub const STRATEGY_BUMPS: usize = if cfg!(target_pointer_width = "32") {
    STRATEGY_COUNTS + 1
} else {
    NATIVE_CTX_ALLOC_BUMPS as usize / 8
};

/// Words of a strategy call's context ([`StrategyAllocFn`]).
pub const STRATEGY_CTX_WORDS: usize = std::mem::size_of::<NativeCtx>().div_ceil(8);

/// One compiled function.
#[derive(Clone, Copy, Debug)]
pub struct NativeEntry {
    /// Entry id of the function's entry (its `CALL` target).
    pub pc: u32,
    pub arity: u16,
    /// It may run interpreted code (a runtime call, a function value, a `drop`), so a
    /// task switch could come while its frames are live: with a scheduler
    /// that can switch, the call runs on the task's own fiber stack
    /// (`driver.rs`).
    pub suspends: bool,
    /// The leading parameters the body reads: a `CALL` of at least this
    /// many words (and at most `arity`) enters it, the rest passed as `0`.
    pub reads: u16,
    /// Result words: `1`, or `2` for a two-slot return (`lo`, then `hi`
    /// in [`NativeCtx::ret_hi`]), in that order.
    pub ret_words: u8,
    /// A generator's body: only a resume enters it, on a fiber of its own
    /// (`gen_fiber.rs`), never a `CALL`.
    pub generator: bool,
    /// It has `defer`s (a cleanup pad): a generator's close resumes its
    /// fiber to unwind them (`gen_fiber.rs`).
    pub cleanup: bool,
    pub entry: NativeEntryFn,
    /// Copied to [`NativeCtx::entry_data`] for the call (`0` for machine
    /// code, whose `entry` is the body).
    pub data: usize,
    /// One past the entry id of the body's two-word twin
    /// (`MirFunc::pair_twin`), `0` for none: a `CallIndirect` of a
    /// two-word result enters it ([`coil_native_fn_entry`]).
    pub twin: u32,
}

/// A [`NativeEntry`] as an AOT object's `coil_aot_entries` table lays it
/// out (`coil_native::aot` writes it, [`install_aot`] reads it).
#[repr(C)]
pub struct AotEntry {
    pub pc: u32,
    pub arity: u16,
    pub reads: u16,
    pub ret_words: u8,
    /// `1` when it may run interpreted code ([`NativeEntry::suspends`]).
    pub suspends: u8,
    /// `1` for a generator's body ([`NativeEntry::generator`]).
    pub generator: u8,
    /// `1` when it has `defer`s ([`NativeEntry::cleanup`]).
    pub cleanup: u8,
    /// [`NativeEntry::twin`].
    pub twin: u32,
    pub entry: NativeEntryFn,
}

/// Install the code an AOT object linked into this executable defines,
/// for the next run: `n` entries and `n_sites` sites, each five words
/// (`body_id`, then the location's file, start and end byte and inline
/// scope).
/// `complete`: the object compiled every body of the program. `layout`:
/// the [`layout_fingerprint`] of the compiler that made the object; an
/// object made against other object layouts is refused (`Err`), since its
/// inline allocation would write them wrong.
///
/// # Safety
///
/// The tables are the linked object's, as `coil_native::aot` wrote them.
pub unsafe fn install_aot(
    entries: *const AotEntry,
    n: usize,
    sites: *const u32,
    n_sites: usize,
    complete: bool,
    layout: u64,
) -> Result<(), String> {
    if layout != layout_fingerprint() {
        return Err("this executable's native code was compiled against another build of the runtime (object layouts differ); package it again".to_string());
    }
    // SAFETY: the object defines `n` entries and `5 * n_sites` words.
    let entries = unsafe { std::slice::from_raw_parts(entries, n) };
    let words = unsafe { std::slice::from_raw_parts(sites, n_sites * 5) };
    let entries = entries
        .iter()
        .map(|e| NativeEntry {
            pc: e.pc,
            arity: e.arity,
            suspends: e.suspends != 0,
            reads: e.reads,
            ret_words: e.ret_words,
            generator: e.generator != 0,
            cleanup: e.cleanup != 0,
            entry: e.entry,
            data: 0,
            twin: e.twin,
        })
        .collect();
    let sites = words
        .as_chunks::<5>()
        .0
        .iter()
        .map(|w| NativeSite {
            body_id: w[0],
            loc: common::DebugLoc {
                file: w[1],
                start_byte: w[2],
                end_byte: w[3],
                scope: w[4],
            },
        })
        .collect();
    install_for_next_run(entries, sites, complete);
    Ok(())
}

/// An op native code may panic at: the function it is in (by entry id)
/// and the op's source location. A native panic's trace names one per
/// native frame, which the runtime prints as it prints its own frames.
#[derive(Clone, Copy, Debug)]
pub struct NativeSite {
    pub body_id: u32,
    pub loc: common::DebugLoc,
}

/// The compiled functions of one program, indexed by entry id. Shared
/// (`Arc`) by every machine that runs the program.
#[derive(Default)]
pub struct NativeCode {
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    synchronous_drops: Vec<(NativeEntry, Vec<u32>, Option<u32>)>,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) synchronous_birth: bool,
    /// `by_pc[pc]` is `index + 1` into `entries`, or `0`.
    by_pc: Vec<u32>,
    /// By pc: the entry of a body a function value with nothing captured
    /// enters as [`coil_native_fn_entry`] does, with its arity in the top
    /// byte (native code takes it when a call passes exactly that many
    /// words); `0` for a pc that needs the helper (no body, a generator,
    /// engine data, more than [`FN_ENTRY_WORDS`] words).
    fast: Vec<u64>,
    entries: Vec<NativeEntry>,
    sites: Vec<NativeSite>,
    /// Every body of the program compiled: the driver can run all of it.
    complete: bool,
    /// Only an all-MIR dispatcher can publish every parked generator.
    pub(crate) mir_parks: bool,
    /// What [`NativeEntry::data`] points into, kept for as long as the code.
    keep: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    /// The program's strategy's entries (the [`STRATEGY_ALLOC_PC`] and
    /// [`STRATEGY_REFILL_PC`] entries).
    strategy: StrategyTable,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) stack_hooks: Option<crate::stacks::StackHooks>,
}

impl NativeCode {
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    /// # Safety
    /// The loader must verify each entry against the retained program, including
    /// its compiled slot, all direct callees and the complete list of static
    /// slots. The last field is the greatest direct integer receiver
    /// slot read, or None without reads. No body may park, reenter user
    /// code, write fields or follow managed edges.
    pub unsafe fn with_synchronous_drops(
        mut self,
        drops: Vec<(NativeEntry, Vec<u32>, Option<u32>)>,
        drop_bodies: usize,
    ) -> Self {
        // A partial offer must not change the allocation protocol of
        // separately unproved drops. This flag never authorizes a call.
        self.synchronous_birth = !drops.is_empty() && drops.len() == drop_bodies;
        self.synchronous_drops = drops;
        self
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn reads_drop_fields(&self) -> bool {
        self.synchronous_drops
            .iter()
            .any(|(_, _, last)| last.is_some())
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn synchronous_drop(&self, pc: u32, len: usize, fields: usize) -> bool {
        let Some(e) = self.entry_ref(pc as usize) else {
            return false;
        };
        self.synchronous_drops.iter().any(|(b, slots, last)| {
            last.is_none_or(|slot| (slot as usize) < fields)
                && b.pc == pc
                && e.pc == pc
                && b.data == e.data
                && e.data != 0
                && std::ptr::fn_addr_eq(b.entry, e.entry)
                && e.arity == 1
                && e.ret_words == 1
                && !e.cleanup
                && !e.generator
                && crate::collect::STATIC_KINDS.with_borrow(|kinds| {
                    slots.iter().all(|&slot| {
                        (slot as usize) < len
                            && kinds.get(slot as usize) == Some(&common::WORD_SCALAR)
                    })
                })
        })
    }

    /// The interpreter installs this only when no body has an alternate
    /// compiled implementation. Reserved strategy entries were extracted.
    ///
    /// # Safety
    /// Each entry must register its active buffers and publish the whole
    /// activation or leave the parked state unregistered to inhibit tracing.
    pub unsafe fn with_mir_parks(mut self, entry: NativeEntryFn) -> Self {
        self.mir_parks = self.complete
            && !self.entries.is_empty()
            && self
                .entries
                .iter()
                .all(|e| e.data != 0 && std::ptr::fn_addr_eq(e.entry, entry));
        self
    }

    /// `sites` are the panic sites the code names.
    pub fn new(mut entries: Vec<NativeEntry>, sites: Vec<NativeSite>) -> Self {
        let (strategy, stack, free) = StrategyTable::extract(&mut entries);
        #[cfg(not(target_family = "wasm"))]
        let stack_hooks = stack.zip(free).map(|(stack, free)| unsafe {
            use crate::stacks::{StackFn, StackHook};
            let hook = |f| StackHook::Native(std::mem::transmute::<NativeEntryFn, StackFn>(f));
            (hook(stack), hook(free))
        });
        #[cfg(target_family = "wasm")]
        let _ = (stack, free);
        let code_len = entries.iter().map(|e| e.pc as usize + 1).max().unwrap_or(0);
        let mut by_pc = vec![0u32; code_len];
        let mut kept = Vec::with_capacity(entries.len());
        for e in entries {
            if let Some(slot) = by_pc.get_mut(e.pc as usize) {
                kept.push(e);
                *slot = kept.len() as u32;
            }
        }
        let mut fast = vec![0u64; code_len];
        for e in &kept {
            let word = e.entry as usize as u64;
            if !e.generator
                && e.data == 0
                && e.reads <= e.arity
                && usize::from(e.arity) <= FN_ENTRY_WORDS
                && word >> FAST_ARITY_SHIFT == 0
            {
                fast[e.pc as usize] = word | (u64::from(e.arity) << FAST_ARITY_SHIFT);
            }
        }
        Self {
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            synchronous_drops: Vec::new(),
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            synchronous_birth: false,
            by_pc,
            fast,
            entries: kept,
            sites,
            complete: true,
            mir_parks: false,
            keep: None,
            strategy,
            #[cfg(not(target_family = "wasm"))]
            stack_hooks,
        }
    }

    /// Install the embedded strategy's MIR operations on an interpreter-only program.
    ///
    /// # Safety
    /// The resolver must return only the named, compiler-owned hook bodies,
    /// each valid for calls to `run` for the lifetime of this program.
    pub unsafe fn with_interpreted_strategy(
        mut self,
        run: InterpretHook,
        body: impl Fn(&str) -> Option<usize>,
    ) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            let hook = |name| body(name).map(|p| crate::stacks::StackHook::Interpreted(run, p));
            self.stack_hooks = hook("mem_rc::stack").zip(hook("mem_rc::free_stack"));
        }
        self.strategy = StrategyTable::interpreted(run, body);
        self
    }

    /// The program's strategy's entries, for the runtime's allocations.
    pub fn strategy(&self) -> StrategyTable {
        self.strategy
    }

    /// The code, keeping `owner` alive with it: an engine's entries point
    /// into it ([`NativeEntry::data`]).
    pub fn with_keep(mut self, owner: std::sync::Arc<dyn std::any::Any + Send + Sync>) -> Self {
        self.keep = Some(owner);
        self
    }

    /// The code, marked as covering every body of the program or not
    /// (some refused): only complete code runs on the driver.
    pub fn with_complete(mut self, complete: bool) -> Self {
        self.complete = complete;
        self
    }

    /// Every body of the program compiled.
    pub(crate) fn is_complete(&self) -> bool {
        self.complete
    }

    /// The program's length, where the host-call stubs start.
    pub(crate) fn code_len(&self) -> usize {
        self.by_pc.len()
    }

    pub(crate) fn site(&self, i: u32) -> Option<NativeSite> {
        self.sites.get(i as usize).copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// [`Self::lookup`] without copying the entry.
    #[inline]
    pub(crate) fn entry_ref(&self, pc: usize) -> Option<&NativeEntry> {
        let i = *self.by_pc.get(pc)?;
        self.entries.get((i as usize).checked_sub(1)?)
    }

    #[inline]
    pub(crate) fn lookup(&self, pc: usize) -> Option<NativeEntry> {
        let i = *self.by_pc.get(pc)?;
        if i == 0 {
            return None;
        }
        Some(self.entries[i as usize - 1])
    }
}

/// One machine's view of the native code: the shared code plus its own
/// counters and bail state.
pub(crate) struct NativeTable {
    pub(crate) code: std::sync::Arc<NativeCode>,
    /// Calls that ran natively (`COIL_NATIVE_STATS=1`).
    pub(crate) hits: u64,
}

impl NativeTable {
    pub(crate) fn new(code: std::sync::Arc<NativeCode>) -> Self {
        Self { code, hits: 0 }
    }

    #[inline]
    pub(crate) fn lookup(&self, pc: usize) -> Option<NativeEntry> {
        self.code.lookup(pc)
    }
}

/// What a native call gave back: its result words and whether it
/// allocated (the runtime then checks for a collection).
pub(crate) struct NativeResult {
    pub(crate) lo: u64,
    pub(crate) hi: Option<u64>,
    pub(crate) allocated: bool,
}

/// A panic native code raised: the [`TRAP_OVERFLOW`]
/// style code and the native frames' sites, innermost first.
pub(crate) struct NativePanic {
    pub(crate) code: u64,
    pub(crate) trace: Vec<u32>,
    /// The text of a [`TRAP_MESSAGE`] panic.
    pub(crate) message: String,
    /// The unwound frames' cleanup pads, innermost first.
    pub(crate) pads: Vec<NativePad>,
}

impl NativePanic {
    /// The runtime's message for the same trap.
    pub(crate) fn message(&self) -> &str {
        match self.code {
            TRAP_MESSAGE | TRAP_EXPLICIT => &self.message,
            TRAP_OVERFLOW => common::int_arith::IntTrap::Overflow.message(),
            TRAP_DIV_ZERO => common::int_arith::IntTrap::DivByZero.message(),
            TRAP_NEGATIVE_EXPONENT => common::int_arith::IntTrap::NegativeExponent.message(),
            TRAP_SHIFT => common::int_arith::IntTrap::ShiftOutOfRange.message(),
            TRAP_OUT_OF_BOUNDS => "index out of bounds",
            TRAP_STACK => crate::stacks::STACK_OVERFLOW,
            _ => "native code reached an operation it does not model",
        }
    }
}

/// How a native call ended.
pub(crate) enum NativeOutcome {
    Done(NativeResult),
    Panicked(NativePanic),
    /// It parked ([`parks`]): the word it yielded, if any.
    Parked(ParkedCall, u64),
}

/// The [`NativeCtx::stack_limit`] of a call at `sp`: near the real end of
/// the stack it is on, when that is known. Not the lower of that and the
/// budget: near the end, `sp` less the budget is past it, and each nested
/// entry would then get a limit it can never reach.
fn stack_limit_at(sp: u64) -> u64 {
    if let Some(limit) = crate::stacks::fiber_stack_limit() {
        limit as u64
    } else if let Some(left) = stacker::remaining_stack() {
        sp.saturating_sub((left as u64).saturating_sub(NATIVE_STACK_GUARD))
    } else {
        sp.saturating_sub(NATIVE_STACK_BUDGET)
    }
}

/// Whether generators and tasks park their calls on the heap instead of
/// running on fibers: where there are none (wasm), and for a run of the
/// interpreter under `COIL_NO_FIBERS`, which tests that path natively.
pub fn parks() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(target_family = "wasm") || *ON.get_or_init(|| std::env::var_os("COIL_NO_FIBERS").is_some())
}

/// [`NativeCtx::park`]: the call yielded.
pub const PARK_YIELD: u64 = 1;
/// The call's task waits, at this op.
pub const PARK_WAIT: u64 = 2;
/// The call's task waits, in a generator this op resumed: the op runs again
/// on the wake, and the wake goes on down to the wait.
pub const PARK_BELOW: u64 = 3;

/// [`ParkedCall::resume`]: the op it parked at gets this word.
pub const RESUME_VALUE: u64 = 1;
/// Run the op it parked at again.
pub const RESUME_RETRY: u64 = 2;
/// Unwind from it: a generator closed.
pub const RESUME_CLOSE: u64 = 3;
/// Unwind from it: a task cancelled.
pub const RESUME_CANCEL: u64 = 4;
/// Resume a parked yield without an explicit reply.
pub(crate) const RESUME_MISSING: u64 = 5;

/// A call that stopped at a yield or a wait with its frames on the heap, for
/// an engine that keeps them there (the interpreter): what a fiber is where
/// the stack can be switched.
pub(crate) struct ParkedCall {
    #[cfg(not(target_family = "wasm"))]
    // YieldHomes moves to the coroutine. Keep only its identity for
    // comparison, never a second view from which to read the frame.
    yield_receipt: Option<(std::num::NonZeroUsize, (u64, u64))>,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    generation: u64,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    roots: Option<Box<crate::conservative::wasi::YieldRoots>>,
    entry: NativeEntry,
    /// Why it parked (`PARK_*`).
    pub(crate) kind: u64,
    pub(crate) homes: YieldHomes,
    state: *mut std::ffi::c_void,
    free: unsafe fn(*mut std::ffi::c_void),
}

impl GenFiber {
    /// The side of a generator whose call parked.
    pub(crate) fn parked(call: ParkedCall) -> Self {
        let cleanup = call.cleanup();
        Self {
            #[cfg(not(target_family = "wasm"))]
            coro: None,
            stack_limit: 0,
            stack_base: 0,
            yielder: std::ptr::null(),
            call: Some(call),
            cleanup,
        }
    }
}

impl ParkedCall {
    // Compare the receipt taken at suspension, not a new lookup at census time.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn yielded_mir(
        &self,
        entry: &NativeEntry,
        view: (u64, u64),
    ) -> Option<(usize, std::num::NonZeroUsize)> {
        let (generation, published) = self.yield_receipt?;
        if self.kind != PARK_YIELD
            || self.entry.pc != entry.pc
            || self.entry.data != entry.data
            || !self.entry.generator
            || !self.entry.cleanup
            || view != published
            || view.0 == 0
            || (view.0 == GEN_FRAME_EMPTY && view.1 != 0)
        {
            return None;
        }
        Some((self.state as usize, generation))
    }

    pub(crate) fn trace_words(&self, out: &mut Vec<u64>) -> bool {
        self.kind == PARK_YIELD && crate::conservative::append_parked(self.state as usize, out)
    }

    pub(crate) fn mir_stop(
        &self,
        entry: &NativeEntry,
        kind: u64,
    ) -> Option<(usize, std::num::NonZeroUsize, u64)> {
        if self.kind != kind || self.entry.pc != entry.pc || self.entry.data != entry.data {
            return None;
        }
        let key = self.state as usize;
        let (generation, operand) = crate::conservative::stop_operand(key)?;
        Some((key, generation, operand))
    }

    pub(crate) fn wait_key(&self) -> Option<usize> {
        (self.kind == PARK_WAIT).then_some(self.state as usize)
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn park_id(&self, entry: &NativeEntry, kind: u64) -> Option<(u64, usize)> {
        (self.kind == kind
            && self.generation != 0
            && !self.state.is_null()
            && self.entry.pc == entry.pc
            && self.entry.data == entry.data)
            .then_some((self.generation, self.state as usize))
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn inventory(&self, operand: u64) -> Option<(usize, &[u64])> {
        let r = self.roots.as_ref()?;
        if r.identity() != (self.generation, self.state as usize) {
            return None;
        }
        r.inventory(self.kind, operand)
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn wait_arg(&self) -> Option<i64> {
        if self.kind != PARK_WAIT {
            return None;
        }
        self.roots.as_ref()?.wait_arg
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn yield_identity(&self) -> Option<(u64, usize)> {
        let id = (self.generation, self.state as usize);
        (self.kind == PARK_YIELD && self.roots.as_ref()?.identity() == id).then_some(id)
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn delegation(&self) -> Option<crate::conservative::yields::Delegation> {
        self.roots.as_ref()?.delegation
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn mixed_yield(&self) -> bool {
        self.roots.as_ref().is_some_and(|r| r.mixed_yield)
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn append_park(
        &self,
        entry: &NativeEntry,
        view: (u64, u64),
        wait_arg: Option<i64>,
        active: usize,
        set: &mut crate::conservative::yields::YieldSet,
        words: &mut Vec<u64>,
    ) -> Option<()> {
        let kind_matches = match wait_arg {
            Some(key) => self.wait_arg() == Some(key),
            None => self.kind == PARK_YIELD && self.entry.generator && view.0 != 0,
        };
        if !kind_matches || self.entry.pc != entry.pc || self.entry.data != entry.data {
            return None;
        }
        set.accept(
            active,
            (self.generation, self.state as usize),
            self.roots.as_ref().map(|r| r.identity()),
        )?;
        self.roots.as_ref()?.append(entry.data, view, words)
    }

    /// Only the outermost MIR condition wait can attest to a live set.
    pub(crate) fn certifies_wait(&self) -> bool {
        self.kind == PARK_WAIT && self.homes.base > GEN_FRAME_EMPTY && self.homes.mask != 0
    }

    pub(crate) fn visit_wait_roots(&self, mut visit: impl FnMut(u64)) {
        if !self.certifies_wait() {
            return;
        }
        let mut mask = self.homes.mask;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            // SAFETY: run_call accepted this parked state's mask. MIR
            // checked every named index against its stable home buffer.
            // Resume and drop consume the call before the buffer moves.
            visit(unsafe { *(self.homes.base as *const u64).add(i) });
        }
    }

    /// Whether its body has `defer`s, which a close must run.
    pub(crate) fn cleanup(&self) -> bool {
        self.entry.cleanup
    }

    /// Go on, in the way `how` says (`RESUME_*`) with `word`.
    pub(crate) fn resume(mut self, word: u64, how: u64, env: &NativeEnv) -> NativeOutcome {
        let entry = self.entry;
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        drop(self.roots.take());
        let state = std::mem::replace(&mut self.state, std::ptr::null_mut());
        run_call(
            &entry,
            &[],
            Some((state, word, how)),
            env,
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            matches!(self.kind, PARK_WAIT | PARK_BELOW),
        )
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn suspended_yield_requires_the_original_homes_and_live_publication() {
    use crate::conservative::{ParkedWords, append_publications, parked_generation};
    unsafe extern "C" fn body(_: *mut NativeCtx, _: *const u64) -> u64 {
        0
    }
    unsafe fn borrowed(_: *mut std::ffi::c_void) {}
    let entry = NativeEntry {
        pc: 4,
        arity: 0,
        reads: 0,
        suspends: true,
        ret_words: 1,
        generator: true,
        cleanup: true,
        entry: body,
        data: 12,
        twin: 0,
    };
    let regs = Box::new([71u64, 72]);
    let key = regs.as_ptr() as usize;
    let view = (key as u64, 1);
    let mut call = ParkedCall {
        entry,
        kind: PARK_YIELD,
        state: key as *mut _,
        free: borrowed,
        homes: YieldHomes::default(),
        yield_receipt: None,
    };
    assert!(call.yielded_mir(&entry, view).is_none());
    // SAFETY: the box is held immutably until both publications expire.
    let publish = || unsafe { ParkedWords::publish(key, &*regs, &[73], Some(74)) }.unwrap();
    let first = publish();
    call.yield_receipt = Some((parked_generation(key).unwrap(), view));
    assert!(call.yielded_mir(&entry, (view.0, 0)).is_none());
    assert!(
        call.yielded_mir(&NativeEntry { data: 13, ..entry }, view)
            .is_none()
    );
    let receipt = call.yielded_mir(&entry, view).unwrap();
    let mut out = Vec::new();
    assert!(!append_publications(&mut [receipt], &mut out, 3));
    assert!(append_publications(&mut [receipt], &mut out, 4));
    drop(first);
    assert!(!append_publications(&mut [receipt], &mut out, 4));
    let _next = publish();
    assert!(!append_publications(&mut [receipt], &mut out, 4));
    assert_eq!(out, [71, 72, 73, 74]);
}

impl Drop for ParkedCall {
    fn drop(&mut self) {
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        drop(self.roots.take());
        if !self.state.is_null() {
            // SAFETY: it never runs again.
            unsafe { (self.free)(self.state) };
        }
    }
}

/// Unwind from a parked generator's yield: it closed.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
pub unsafe fn raise_close(ctx: *mut NativeCtx) {
    let c = unsafe { &mut *ctx };
    c.trap = TRAP_CLOSE;
    c.bail = BAIL_PANIC;
}

/// Unwind from a parked task's wait: it was cancelled.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
pub unsafe fn raise_cancel(ctx: *mut NativeCtx) {
    let c = unsafe { &mut *ctx };
    c.trap = TRAP_PANICKED;
    c.bail = 1;
}

/// Run `entry` with `args`.
pub(crate) fn call(entry: &NativeEntry, args: &[u64], env: &NativeEnv) -> NativeOutcome {
    run_call(
        entry,
        args,
        None,
        env,
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        false,
    )
}

#[cfg(not(all(target_arch = "wasm32", target_os = "wasi")))]
pub(crate) use call as call_task;

/// The scheduler can park even a plain task body with no generator yield.
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
pub(crate) fn call_task(entry: &NativeEntry, args: &[u64], env: &NativeEnv) -> NativeOutcome {
    run_call(entry, args, None, env, true)
}

/// Run `entry` with `args`, or go on with parked state `(state, word, how)`.
#[inline(never)]
fn run_call(
    entry: &NativeEntry,
    args: &[u64],
    resume: Option<(*mut std::ffi::c_void, u64, u64)>,
    env: &NativeEnv,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))] task: bool,
) -> NativeOutcome {
    let marker = 0u8;
    let sp = std::ptr::addr_of!(marker) as u64;
    let mut ctx = unsafe { NativeCtx::with_heap(stack_limit_at(sp), env.heap) };
    ctx.machine = env.machine;
    ctx.host = env.host;
    ctx.fuel = env.fuel;
    ctx.natives = env.natives;
    ctx.probes = env.probes;
    ctx.strings = env.strings;
    ctx.string_cache = env.string_cache;
    ctx.strings_len = env.strings_len as u64;
    ctx.has_finalizers = u64::from(env.has_finalizers);
    ctx.statics = env.statics;
    ctx.statics_len = env.statics_len as u64;
    ctx.code = env.code;
    let mut trace = Vec::new();
    ctx.trace = &mut trace;
    let mut message = String::new();
    ctx.message = &mut message;
    let mut pads = Vec::new();
    ctx.pads = &mut pads;
    if let Some((state, word, how)) = resume {
        ctx.resume = state;
        ctx.resume_word = word;
        // A parked yield completes with the same pair as a fiber yield.
        ctx.ret_hi = u64::from(how == RESUME_MISSING);
        ctx.resume_how = if how == RESUME_MISSING {
            RESUME_VALUE
        } else {
            how
        };
    }
    ctx.entry_data = entry.data as u64;
    // SAFETY: the driver keeps the code for the whole run.
    if let Some(code) = unsafe { ctx.code.as_ref() }
        && !ctx.heap.is_null()
        && !ctx.machine.is_null()
        && ctx.entry_data == 0
    {
        ctx.fast = code.fast.as_ptr();
        ctx.fast_len = code.fast.len() as u64;
    }
    // A speculative job's call can be cancelled: its stack limit is
    // poisoned then (#2442). Listed until the call returns.
    let cancel = crate::thread::CallGuard::enter(&raw mut ctx.stack_limit);
    // SAFETY: the backend compiled `entry` for exactly `arity` argument
    // words, which `args` holds; `ctx` outlives the call.
    #[cfg(not(all(target_arch = "wasm32", target_os = "wasi")))]
    let out = unsafe { (entry.entry)(&mut ctx, args.as_ptr()) };
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    let (out, generation, roots) = {
        let ptr = &raw mut ctx;
        let invoke = || unsafe { (entry.entry)(ptr, args.as_ptr()) };
        if (entry.generator || task) && crate::conservative::on() {
            crate::conservative::wasi::receive(ptr, entry.data, invoke)
        } else {
            (invoke(), 0, None)
        }
    };
    drop(cancel);
    if !ctx.parked.is_null() {
        let Some(free) = ctx.park_free else {
            unreachable!("a parked call names its engine's hooks");
        };
        let mut homes = YieldHomes::take(&mut ctx);
        if ctx.park_kind == PARK_WAIT {
            if ctx.park_word != ctx.parked as u64 {
                homes = YieldHomes::default();
            }
            ctx.park_word = 0;
        }
        let call = ParkedCall {
            #[cfg(not(target_family = "wasm"))]
            yield_receipt: if ctx.park_kind == PARK_YIELD && crate::conservative::on() {
                crate::conservative::parked_generation(ctx.parked as usize)
                    .map(|g| (g, (homes.base, homes.mask)))
            } else {
                None
            },
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            generation,
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            roots,
            entry: *entry,
            kind: ctx.park_kind,
            state: ctx.parked,
            free,
            homes,
        };
        return NativeOutcome::Parked(call, ctx.park_word);
    }
    match ctx.bail {
        0 => {
            let hi = (entry.ret_words == 2).then_some(ctx.ret_hi);
            NativeOutcome::Done(NativeResult {
                lo: out,
                hi,
                allocated: ctx.allocs != 0 || ctx.host_calls != 0,
            })
        }
        // Any flag is a panic: its effects stay.
        _ => NativeOutcome::Panicked(NativePanic {
            code: ctx.trap,
            trace,
            message,
            pads,
        }),
    }
}

/// Where native code stops a call: called by every frame on the way out,
/// with the frame's `site` ([`NO_SITE`] for none) and the reason `code`.
/// The first frame raises a panic and every frame adds its site to the
/// trace.
///
/// # Safety
/// `ctx` is the call's live [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_unwind(ctx: *mut NativeCtx, code: u64, site: u64) {
    let ctx = unsafe { &mut *ctx };
    if ctx.bail != BAIL_PANIC {
        if code != TRAP_HELPER {
            ctx.trap = code;
        }
        ctx.bail = BAIL_PANIC;
    }
    if site != NO_SITE {
        // SAFETY: `call` set `trace` for the call.
        unsafe { (*ctx.trace).push(site as u32) };
    }
}

thread_local! {
    /// Per thread: a harness compiles and runs several programs at once.
    static PENDING: std::cell::RefCell<Option<Pending>> = const { std::cell::RefCell::new(None) };
}

/// Native code for the next run on this thread
/// (the program's main machine); the machines it spawns share it.
/// `complete`: every body of the program compiled.
pub fn install_for_next_run(entries: Vec<NativeEntry>, sites: Vec<NativeSite>, complete: bool) {
    PENDING.with(|p| *p.borrow_mut() = Some(Pending::Entries(entries, sites, complete)));
}

/// [`install_for_next_run`] with code already built for the program.
pub fn install_shared_for_next_run(code: std::sync::Arc<NativeCode>) {
    PENDING.with(|p| *p.borrow_mut() = Some(Pending::Shared(code)));
}

pub(crate) enum Pending {
    Entries(Vec<NativeEntry>, Vec<NativeSite>, bool),
    Shared(std::sync::Arc<NativeCode>),
}

impl Pending {
    pub(crate) fn into_code(self) -> std::sync::Arc<NativeCode> {
        match self {
            Self::Entries(entries, sites, complete) => {
                std::sync::Arc::new(NativeCode::new(entries, sites).with_complete(complete))
            }
            Self::Shared(code) => code,
        }
    }
}

/// `COIL_NATIVE_STATS`'s counts after a run with native code installed.
pub(crate) fn print_stats(table: &NativeTable) {
    eprintln!("native: {} calls ran natively", table.hits);
    let vector = VECTOR_OPS.load(std::sync::atomic::Ordering::Relaxed);
    if vector > 0 {
        eprintln!("native: {vector} vector ops ran natively");
    }
}

/// Whether the native code pending for the next run covers every body.
pub(crate) fn pending_is_complete() -> bool {
    PENDING.with(|p| match &*p.borrow() {
        Some(Pending::Entries(entries, _, complete)) => *complete && !entries.is_empty(),
        Some(Pending::Shared(code)) => code.is_complete() && !code.is_empty(),
        None => false,
    })
}

pub(crate) fn take_pending() -> Option<Pending> {
    PENDING.with(|p| p.borrow_mut().take())
}

// ---------------------------------------------------------------------------
// Heap reads for native code (heap tier).
//
// Native code calls these with heap words it was handed. It never
// re-enters the runtime and its helpers never collect (the Cow helpers below
// allocate, but the runtime collects only after the call returns), so every
// address it holds stays a live object at the same place. Each helper does what
// the matching runtime instruction does; where the runtime would panic, it sets the
// bail flag and returns 0.

/// The object at a heap word, as `trusted_object` reads it.
fn object(addr: u64) -> Option<crate::memory::Object> {
    if addr == 0 {
        return None;
    }
    // SAFETY: see above; a non-zero heap word names a live object.
    unsafe { crate::memory::Object::from_header(addr) }
}

/// `Index` / `IndexUnchecked` (both checked here: bounds are cheap next to
/// the call). Out of bounds or not an array or tuple: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_index(ctx: *mut NativeCtx, addr: u64, index: i64) -> u64 {
    let read = match object(addr) {
        Some(crate::memory::Object::Array(gc)) => gc.as_ref().read_indexed(index, false),
        Some(crate::memory::Object::Enum(gc)) if gc.as_ref().is_tuple() => {
            let elements = gc.as_ref().elements();
            usize::try_from(index)
                .ok()
                .and_then(|i| elements.get(i).copied())
        }
        _ => None,
    };
    match read {
        Some(v) => v.bits(),
        None => {
            // SAFETY: the caller passes its live context.
            unsafe {
                if object(addr).is_some_and(|o| {
                    matches!(o, crate::memory::Object::Array(_)) || o.as_tuple().is_some()
                }) {
                    (*ctx).trap = TRAP_OUT_OF_BOUNDS;
                }
                bail(ctx)
            }
        }
    }
}

/// `ArrayLen`.
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_len(addr: u64) -> u64 {
    (match object(addr) {
        Some(crate::memory::Object::Array(gc)) => gc.as_ref().len(),
        Some(crate::memory::Object::Enum(gc)) if gc.as_ref().is_tuple() => {
            gc.as_ref().elements().len()
        }
        Some(crate::memory::Object::String(gc)) => gc.as_ref().data.len(),
        Some(crate::memory::Object::Instance(gc)) => gc.as_ref().slot_len(),
        _ => 0,
    }) as u64
}

/// `ProductLoad`, and `MatchPayload` of a boxed enum: word `slot` of a
/// product object, an instance's field or an enum's payload word (a tuple's
/// item). Native code reads it in place ([`product_slots`]); this is the
/// interpreter's read. Anything else, or a slot past the object, is a
/// compiler bug: bail, which panics, as native code's read does.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_product_load(
    ctx: *mut NativeCtx,
    addr: u64,
    slot: u64,
) -> u64 {
    let slot = slot as usize;
    let word = match object(addr) {
        Some(crate::memory::Object::Enum(e)) => e.as_ref().payload.get(slot).copied(),
        Some(crate::memory::Object::Instance(gc)) => gc.as_ref().slot(slot),
        _ => None,
    };
    match word {
        Some(v) => v.bits(),
        // SAFETY: the caller passes its live context.
        None => unsafe { bail(ctx) },
    }
}

/// Set the bail flag; returns `0` for the helper's result.
///
/// # Safety
/// `ctx` is a live [`NativeCtx`].
unsafe fn bail(ctx: *mut NativeCtx) -> u64 {
    unsafe { (*ctx).bail = 1 };
    0
}

/// `StoreIndex` / `StoreIndexUnchecked`: store `value` at `index` and
/// return it. Out of bounds or not an array: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_store_index(
    ctx: *mut NativeCtx,
    addr: u64,
    index: i64,
    value: u64,
) -> u64 {
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let counting = unsafe { heap(ctx) }.filter(|h| h.rc_counting());
    let next = common::Value::from(value);
    if let Some(stored) = counting
        .as_ref()
        .and_then(|h| h.rc_store_word_element(gc, index, next))
    {
        if !stored {
            unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
            return unsafe { bail(ctx) };
        }
        return value;
    }
    let Some(old) = gc.as_ref().read_indexed(index, false) else {
        unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
        return unsafe { bail(ctx) };
    };
    gc.as_mut().store_indexed(index, next, false);
    if let Some(heap) = counting {
        let kind = gc.as_ref().elem_kind();
        heap.rc_replace_element(old, next, kind);
    }
    value
}

/// The object a two-word element `[lo, hi]` of a lane array is as one
/// word, as the compiler boxes it (`MirLaneShape`): a two-item tuple when
/// `payload_mask` is `0`, otherwise the enum variant of tag `hi`, whose
/// payload is `lo` (or the empty tuple, under `unit_mask`) when it has one.
fn lane_box(heap: &mut crate::memory::Heap, lo: u64, hi: u64, shape: [u64; 3]) -> u64 {
    use crate::memory::{EnumPayload, ObjEnum, Object};
    let [tag_mask, payload_mask, unit_mask] = shape;
    if payload_mask == 0 {
        let kinds = common::pack_word_kinds([common::WORD_SCALAR, common::WORD_SCALAR]);
        let items = [common::Value::from(lo), common::Value::from(hi)];
        return heap
            .alloc(ObjEnum::tuple(&items, kinds), Object::Enum)
            .0
            .addr();
    }
    let tag = hi as u32;
    let bit = 1u64.checked_shl(tag).unwrap_or(0);
    if payload_mask & bit == 0 {
        return heap.immortal_unit_enum(tag).addr();
    }
    let (payload, kind) = if unit_mask & bit != 0 {
        (heap.immortal_empty_tuple().addr(), common::WORD_POINTER)
    } else if tag_mask & bit != 0 {
        (lo, common::WORD_POINTER)
    } else {
        (lo, common::WORD_SCALAR)
    };
    let payload =
        EnumPayload::one(common::Value::from(payload)).with_kinds(common::pack_word_kinds([kind]));
    heap.alloc(ObjEnum::new(tag, payload), Object::Enum)
        .0
        .addr()
}

/// The two words of a boxed two-word element (an array of one word per
/// element holds them so): a tuple's items, an enum's payload (`0` for
/// none) and tag.
fn lane_unbox(word: common::Value) -> Option<(u64, u64)> {
    match object(word.bits())? {
        crate::memory::Object::Enum(gc) if gc.as_ref().is_tuple() => match gc.as_ref().elements() {
            [a, b] => Some((a.bits(), b.bits())),
            _ => None,
        },
        crate::memory::Object::Enum(gc) => {
            let e = gc.as_ref();
            Some((e.payload.first().map_or(0, |v| v.bits()), u64::from(e.tag)))
        }
        _ => None,
    }
}

/// `LaneIndex`: element `index` of a lane array (or of an array of one
/// word per element, unboxed), its first word returned and its second in
/// [`NativeCtx::ret_hi`]. Out of bounds traps; anything else: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_index(ctx: *mut NativeCtx, addr: u64, index: i64) -> u64 {
    let Some(crate::memory::Object::Array(gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let arr = gc.as_ref();
    let read = if arr.lanes() == 2 {
        usize::try_from(index)
            .ok()
            .and_then(|i| arr.get_lanes(i))
            .map(|w| Some((w[0].bits(), w[1].bits())))
    } else {
        arr.read_indexed(index, false).map(lane_unbox)
    };
    match read {
        Some(Some((lo, hi))) => {
            unsafe { (*ctx).ret_hi = hi };
            lo
        }
        Some(None) => unsafe { bail(ctx) },
        None => unsafe {
            (*ctx).trap = TRAP_OUT_OF_BOUNDS;
            bail(ctx)
        },
    }
}

/// `LaneStore`: `[lo, hi]` as element `index` of a lane array, or boxed
/// as `shape` says into an array of one word per element.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn coil_native_lane_store(
    ctx: *mut NativeCtx,
    addr: u64,
    index: i64,
    lo: u64,
    hi: u64,
    tag_mask: u64,
    payload_mask: u64,
    unit_mask: u64,
) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    if gc.as_ref().lanes() == 2 {
        let words = [common::Value::from(lo), common::Value::from(hi)];
        let stored = usize::try_from(index)
            .is_ok_and(|i| heap.rc_store_tagged_element(gc, i, words, tag_mask));
        if !stored {
            unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
            return unsafe { bail(ctx) };
        }
        return 1;
    }
    let old = gc.as_ref().read_indexed(index, false);
    let stored = if let Some(old) = old {
        #[cfg(feature = "push-route-check")]
        eprintln!("tagged-value box-store");
        let boxed = lane_box(heap, lo, hi, [tag_mask, payload_mask, unit_mask]);
        gc.as_mut()
            .store_indexed(index, common::Value::from(boxed), false);
        if heap.rc_counting() {
            let kind = gc.as_ref().elem_kind();
            heap.rc_replace_element(old, common::Value::from(boxed), kind);
        }
        unsafe { note_alloc(ctx, heap) };
        true
    } else {
        false
    };
    if !stored {
        unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
        return unsafe { bail(ctx) };
    }
    1
}

/// `LanePush`: append `[lo, hi]` to a lane array, or boxed as `shape`
/// says to an array of one word per element; returns the array.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_push(
    ctx: *mut NativeCtx,
    addr: u64,
    lo: u64,
    hi: u64,
    tag_mask: u64,
    payload_mask: u64,
    unit_mask: u64,
) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    // The new element's words gain an owner (no diff of the whole array).
    if gc.as_ref().lanes() == 2 {
        gc.as_mut()
            .push_lanes(&[common::Value::from(lo), common::Value::from(hi)]);
        let last = gc.as_ref().len().saturating_sub(1);
        heap.rc_after_lane(
            heap.rc_before_lane(common::Value::from(addr), last)
                .map(|(o, _, i)| (o, Vec::new(), i)),
        );
    } else {
        #[cfg(feature = "push-route-check")]
        eprintln!("tagged-value box-push");
        let boxed = lane_box(heap, lo, hi, [tag_mask, payload_mask, unit_mask]);
        gc.as_mut().push(common::Value::from(boxed));
        if heap.rc_counting() {
            heap.rc_commit_element(None, common::Value::from(boxed), gc.as_ref().elem_kind());
        }
    }
    heap.account_array(gc.as_mut());
    unsafe { note_alloc(ctx, heap) };
    addr
}

/// `LanesToWords`: a lane array turned into one word per element in
/// place, each element boxed as `shape` says; an array of one word per
/// element is left as it is. Returns the array.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lanes_to_words(
    ctx: *mut NativeCtx,
    addr: u64,
    tag_mask: u64,
    payload_mask: u64,
    unit_mask: u64,
) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let k = gc.as_ref().lanes();
    let Some(words) = gc
        .as_ref()
        .lane_words()
        .filter(|_| k >= 2)
        .map(<[common::Value]>::to_vec)
    else {
        return addr;
    };
    let before = heap.rc_before(common::Value::from(addr));
    // No collection runs inside an allocation, so the boxes made so far
    // stay alive until the array holds them.
    let boxes = if k == 2 {
        words
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| {
                common::Value::from(lane_box(
                    heap,
                    w[0].bits(),
                    w[1].bits(),
                    [tag_mask, payload_mask, unit_mask],
                ))
            })
            .collect()
    } else {
        // A wide element: its tuple, nested as `shape` says, each heap
        // leaf a pointer item.
        let Some(nest) = common::lane_nest_unpack(payload_mask, unit_mask, k) else {
            return unsafe { bail(ctx) };
        };
        let mask = gc.as_ref().tag_mask();
        words
            .chunks_exact(k)
            .map(|w| common::Value::from(lane_box_wide(heap, w, mask, &nest)))
            .collect()
    };
    gc.as_mut().lanes_into_words(boxes);
    heap.rc_after(before);
    heap.account_array(gc.as_mut());
    unsafe { note_alloc(ctx, heap) };
    addr
}

/// The object a wide element of a lane array (its `k` words) is as one
/// word: its tuple, as `alloc.tuple` makes each, nested as `nest` says
/// (preorder arities, [`common::lane_nest_unpack`]), word `j` a pointer
/// item when bit `j` of `mask` is set.
fn lane_box_wide(
    heap: &mut crate::memory::Heap,
    words: &[common::Value],
    mask: u64,
    nest: &[u8],
) -> u64 {
    fn build(
        heap: &mut crate::memory::Heap,
        words: &[common::Value],
        mask: u64,
        nest: &[u8],
        at: &mut (usize, usize),
    ) -> common::Value {
        use crate::memory::{ObjEnum, Object};
        let n = nest[at.0];
        at.0 += 1;
        let mut items = Vec::with_capacity(usize::from(n));
        let mut kinds = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            if nest[at.0] != 0 {
                items.push(build(heap, words, mask, nest, at));
                kinds.push(common::WORD_POINTER);
            } else {
                items.push(words[at.1]);
                kinds.push(if mask >> at.1 & 1 == 1 {
                    common::WORD_POINTER
                } else {
                    common::WORD_SCALAR
                });
                at.0 += 1;
                at.1 += 1;
            }
        }
        // No collection runs inside an allocation: an inner tuple made so
        // far stays alive until its outer one holds it.
        common::Value::from(
            heap.alloc(
                ObjEnum::tuple(&items, common::pack_word_kinds(kinds)),
                Object::Enum,
            )
            .0
            .addr(),
        )
    }
    build(heap, words, mask, nest, &mut (0, 0)).bits()
}

/// The leaves of a boxed wide element `word` (its tuple, nested as `nest`
/// says) into `out`; `false` if it is not such a tuple.
fn lane_unbox_wide(word: common::Value, nest: &[u8], at: &mut usize, out: &mut Vec<u64>) -> bool {
    let n = usize::from(nest[*at]);
    *at += 1;
    let Some(crate::memory::Object::Enum(t)) = object(word.bits()) else {
        return false;
    };
    let t = t.as_ref();
    if !t.is_tuple() || t.elements().len() != n {
        return false;
    }
    for &item in t.elements() {
        if nest.get(*at).is_some_and(|&a| a != 0) {
            if !lane_unbox_wide(item, nest, at, out) {
                return false;
            }
        } else {
            out.push(item.bits());
            *at += 1;
        }
    }
    true
}

/// The `k` words of a wide element (`k` > 2) at `words`, as values (a
/// `Value` is its word, as the native argument words are read).
///
/// # Safety
/// `words` points at `k` readable words, `k` at most
/// [`common::PACKED_KIND_WORDS`], which stay as they are while the slice
/// lives.
unsafe fn wide_words<'a>(words: *const u64, k: usize) -> Option<&'a [common::Value]> {
    if !(3..=common::PACKED_KIND_WORDS).contains(&k) {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(words.cast::<common::Value>(), k) })
}

/// The word count in a wide lane helper's `k` argument.
const WIDE_K: u64 = 0xff;

/// Set in a wide lane helper's `k` argument when the element's shape is
/// not a flat tuple of numbers (`MirLaneShape::default`): its three
/// words wait after the element's in the buffer (a `LaneIndex`'s at the
/// start of `out`, read before the element is written there). So a flat
/// element of numbers passes what it did before.
pub const WIDE_SHAPED: u64 = 0x100;

/// A wide lane helper's `k` argument for an element of `k` words of shape
/// `[tag_mask, nest_lo, nest_hi]`: the shape written to `buf` at `at` and
/// [`WIDE_SHAPED`] set when it is not a flat tuple of numbers'.
pub fn wide_lane_k(
    k: usize,
    tag_mask: u64,
    nest_lo: u64,
    nest_hi: u64,
    buf: &mut [u64],
    at: usize,
) -> u64 {
    if tag_mask == 0 && nest_lo == 0 && nest_hi == 0 {
        return k as u64;
    }
    buf[at..at + 3].copy_from_slice(&[tag_mask, nest_lo, nest_hi]);
    k as u64 | WIDE_SHAPED
}

/// A wide lane helper's shape: `[tag_mask, nest_lo, nest_hi]` read at
/// `at` when `k` says it is there, else a flat tuple of numbers'.
///
/// # Safety
/// With [`WIDE_SHAPED`] set in `k`, `at` points at three readable words.
unsafe fn wide_shape(k: u64, at: *const u64) -> [u64; 3] {
    if k & WIDE_SHAPED == 0 {
        return [0; 3];
    }
    unsafe { [at.read(), at.add(1).read(), at.add(2).read()] }
}

/// `LaneIndex` of a wide element (`k` of 3 to 16 words, its shape as
/// [`WIDE_SHAPED`] says, the nesting [`common::lane_nest_unpack`]'s): element
/// `index` of a lane array of `k` words per element, or of an array of one
/// word per element (its tuple's leaves), written to `out`. Returns `1`;
/// out of bounds traps; anything else: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word; `out` has
/// room for `k` words (and holds the shape when `k` says so).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_index_wide(
    ctx: *mut NativeCtx,
    addr: u64,
    index: i64,
    k: u64,
    out: *mut u64,
) -> u64 {
    let Some(crate::memory::Object::Array(gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    // A shaped element's shape waits in `out`.
    let [_, nest_lo, nest_hi] = unsafe { wide_shape(k, out.cast_const()) };
    let (arr, k) = (gc.as_ref(), (k & WIDE_K) as usize);
    let write = |w: &mut dyn Iterator<Item = u64>| {
        for (i, v) in w.enumerate() {
            unsafe { out.add(i).write(v) };
        }
    };
    if arr.lanes() == k {
        return match usize::try_from(index).ok().and_then(|i| arr.get_lanes(i)) {
            Some(w) => {
                write(&mut w.iter().map(|v| v.bits()));
                // The counts here still belong to the backing and any
                // other live owners. MIR handles subsequent frame retains.
                // SAFETY: ctx is live for this helper and these lookups
                // only read the heap when present.
                #[cfg(feature = "push-route-check")]
                if k == 3
                    && arr.tag_mask() == 3
                    && nest_lo == 0
                    && nest_hi == 0
                    && let Some(heap) = unsafe { (*ctx).heap.as_ref() }
                    && heap.rc_counting()
                    && let Some((a, b)) = heap.rc_object(w[0]).zip(heap.rc_object(w[1]))
                {
                    eprintln!("three-index {index} {} {}", a.rc_count(), b.rc_count());
                }
                1
            }
            None => unsafe {
                (*ctx).trap = TRAP_OUT_OF_BOUNDS;
                bail(ctx)
            },
        };
    }
    if arr.lanes() != 1 {
        return unsafe { bail(ctx) };
    }
    let Some(boxed) = arr.read_indexed(index, false) else {
        unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
        return unsafe { bail(ctx) };
    };
    let Some(nest) = common::lane_nest_unpack(nest_lo, nest_hi, k) else {
        return unsafe { bail(ctx) };
    };
    let mut leaves = Vec::with_capacity(k);
    if !lane_unbox_wide(boxed, &nest, &mut 0, &mut leaves) || leaves.len() != k {
        return unsafe { bail(ctx) };
    }
    write(&mut leaves.into_iter());
    1
}

/// `LaneStore` of a wide element: its `k` words (at `words`) as element
/// `index` of a lane array of `k` words per element, or boxed as its tuple
/// (`shape`: the heap lanes, the nesting) into an array of one word per
/// element. Returns `1`.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word; `words`
/// points at `k` words, then the shape when `k` says so.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_store_wide(
    ctx: *mut NativeCtx,
    addr: u64,
    index: i64,
    words: *const u64,
    k: u64,
) -> u64 {
    let [mask, nest_lo, nest_hi] = unsafe { wide_shape(k, words.add((k & WIDE_K) as usize)) };
    let k = k & WIDE_K;
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let k = k as usize;
    let Some(w) = (unsafe { wide_words(words, k) }) else {
        return unsafe { bail(ctx) };
    };
    let stored = if gc.as_ref().lanes() == k {
        // One element's heap words counted: no diff of the whole array.
        usize::try_from(index).is_ok_and(|i| heap.rc_store_wide_element(gc, i, w, mask))
    } else if let Some(old) = gc
        .as_ref()
        .read_indexed(index, false)
        .filter(|_| gc.as_ref().lanes() == 1)
    {
        let Some(nest) = common::lane_nest_unpack(nest_lo, nest_hi, k) else {
            return unsafe { bail(ctx) };
        };
        let boxed = lane_box_wide(heap, w, mask, &nest);
        gc.as_mut()
            .store_indexed(index, common::Value::from(boxed), false);
        if heap.rc_counting() {
            let kind = gc.as_ref().elem_kind();
            heap.rc_replace_element(old, common::Value::from(boxed), kind);
        }
        unsafe { note_alloc(ctx, heap) };
        true
    } else {
        false
    };
    if !stored {
        unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
        return unsafe { bail(ctx) };
    }
    1
}

/// `LanePush` of a wide element: its `k` words (at `words`) appended to a
/// lane array of `k` words per element, or boxed as its tuple (the shape
/// as [`coil_native_lane_store_wide`]'s) to an array of one word per element;
/// returns the array.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word; `words`
/// points at `k` words, then the shape when `k` says so.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_push_wide(
    ctx: *mut NativeCtx,
    addr: u64,
    words: *const u64,
    k: u64,
) -> u64 {
    let [mask, nest_lo, nest_hi] = unsafe { wide_shape(k, words.add((k & WIDE_K) as usize)) };
    let k = k & WIDE_K;
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let k = k as usize;
    let Some(w) = (unsafe { wide_words(words, k) }) else {
        return unsafe { bail(ctx) };
    };
    if gc.as_ref().lanes() == k {
        gc.as_mut().push_lanes(w);
        // The new element's heap words gain an owner.
        #[cfg(feature = "push-route-check")]
        let observed = if heap.rc_counting()
            && (k, mask, nest_lo, nest_hi) == (3, 3, 0, 0)
            && gc.as_ref().tag_mask() == mask
        {
            heap.rc_object(w[0])
                .zip(heap.rc_object(w[1]))
                .map(|(a, b)| (a, b, a.rc_count(), b.rc_count()))
        } else {
            None
        };
        heap.rc_count_appended(gc.as_ref(), gc.as_ref().len().saturating_sub(1));
        #[cfg(feature = "push-route-check")]
        if let Some((a, b, x, y)) = observed {
            let dx = i64::from(a.rc_count()) - i64::from(x);
            let dy = i64::from(b.rc_count()) - i64::from(y);
            eprintln!(
                "three-push {} {dx} {dy} {}",
                a.addr() == b.addr(),
                w[2].bits()
            );
        }
    } else if gc.as_ref().lanes() == 1 {
        let Some(nest) = common::lane_nest_unpack(nest_lo, nest_hi, k) else {
            return unsafe { bail(ctx) };
        };
        let boxed = lane_box_wide(heap, w, mask, &nest);
        gc.as_mut().push(common::Value::from(boxed));
        if heap.rc_counting() {
            heap.rc_commit_element(None, common::Value::from(boxed), gc.as_ref().elem_kind());
        }
    } else {
        return unsafe { bail(ctx) };
    }
    heap.account_array(gc.as_mut());
    unsafe { note_alloc(ctx, heap) };
    addr
}

/// Statically folded Coil actions for a counted field store or word push.
/// The backend still owns validation and the actual frame handoff.
pub struct FieldTransfer {
    pub acquire: bool,
    pub retire: bool,
    pub discharge: bool,
}

impl FieldTransfer {
    pub fn route(&self) -> i64 {
        i64::from(self.acquire) + 2 * i64::from(self.retire) + 4 * i64::from(self.discharge)
    }
}

pub fn field_transfer<T: PartialEq>(value: T, owned: Option<T>) -> FieldTransfer {
    slot_transfer(value, owned, true)
}

pub fn push_transfer<T: PartialEq>(value: T, owned: Option<T>) -> FieldTransfer {
    slot_transfer(value, owned, false)
}

fn slot_transfer<T: PartialEq>(value: T, owned: Option<T>, occupied: bool) -> FieldTransfer {
    const TABLE: &[u8; 6] = include_bytes!(concat!(env!("OUT_DIR"), "/field_transfers.bin"));
    let facts = match owned {
        None => 0,
        Some(frame) if frame == value => 2,
        Some(_) => 1,
    };
    let plan = TABLE[facts + 3 * usize::from(occupied)];
    FieldTransfer {
        acquire: plan & 1 != 0,
        retire: plan & 2 != 0,
        discharge: plan & 4 != 0,
    }
}

#[test]
fn slot_transfer_keeps_frame_ownership_separate_from_the_retiring_edge() {
    for (owned, acquire, discharge) in [
        (None, true, false),
        (Some(7), false, false),
        (Some(9), true, true),
    ] {
        let push = push_transfer(7, owned);
        let field = field_transfer(7, owned);
        assert_eq!(
            (push.acquire, push.discharge, push.retire),
            (acquire, discharge, false)
        );
        assert_eq!(
            (field.acquire, field.discharge, field.retire),
            (acquire, discharge, true)
        );
    }
}

// Outside the u32 range used by normal coverage probes.
pub const FIELD_ROUTE_CHECK: bool = cfg!(feature = "map-route-check");
pub const FIELD_ROUTE_BASE: i64 = 1 << 32;
pub const PUSH_ROUTE_CHECK: bool = cfg!(feature = "push-route-check");
pub const PUSH_ROUTE_BASE: i64 = 1 << 35;
pub const INDEX_ROUTE_BASE: i64 = 1 << 36;
pub const TWIN_ROUTE_BASE: i64 = 1 << 37;
pub const THREE_PUSH_ROUTE: i64 = 1 << 38;
pub const THREE_STORE_ROUTE: i64 = 1 << 40;
pub const THREE_INDEX_ROUTE: i64 = 1 << 39;

/// `SetField` of slot `index` on an instance with slots; return `value`.
/// Anything else: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_set_field(
    ctx: *mut NativeCtx,
    addr: u64,
    index: u64,
    value: u64,
) -> u64 {
    let slot = index as usize;
    let Some(crate::memory::Object::Instance(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    if slot >= gc.as_ref().slot_len() {
        return unsafe { bail(ctx) };
    }
    match unsafe { heap(ctx) } {
        Some(heap) => heap.rc_set_instance_slot(&mut gc, slot, common::Value::from(value)),
        None => gc.as_mut().set_slot(slot, common::Value::from(value)),
    }
    value
}

/// Whether host native `id` may write a word into an object it is passed,
/// so a run that keeps counts diffs its arguments around the call. One
/// whose row says it neither mutates the heap nor does anything unknown
/// (a probe, a hash, a read) only reads them, or makes new objects, which
/// count their own words.
pub(crate) fn host_writes_words(id: u64) -> bool {
    use common::EffectFlags as E;
    // `vec_stamp` counts the one object it changes itself, and `map_put`
    // the fields and elements it changes, as a leaf
    // (`common::HostReach::Leaf`: `vec_extend_range`, `vec_fill`) counts the
    // copies it appends and `vec_reserve` writes no word at all. The lock
    // primitives change only the lock, whose value is a portable copy, and
    // never a word of an argument.
    fn exempt(id: u64) -> bool {
        id == u64::from(common::VEC_STAMP_ID)
            || id == u64::from(common::MAP_PUT_ID)
            || common::host_is_leaf(id)
            || common::host_writes_only_numbers(id)
            || (u64::from(common::LOCK_ACQUIRE_ID)..=u64::from(common::RW_STORE_ID)).contains(&id)
            || (u64::from(common::THREAD_SEND_WORD_ID)..=u64::from(common::RW_STORE_WORD_ID))
                .contains(&id)
    }
    // One look per id, made once: this runs on every host call.
    static WRITES: std::sync::LazyLock<Vec<bool>> = std::sync::LazyLock::new(|| {
        let n = common::HOST_NATIVES
            .iter()
            .map(|n| usize::from(n.id) + 1)
            .max()
            .unwrap_or(0);
        (0..n)
            .map(|i| {
                match common::HOST_NATIVES
                    .get(i)
                    .filter(|n| usize::from(n.id) == i)
                {
                    _ if exempt(i as u64) => false,
                    Some(n) => {
                        let e = n.effects;
                        [
                            E::HEAP_MUT,
                            E::UNKNOWN,
                            E::FFI,
                            E::GC,
                            E::THREAD,
                            E::YIELD,
                            E::SUSPEND,
                            E::ATTACH_PARK,
                        ]
                        .iter()
                        .any(|&b| e.contains(b))
                    }
                    None => true,
                }
            })
            .collect()
    });
    usize::try_from(id)
        .ok()
        .and_then(|i| WRITES.get(i).copied())
        .unwrap_or(true)
}

/// An array's element words, for native code to index in place: writes
/// `[pointer, length]` to `out` and returns [`crate::memory::VIEW_PLAIN`]
/// for an array that stores words, [`crate::memory::VIEW_BYTES`] (the
/// pointer and length of its bytes) for one that stores packed bytes,
/// [`crate::memory::VIEW_SINGLES`] for one that stores `f32`s, `0`
/// for anything else (a lane array, a tuple, not an array), which native
/// code then reads through the helpers above. With `for_store` set, marks the array as possibly holding references, as
/// every runtime store does. The pointer stays valid while native code runs:
/// it never grows or shrinks an array, and storing into a word array never
/// moves its storage.
///
/// # Safety
/// `addr` is a heap word; `out` points at three writable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_view(addr: u64, for_store: u64, out: *mut u64) -> u64 {
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return 0;
    };
    let view = if for_store != 0 {
        gc.as_mut().words_view_for_store()
    } else {
        gc.as_ref().words_view_for_load()
    };
    let (ptr, len, state) = match view {
        Some((ptr, len)) => (ptr as u64, len, crate::memory::VIEW_PLAIN),
        None => match (gc.as_ref().bytes_view(), gc.as_ref().singles_view()) {
            (Some((ptr, len)), _) => (ptr as u64, len, crate::memory::VIEW_BYTES),
            (None, Some((ptr, len))) => (ptr as u64, len, crate::memory::VIEW_SINGLES),
            (None, None) => return 0,
        },
    };
    unsafe {
        out.write(ptr);
        out.add(1).write(len as u64);
    }
    state
}

/// The element words of lane array `addr` in place, for native code's
/// `LaneIndex` / `LaneStore` (`k` words per element): writes `(pointer,
/// element count)` to `out` and returns `1`, or `0` when `addr` is not a
/// lane array of `k` words per element (one word per element: the lane
/// helpers box and unbox). `for_store` marks the array as a store of a
/// heap payload would.
///
/// # Safety
/// `addr` is a heap word or 0; `out` has room for two words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_lane_view(
    addr: u64,
    for_store: u64,
    k: u64,
    out: *mut u64,
) -> u64 {
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return 0;
    };
    let k = k as usize;
    let view = if for_store != 0 {
        gc.as_mut().lanes_view(k)
    } else {
        gc.as_ref().lanes_view_for_load(k)
    };
    match view {
        Some((ptr, n)) => {
            unsafe {
                out.write(ptr as u64);
                out.add(1).write(n as u64);
            }
            1
        }
        None => 0,
    }
}

/// Whether `a` and `b` name strings with the same bytes (`1`) or not (`0`),
/// as `key_index::map_find` compares string keys: native code's in-place
/// map probe calls it on a hash match between two different words. Leaf:
/// no context, never allocates.
///
/// # Safety
/// `a` and `b` are heap words or 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_map_str_eq(a: u64, b: u64) -> u64 {
    match (object(a), object(b)) {
        (Some(crate::memory::Object::String(ga)), Some(crate::memory::Object::String(gb))) => {
            u64::from(ga.as_ref().data == gb.as_ref().data)
        }
        _ => 0,
    }
}

/// The bytes of the string `addr` names, for `s[i]` read in place: writes
/// `(pointer, length)` to `out`, or `(0, 0)` when `addr` is not a string
/// object itself (a boxed one goes through `string_byte_at`). Strings are
/// never written after they exist, so the view holds until a collection
/// may move the object.
///
/// # Safety
/// `addr` is a heap word or 0; `out` has room for two words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_str_view(addr: u64, out: *mut u64) -> u64 {
    let (ptr, len) = match object(addr) {
        Some(crate::memory::Object::String(gc)) => {
            let b = gc.as_ref().data.as_str().as_bytes();
            (b.as_ptr() as u64, b.len() as u64)
        }
        _ => (0, 0),
    };
    unsafe {
        out.write(ptr);
        out.add(1).write(len);
    }
    1
}

// ---------------------------------------------------------------------------
// Copy-on-write for native code. These allocate (a unique copy) but never
// collect; see [`NativeCtx::allocs`].

/// The heap of `ctx`, or `None` (the caller bails).
unsafe fn heap<'a>(ctx: *mut NativeCtx) -> Option<&'a mut crate::memory::Heap> {
    unsafe { (*ctx).heap.as_mut() }
}

/// Count one allocation; with a collection due, collect at the next
/// safepoint.
unsafe fn note_alloc(ctx: *mut NativeCtx, heap: &crate::memory::Heap) {
    let ctx = unsafe { &mut *ctx };
    ctx.allocs += 1;
    if heap.safepoint_due() {
        ctx.gc_due = 1;
    }
}

/// A safepoint found [`NativeCtx::gc_due`]: native code linked its heap
/// words into [`NativeCtx::roots`]; the runtime collects with them pinned.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_collect(ctx: *mut NativeCtx) {
    let c = unsafe { &mut *ctx };
    c.gc_due = 0;
    if c.machine.is_null() {
        return;
    }
    c.gc_epoch += 1;
    let (machine, collect) = (c.machine, c.host.collect);
    // SAFETY: `machine` is the live machine `host` was made for.
    unsafe { collect(machine, ctx) };
}

/// The interpreter's fuel ran out at a step it charges: whether the run
/// goes on, with fuel refilled ([`crate::thread::refuel`]). A speculative
/// job runs on slices and stops once cancelled; a step budget or a heap
/// over its cap stops any run.
///
/// # Safety
/// `ctx` is the running call's context.
pub unsafe fn coil_native_refuel(ctx: *mut NativeCtx) -> bool {
    // SAFETY: the running call's context.
    let c = unsafe { &*ctx };
    if c.fuel.is_null() || unsafe { heap(ctx) }.is_some_and(|h| h.over_byte_cap()) {
        return false;
    }
    crate::thread::refuel(c.fuel)
}

/// `--cow-report`: the copies `ctx`'s heap had made, when it counts them.
///
/// # Safety
/// `ctx` is the running call's context.
pub unsafe fn cow_report_mark(ctx: *mut NativeCtx) -> Option<u64> {
    // SAFETY: the running call's context.
    let heap = unsafe { heap(ctx) }?;
    heap.cow_report_on().then(|| heap.cow_copies())
}

/// `--cow-report`: the `Cow` at `site` ran; `mark` is what
/// [`cow_report_mark`] said before it.
///
/// # Safety
/// `ctx` is the running call's context.
pub unsafe fn cow_report_note(ctx: *mut NativeCtx, mark: u64, site: u32) {
    // SAFETY: the running call's context.
    if let Some(heap) = unsafe { heap(ctx) } {
        heap.cow_report_note(mark, site);
    }
}

/// `Cow` without a field: share `word` (`unique == 0`) or return a unique
/// copy of it when it is shared (`unique != 0`).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `word` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow(ctx: *mut NativeCtx, word: u64, unique: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let v = common::Value::from(word);
    if unique == 0 {
        return match heap.cow_share(v) {
            crate::memory::CowShare::Marked => {
                heap.note_cow_share();
                word
            }
            // A pinned object: the new name takes a copy (native code's
            // inline share calls here only for one).
            crate::memory::CowShare::Copied(copy) => {
                heap.note_cow_share();
                unsafe { note_alloc(ctx, heap) };
                copy.bits()
            }
            crate::memory::CowShare::Untouched => word,
        };
    }
    match heap.cow_unique(v) {
        Some(copy) => {
            unsafe { note_alloc(ctx, heap) };
            copy.bits()
        }
        None => word,
    }
}

/// `CowPin`: whether `word`'s object was pinned (`1` or `0`), and pin it
/// ([`crate::memory::Object::is_pinned`]): a share of it copies from now
/// on. `0` and no effect for anything but a class instance or an array,
/// as a share leaves those. Native code does the same inline.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `word` is a heap word.
pub unsafe fn cow_pin(ctx: *mut NativeCtx, word: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return 0;
    };
    match heap.find_object_by_addr(common::Value::from(word).heap_addr()) {
        Some(obj @ (crate::memory::Object::Instance(_) | crate::memory::Object::Array(_))) => {
            let was = obj.is_pinned();
            obj.set_pinned(true);
            u64::from(was)
        }
        _ => 0,
    }
}

/// `CowUnpin`: unpin `word`'s object unless `saved` (what the `CowPin`
/// that pinned it said) is nonzero, so a pin an outer region holds stays.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `word` is a heap word.
pub unsafe fn cow_unpin(ctx: *mut NativeCtx, word: u64, saved: u64) {
    if saved != 0 {
        return;
    }
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return;
    };
    if let Some(obj @ (crate::memory::Object::Instance(_) | crate::memory::Object::Array(_))) =
        heap.find_object_by_addr(common::Value::from(word).heap_addr())
    {
        obj.set_pinned(false);
    }
}

/// `RcInc` (`dec` zero) or `RcDec` (one) of the heap word `word`: its object
/// gains or loses an owner, and one that lost its last is released
/// ([`crate::memory::Heap::rc_drop`]). Nothing when counts are not kept or
/// `word` names no object. `dec` three: a decrement of a typed object word (a slot start) whose count native code
/// read as its last ([`crate::memory::Heap::rc_drop_typed`]). Returns `0`.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_rc(ctx: *mut NativeCtx, word: u64, dec: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return 0;
    };
    let w = common::Value::from(word);
    match dec {
        0 => {
            heap.rc_retain(w);
            return 0;
        }
        // An inline decrement found the last owner of a typed object word:
        // no slot search.
        3 => {
            heap.rc_drop_typed(w);
        }
        _ => {
            heap.rc_drop(w);
        }
    }
    // A last owner that owed a `drop` left it due: the body's next poll
    // (its return, #3209) or safepoint runs it.
    if heap.drops_due() {
        // SAFETY: `ctx` is the call's live context.
        unsafe { (*ctx).gc_due = 1 };
    }
    0
}

/// `RcReuse`: `word` loses an owner, as [`coil_native_rc`]'s decrement.
/// When that was its last and it is a plain young enum with a payload, its
/// words are released but its slot is kept: returns the slot's address for
/// the `AllocAt` that follows, else `0` (`Heap::rc_take_slot`).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_rc_reuse(ctx: *mut NativeCtx, word: u64, moved: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return 0;
    };
    heap.rc_take_slot(common::Value::from(word), moved as u32)
}

/// [`coil_native_rc_reuse`] where native code read the word as an object
/// of this heap whose owner is its last: no slot search ([`Heap::rc_take_last`]).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `word` is a typed object word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_rc_take(ctx: *mut NativeCtx, word: u64, moved: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return 0;
    };
    heap.rc_take_last(common::Value::from(word), moved as u32)
}

/// `AllocAt` through [`coil_native_alloc`]: `slot`, kept by
/// [`coil_native_rc_reuse`] (`0`: none), goes to that allocation, which
/// takes it when the layouts match and gives it back otherwise.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `slot` is `0` or a slot
/// [`coil_native_rc_reuse`] returned and nothing took.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_offer_slot(ctx: *mut NativeCtx, slot: u64) -> u64 {
    if slot != 0
        && let Some(heap) = (unsafe { heap(ctx) })
    {
        heap.offer_enum_slot(slot);
    }
    0
}

/// `Cow` of field `field` of the instance `obj`: `obj.f = unique(obj.f)`,
/// writing the slot back only when it copied.
/// Returns `obj`.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `obj` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_field(ctx: *mut NativeCtx, obj: u64, field: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    if let Some(crate::memory::Object::Instance(mut gc)) = object(obj)
        && let Some(v) = gc.as_ref().slot(field as usize)
        && let Some(copy) = heap.cow_unique(v)
    {
        let before = heap.rc_before(common::Value::from(obj));
        gc.as_mut().set_slot(field as usize, copy);
        heap.rc_after(before);
        unsafe { note_alloc(ctx, heap) };
    }
    obj
}

/// `CowIndex`: element `index` of the array `addr` made unique in place,
/// `a[i] = unique(a[i])`, writing the element back only when it copied
/// (the copy gains the array as an owner, the shared original loses it).
/// Out of bounds it traps, as [`coil_native_index`] does. Returns the
/// element after it: the copy, or the element as it was.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_index(ctx: *mut NativeCtx, addr: u64, index: i64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    let Some(old) = gc.as_ref().read_indexed(index, false) else {
        unsafe { (*ctx).trap = TRAP_OUT_OF_BOUNDS };
        return unsafe { bail(ctx) };
    };
    if let Some(copy) = heap.cow_unique(old) {
        gc.as_mut().store_indexed(index, copy, false);
        if heap.rc_counting() {
            let kind = gc.as_ref().elem_kind();
            heap.rc_replace_element(old, copy, kind);
        }
        unsafe { note_alloc(ctx, heap) };
        return copy.bits();
    }
    old.bits()
}

// ---------------------------------------------------------------------------
// Allocation for native code (`Alloc`, `ArrayPush`), as the runtime's
// `DenseMake` / `DenseMakeObject` / `ArrayPush` do. Same rule as the Cow
// helpers: they allocate and never collect.

/// [`coil_native_alloc`] kinds.
pub use common::native_alloc::{
    ALLOC_ARRAY, ALLOC_CORO, ALLOC_DROP_ENUM, ALLOC_ENUM, ALLOC_FN, ALLOC_LANES, ALLOC_OBJECT,
    ALLOC_POLY_FN, ALLOC_WIDE_LANES,
};

/// A new object of `kind` from the `n` words at `words`, in declaration
/// order (an enum's payload order):
/// - [`ALLOC_ARRAY`]: `extra` is the element word kind (`0`: none);
/// - [`ALLOC_ENUM`]: `extra` is `tag | kinds << 32`, a tuple's tag
///   [`common::PRODUCT_TAG`];
/// - [`ALLOC_OBJECT`]: `extra` is `type_id | kinds << 32`, `kinds` the
///   packed kinds of its generic fields ([`ObjInstance::own_kinds`]), and
///   `n` the field count (`words` unused: stores fill the fields);
/// - [`ALLOC_FN`]: a function value, as `MakeFn`: `extra` is the entry id
///   `| operand << 32`, the words its captures and filled parameters, then
///   the filled mask;
/// - [`ALLOC_POLY_FN`]: a generic function's value, as `MakePolyFn` /
///   `MakePolyFnCapture`: `extra` is the entry id `| params << 32`, the
///   words its dictionaries (`0`: filled in by the call);
/// - [`ALLOC_DROP_ENUM`]: [`ALLOC_ENUM`] of an enum with a `drop`, as
///   `TagEnumType` stamps it: the last word is its type id;
/// - [`ALLOC_CORO`]: a generator, as `MakeCoro`: `extra` is its body's
///   entry id, the words its arguments;
/// - [`ALLOC_LANES`]: a lane array of two-word elements, the words theirs
///   in order: `extra` is its pointer tag mask;
/// - [`ALLOC_WIDE_LANES`]: a lane array of wide elements, the words
///   theirs in order: `extra`'s low byte is the words per element, the
///   bits above it the lanes that are heap words.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `words` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_alloc(
    ctx: *mut NativeCtx,
    kind: u64,
    words: *const u64,
    n: u64,
    extra: u64,
) -> u64 {
    use crate::memory::{EnumPayload, ObjArray, ObjEnum, ObjInstance, Object};
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let n = n as usize;
    // The words, on the stack when few: an enum or a closure copies them
    // into its own storage, so most allocations need no buffer on the heap.
    let mut buf = [common::Value::default(); 8];
    let spill: Vec<common::Value>;
    let values: &[common::Value] = if kind == ALLOC_OBJECT || n == 0 {
        &[]
    } else {
        // SAFETY: the caller passes `n` words.
        let words = unsafe { std::slice::from_raw_parts(words, n) };
        if n <= buf.len() {
            for (b, &w) in buf.iter_mut().zip(words) {
                *b = common::Value::from(w);
            }
            &buf[..n]
        } else {
            spill = words.iter().map(|&w| common::Value::from(w)).collect();
            &spill
        }
    };
    let addr = match kind {
        ALLOC_ARRAY => {
            let mut arr = ObjArray::from_values(values.to_vec(), heap);
            if extra != 0 {
                arr.set_elem_kind(extra as u8 & 0x7);
                // Not allocated yet: the allocation counts the packed size.
                let _ = arr.take_resize();
            }
            heap.alloc(arr, Object::Array).0.addr()
        }
        ALLOC_LANES => {
            if !n.is_multiple_of(2) {
                return unsafe { bail(ctx) };
            }
            heap.alloc(
                ObjArray::from_lanes(values.to_vec(), 2, extra),
                Object::Array,
            )
            .0
            .addr()
        }
        // A lane array of wide elements: `extra & 0xff` words each, the
        // lanes whose bits `extra >> 8` sets heap words.
        ALLOC_WIDE_LANES => {
            let (k, mask) = ((extra & 0xff) as usize, extra >> 8);
            if !(3..=common::PACKED_KIND_WORDS).contains(&k) || !n.is_multiple_of(k) {
                return unsafe { bail(ctx) };
            }
            heap.alloc(
                ObjArray::from_lanes(values.to_vec(), k, mask),
                Object::Array,
            )
            .0
            .addr()
        }
        ALLOC_DROP_ENUM => {
            let Some((&type_id, payload)) = values.split_last() else {
                return unsafe { bail(ctx) };
            };
            if payload.is_empty() {
                // A unit variant is a shared immortal, untagged.
                return heap.immortal_unit_enum(extra as u32).addr();
            }
            let payload = match payload {
                [a] => EnumPayload::one(*a),
                [a, b] => EnumPayload::two(*a, *b),
                v => EnumPayload::from_slice(v),
            }
            .with_kinds((extra >> 32) as u32);
            let (obj, mut gc) = heap.alloc(ObjEnum::new(extra as u32, payload), Object::Enum);
            let type_id = type_id.bits() as u32;
            gc.as_mut().type_id = type_id;
            heap.note_enum_type(Object::Enum(gc), type_id);
            obj.addr()
        }
        ALLOC_ENUM => {
            let tag = extra as u32;
            if n == 0 {
                // A payload-less variant is shared, as `MakeEnum`.
                return heap.immortal_unit_enum(tag).addr();
            }
            let payload = match values {
                [a] => EnumPayload::one(*a),
                [a, b] => EnumPayload::two(*a, *b),
                v => EnumPayload::from_slice(v),
            }
            .with_kinds((extra >> 32) as u32);
            heap.alloc(ObjEnum::new(tag, payload), Object::Enum)
                .0
                .addr()
        }
        ALLOC_OBJECT => {
            let inst = ObjInstance::with_type_id_and_fields(extra as u32, n)
                .with_own_kinds((extra >> 32) as u32);
            let (_, r) = heap.alloc(inst, Object::Instance);
            r.as_ptr().addr() as u64
        }
        ALLOC_CORO => {
            let mut live_mask = 0u64;
            for (i, v) in values.iter().take(64).enumerate() {
                let a = v.heap_addr();
                if a != 0 && heap.find_object_by_addr(a).is_some() {
                    live_mask |= 1 << i;
                }
            }
            let target = extra as usize;
            let coro = crate::memory::ObjCoroutine {
                state: crate::CoroState::Suspended,
                resume_ip: target,
                saved_stack: values.to_vec(),
                saved_live_mask: live_mask,
                started: false,
                closeable: false,
                native: None,
                frame: (0, 0),
            };
            heap.alloc(coro, Object::Coroutine).0.addr()
        }
        ALLOC_FN => {
            let op = (extra >> 32) as u32;
            let n_filled = ((op >> 8) & 0xFF) as usize;
            let Some((&mask, rest)) = values.split_last() else {
                return unsafe { bail(ctx) };
            };
            // The words say how many captures: their 8 bits in `op` are the
            // the interpreter's.
            let Some(n_captures) = rest.len().checked_sub(n_filled) else {
                return unsafe { bail(ctx) };
            };
            let (captures, filled) = rest.split_at(n_captures);
            let (arity, is_rest) = ((op >> 16) & 0xFF, op & (1 << 24) != 0);
            // Nothing captured or filled: the one shared value, as the
            // value holds only its entry and arity (#2251). No allocation
            // to note.
            if rest.is_empty()
                && mask.bits() == 0
                && let Some(obj) = heap.immortal_plain_fn(extra as u32, arity, is_rest)
            {
                return obj.addr();
            }
            let pfn = crate::memory::ObjFn {
                entry: extra as u32,
                arity,
                is_rest,
                // `Const mask` then `as_int() as u64`, as `MakeFn` reads it.
                filled_mask: i64::from(mask.bits() as u32 as i32) as u64,
                captured_args: filled.to_vec(),
                captures: captures.to_vec(),
                dicts: None,
                // The mask word's high half: the words' packed kinds.
                word_kinds: (mask.bits() >> 32) as u32,
            };
            heap.alloc(pfn, Object::Fn).0.addr()
        }
        ALLOC_POLY_FN => {
            use crate::memory::Member;
            let dicts = values
                .iter()
                .map(|&v| match v.bits() {
                    0 => None,
                    addr => Some(
                        heap.find_object_by_addr(addr)
                            .map_or(Member::Value(v), Member::Object),
                    ),
                })
                .collect();
            heap.alloc(
                crate::memory::ObjFn::poly(extra as u32, (extra >> 32) as u32, dicts),
                Object::Fn,
            )
            .0
            .addr()
        }
        _ => return unsafe { bail(ctx) },
    };
    unsafe { note_alloc(ctx, heap) };
    addr
}

/// `Probe`: count one more run of coverage probe `id`. A runtime with no
/// counters (a thread the case spawned) counts nothing.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_probe(ctx: *mut NativeCtx, id: u64) -> u64 {
    #[cfg(feature = "push-route-check")]
    if id == THREE_STORE_ROUTE as u64 {
        eprintln!("wasm-store three");
        return 0;
    }
    #[cfg(feature = "push-route-check")]
    if id == THREE_INDEX_ROUTE as u64 {
        eprintln!("wasm-index three");
        return 0;
    }
    #[cfg(feature = "push-route-check")]
    if id == THREE_PUSH_ROUTE as u64 {
        eprintln!("wasm-push three");
        return 0;
    }
    #[cfg(feature = "push-route-check")]
    if id >= TWIN_ROUTE_BASE as u64 {
        eprintln!("wasm-twin entry {}", id - TWIN_ROUTE_BASE as u64);
        return 0;
    }
    #[cfg(feature = "push-route-check")]
    if id >= INDEX_ROUTE_BASE as u64 {
        eprintln!("index-owner coil inline {}", id - INDEX_ROUTE_BASE as u64);
        return 0;
    }
    #[cfg(feature = "push-route-check")]
    if id >= PUSH_ROUTE_BASE as u64 {
        eprintln!("word-push coil inline {}", id - PUSH_ROUTE_BASE as u64);
        return 0;
    }
    #[cfg(feature = "map-put-route-check")]
    if id >= crate::map_table::PUT_ROUTE_BASE as u64 {
        let code = id - crate::map_table::PUT_ROUTE_BASE as u64;
        if code & 8 != 0 {
            eprintln!("put reuse");
        }
        eprintln!("put coil inline {}", code & 7);
        return 0;
    }
    #[cfg(feature = "map-route-check")]
    if id >= FIELD_ROUTE_BASE as u64 {
        eprintln!("map-inline coil {}", id - FIELD_ROUTE_BASE as u64);
        return 0;
    }
    // SAFETY: when set, `probes` is the live runtime's.
    if let Some(n) = unsafe { (*ctx).probes.as_mut() }.and_then(|p| p.get_mut(id as usize)) {
        *n = n.wrapping_add(1);
    }
    0
}

/// `ArrayPush`: append `value` to the array `addr` and return `addr`. Not an array: bail, where the runtime panics.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_array_push(ctx: *mut NativeCtx, addr: u64, value: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    gc.as_mut().push(common::Value::from(value));
    if heap.rc_counting() {
        let kind = gc.as_ref().elem_kind();
        // The helper borrows its input. The caller still discharges the
        // frame owner after success. A generic store can widen packed
        // storage, so classify it only after the push.
        if kind == common::WORD_POINTER {
            let plan = push_transfer((), None);
            if plan.acquire {
                heap.rc_inc_word(common::Value::from(value), kind);
            }
            #[cfg(feature = "push-route-check")]
            eprintln!("word-push coil helper {}", u8::from(plan.acquire));
        } else if kind == common::WORD_UNKNOWN {
            heap.rc_append_unknown(gc.as_ref(), common::Value::from(value));
        } else {
            heap.rc_inc_word(common::Value::from(value), kind);
        }
    }
    heap.account_array(gc.as_mut());
    unsafe { note_alloc(ctx, heap) };
    addr
}

/// Room for `extra` more elements in the array `addr`, for native code's
/// vector pushes, which then append in place; returns `addr`. Not an
/// array: bail, where the runtime panics.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_array_reserve(
    ctx: *mut NativeCtx,
    addr: u64,
    extra: u64,
) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let Some(crate::memory::Object::Array(mut gc)) = object(addr) else {
        return unsafe { bail(ctx) };
    };
    gc.as_mut().reserve(extra as usize);
    heap.account_array(gc.as_mut());
    unsafe { note_alloc(ctx, heap) };
    addr
}

// ---------------------------------------------------------------------------
// Boxed enum matches (`JumpIfMatch`, `MatchPayload` on an enum object).

/// [`coil_native_enum_tag`] of a word that is not an enum object.
pub const NOT_AN_ENUM: u64 = u64::MAX;

/// An enum object's `tag | payload length << 32`, or [`NOT_AN_ENUM`].
///
/// # Safety
/// `addr` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_enum_tag(addr: u64) -> u64 {
    match object(addr) {
        Some(crate::memory::Object::Enum(gc)) => {
            let e = gc.as_ref();
            u64::from(e.tag) | ((e.payload.len() as u64) << 32)
        }
        _ => NOT_AN_ENUM,
    }
}

/// `STRING idx`: the program string's interned object, as the runtime's
/// `push_program_string` (cached per machine). Bad index: bail.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_string(ctx: *mut NativeCtx, idx: u64) -> u64 {
    let c = unsafe { &mut *ctx };
    if idx >= c.strings_len {
        return unsafe { bail(ctx) };
    }
    // SAFETY: `idx < strings_len`, the length of both tables.
    let cached = unsafe { *c.string_cache.add(idx as usize) };
    if !cached.is_zero() {
        return cached.bits();
    }
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let data = unsafe { &*c.strings.add(idx as usize) };
    #[cfg(feature = "string-audit")]
    eprintln!("cache-policy miss");
    let (obj, local) = heap.intern_program_string(data);
    let handle = common::Value::from(obj.addr());
    unsafe { *c.string_cache.add(idx as usize) = handle };
    if local {
        unsafe { note_alloc(ctx, heap) };
    }
    #[cfg(feature = "string-audit")]
    eprintln!(
        "cache-policy cached {}",
        if local { "local" } else { "frozen" }
    );
    handle.bits()
}

/// `StrEq`: `1` when `a` and `b` are equal as the runtime
/// compares them (strings by content, other objects structurally).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `a` and `b` are words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_eq(ctx: *mut NativeCtx, a: u64, b: u64) -> u64 {
    if a == b {
        return 1;
    }
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let (a, b) = (common::Value::from(a), common::Value::from(b));
    if !heap.may_be_ref(a) || !heap.may_be_ref(b) {
        return 0;
    }
    u64::from(crate::value_eq::values_eq(heap, a, b))
}

/// `==` of two words of static type `string` (`StrEq` with `strings`):
/// two string objects compare by content, read by their header kind with
/// no slot search ([`crate::memory::Heap::str_at`]); anything else (a boxed
/// string) as [`coil_native_eq`] does.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `a` and `b` are string words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_str_eq(ctx: *mut NativeCtx, a: u64, b: u64) -> u64 {
    if a == b {
        return 1;
    }
    if let Some(heap) = unsafe { heap(ctx) }
        && let (Some(x), Some(y)) = (heap.str_at(a), heap.str_at(b))
    {
        return u64::from(x.as_ref().data == y.as_ref().data);
    }
    unsafe { coil_native_eq(ctx, a, b) }
}

/// `STRINGIFY`: a new string of `word`, as the runtime writes it. `tag` is the
/// instruction's operand (`common::stringify_operand`, `0`: inspect the
/// word).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_stringify(ctx: *mut NativeCtx, word: u64, tag: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let v = common::Value::from(word);
    let text = match common::stringify_tag(tag as u32) {
        _ if common::stringify_operand_is_float32(tag as u32) => {
            crate::format::stringify_float32(v)
        }
        Some(t) => crate::format::stringify_immediate(t, v),
        None => crate::format::stringify_value(heap, v),
    };
    let s = heap.alloc_string(text);
    unsafe { note_alloc(ctx, heap) };
    s.as_ptr() as *mut u8 as u64
}

/// `FreeEarly`: the runtime frees `word` now. With finalizers in the
/// program the free may run `drop`s (a collection may run: native code roots
/// its words around this call then). A `drop` that panicked unwinds with
/// [`TRAP_PANICKED`].
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_free_early(ctx: *mut NativeCtx, word: u64, deep: u64) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    // Counts free what dies; with no `drop` to run there is nothing to do
    // here, so the host's call (its roots and panic guard) is skipped.
    if c.has_finalizers == 0
        && let Some(heap) = (unsafe { heap(ctx) })
        && heap.free_early_is_noop()
    {
        return 0;
    }
    if c.has_finalizers != 0 {
        c.host_calls += 1;
        c.gc_epoch += 1;
        let (machine, free) = (c.machine, c.host.free);
        // SAFETY: `machine` is the live machine `host` was made for.
        if !unsafe { free(machine, ctx, word, deep != 0) } {
            let c = unsafe { &mut *ctx };
            c.trap = TRAP_PANICKED;
            return unsafe { bail(ctx) };
        }
        return 0;
    }
    // SAFETY: `machine` is the live machine `host` was made for.
    let _ = unsafe { (c.host.free)(c.machine, ctx, word, deep != 0) };
    0
}

/// `PRINT` of the string `word`.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `word` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_print(ctx: *mut NativeCtx, word: u64) -> u64 {
    let c = unsafe { &mut *ctx };
    let Some(crate::memory::Object::String(gc)) = object(word) else {
        return unsafe { bail(ctx) };
    };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    // SAFETY: `machine` is the live machine `host` was made for.
    unsafe { (c.host.print)(c.machine, gc.as_ref().data.as_str()) };
    0
}

/// `CallIndirect` from native code: call the function value (or code
/// pointer) `callee` on the `n` words at `args`, the last `dicts` of them
/// instance dictionaries, on the runtime. Commits first, as
/// the driver does, with its panic rule.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `args` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_call_value(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    dicts: u64,
) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() || dicts > n {
        return unsafe { bail(ctx) };
    }
    let mut few = [common::Value::default(); 16];
    let mut many = Vec::new();
    let words: &mut [common::Value] = if n as usize <= few.len() {
        &mut few[..n as usize]
    } else {
        many.resize(n as usize, common::Value::default());
        &mut many
    };
    for (i, w) in words.iter_mut().enumerate() {
        // SAFETY: `args` holds `n` words.
        *w = common::Value::from(unsafe { *args.add(i) });
    }
    c.host_calls += 1;
    c.gc_epoch += 1;
    let mut panicked = false;
    let (machine, call) = (c.machine, c.host.call_value);
    // SAFETY: `machine` is the live machine `host` was made for.
    let out = unsafe { call(machine, ctx, callee, words, dicts as u32, &mut panicked) };
    let c = unsafe { &mut *ctx };
    if panicked {
        c.trap = TRAP_PANICKED;
        return unsafe { bail(ctx) };
    }
    out
}

/// A direct call from wasm code to the body with entry id `pc` that has no
/// wasm code of its own: its entry (the interpreter's) on the `n` words at
/// `args`. Returns its first word; a second is in [`NativeCtx::ret_hi`] as
/// for any entry. Bails when there is no such body.
///
/// # Safety
/// `ctx` is the call's live context and `args` holds `n` words
/// (`docs/internals/wasm.md`, "Compiled code").
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_call_pc(
    ctx: *mut NativeCtx,
    pc: u64,
    args: *const u64,
    n: u64,
) -> u64 {
    // SAFETY: as the caller promises.
    unsafe { call_pc(ctx, pc, std::slice::from_raw_parts(args, n as usize)) }
}

/// A call of function value `callee` on the `n` words at `args` from
/// compiled wasm code, as the interpreter's `CallIndirect` makes it: a
/// body the value names runs as a direct call ([`call_pc`]), so a wait or
/// a yield in it parks with the caller's frames; anything else goes
/// through the runtime ([`coil_native_call_value`]).
///
/// # Safety
/// `ctx` is the call's live context and `args` holds `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_call_apply(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    dicts: u64,
) -> u64 {
    // SAFETY: unchanged dispatch, without a caller publication.
    unsafe { call_apply_observed(ctx, callee, args, n, dicts, |_, _| {}) }
}

/// Observe an exact, fully materialized call immediately before call_pc.
/// Resolution, padding, dispatch and fallback remain identical.
///
/// # Safety
/// As for coil_native_call_apply. The observer must not reenter the VM,
/// retain the argument slice or change the context.
pub unsafe fn call_apply_observed(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    dicts: u64,
    observe: impl FnOnce(NativeEntry, &[u64]),
) -> u64 {
    // SAFETY: as this function's.
    unsafe {
        match apply_value(ctx, callee, args, n, dicts) {
            Applied::Value(w) => return w,
            Applied::Call { pc, args: words } => {
                if let Some(e) = entry_of(ctx, pc as u64)
                    && words.len() >= usize::from(e.reads)
                {
                    let mut ws: Vec<u64> = words.iter().map(|v| v.bits()).collect();
                    if ws.len() == usize::from(e.arity) {
                        observe(e, &ws);
                    }
                    ws.resize(ws.len().max(usize::from(e.arity)), 0);
                    return call_pc(ctx, pc as u64, &ws);
                }
            }
            Applied::Other => {}
        }
        coil_native_call_value(ctx, callee, args, n, dicts)
    }
}

/// The first word of a park record of compiled wasm code
/// ([`coil_native_park_frame`]).
pub const PARK_MAGIC: u64 = u64::from_le_bytes(*b"COILPARK");
/// Words of a park record before the frame's own: the magic, the frame's
/// word count, the park site, the body's entry id, the callee's parked
/// state and the function that frees it.
pub const PARK_HEAD: usize = 6;
/// Where a park record holds its park site.
pub const PARK_SITE: usize = 2;

fn park_layout(words: u64) -> std::alloc::Layout {
    std::alloc::Layout::array::<u64>(PARK_HEAD + words as usize).expect("a park record fits")
}

/// Whether `state`, a parked call's, is a park record of compiled wasm
/// code rather than the interpreter's.
///
/// # Safety
/// `state` is null or a parked call's state.
pub unsafe fn is_park_record(state: *const std::ffi::c_void) -> bool {
    !state.is_null() && unsafe { *state.cast::<u64>() } == PARK_MAGIC
}

/// A zeroed park record with room for `words` words of a compiled frame.
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_park_new(words: u64) -> u64 {
    let layout = park_layout(words);
    // SAFETY: the layout has a size.
    let rec = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<u64>();
    if rec.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    // SAFETY: just allocated with room for the head.
    unsafe {
        *rec = PARK_MAGIC;
        *rec.add(1) = words;
    }
    rec as usize as u64
}

/// A compiled frame parks at `site`: its record `rec` ([`coil_native_park_new`],
/// `0`: a new one of `words` words) takes the callee's parked state, if
/// any, and becomes the call's; the frame stores its words past
/// [`PARK_HEAD`] and returns. `pc` is the body's entry id, which its
/// resume checks.
///
/// # Safety
/// `ctx` is the call's live context; `rec` is `0` or a record of `words` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_park_frame(
    ctx: *mut NativeCtx,
    rec: u64,
    words: u64,
    site: u64,
    pc: u64,
) -> u64 {
    let rec = if rec == 0 {
        coil_native_park_new(words)
    } else {
        rec
    };
    let r = rec as usize as *mut u64;
    // SAFETY: as this function's.
    unsafe {
        let c = &mut *ctx;
        *r.add(PARK_SITE) = site;
        *r.add(3) = pc;
        *r.add(4) = std::mem::replace(&mut c.parked, std::ptr::null_mut()) as usize as u64;
        *r.add(5) = c.park_free.take().map_or(0, |f| f as usize as u64);
        c.parked = r.cast();
        c.park_free = Some(free_park_record);
        if c.park != 0 {
            c.park_kind = std::mem::take(&mut c.park);
        }
        c.bail = BAIL_PARKED;
    }
    rec
}

/// Free a park record that will not run again, with the callee's state.
unsafe fn free_park_record(state: *mut std::ffi::c_void) {
    let r = state.cast::<u64>();
    // SAFETY: a record [`coil_native_park_frame`] filled.
    unsafe {
        let callee = *r.add(4) as usize as *mut std::ffi::c_void;
        let free = *r.add(5) as usize;
        if !callee.is_null() && free != 0 {
            let free: unsafe fn(*mut std::ffi::c_void) = std::mem::transmute(free);
            free(callee);
        }
        coil_native_park_drop(r as usize as u64);
    }
}

/// Free park record `rec` alone (its callee's state went on).
///
/// # Safety
/// `rec` is a record of [`coil_native_park_new`] that runs no more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_park_drop(rec: u64) {
    let r = rec as usize as *mut u64;
    // SAFETY: as this function's.
    unsafe { std::alloc::dealloc(r.cast(), park_layout(*r.add(1))) };
}

/// At the entry of compiled body `pc` that may park, when the call
/// resumes: its park record, whose callee's state the call goes on with
/// ([`NativeCtx::resume`] from here on); `0` when the state is the
/// interpreter's (the body ran there, past its stack budget), or when it
/// is another body's (a bail).
///
/// # Safety
/// `ctx` is the call's live context, resuming.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_park_take(ctx: *mut NativeCtx, pc: u64) -> u64 {
    // SAFETY: as this function's.
    unsafe {
        let c = &mut *ctx;
        if !is_park_record(c.resume) {
            return 0;
        }
        let r = c.resume.cast::<u64>();
        if *r.add(3) != pc {
            return bail(ctx);
        }
        c.resume = *r.add(4) as usize as *mut std::ffi::c_void;
        *r.add(4) = 0;
        *r.add(5) = 0;
        r as usize as u64
    }
}

/// At the op a compiled frame parked at, resumed: how it goes on
/// (`RESUME_*`); a close or a cancel arms the unwind.
///
/// # Safety
/// `ctx` is the call's live context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_park_how(ctx: *mut NativeCtx) -> u64 {
    // SAFETY: as this function's.
    unsafe {
        let how = (*ctx).resume_how;
        match how {
            RESUME_CLOSE => raise_close(ctx),
            RESUME_CANCEL => raise_cancel(ctx),
            _ => {}
        }
        how
    }
}

/// The entry of the body with entry id `pc` in the code `ctx` runs.
///
/// # Safety
/// `ctx` is a live context.
pub unsafe fn entry_of(ctx: *const NativeCtx, pc: u64) -> Option<NativeEntry> {
    let c = unsafe { &*ctx };
    if c.code.is_null() {
        None
    } else {
        unsafe { &*c.code }.lookup(pc as usize)
    }
}

/// [`coil_native_call_pc`] on `words`.
///
/// # Safety
/// `ctx` is the call's live context.
pub unsafe fn call_pc(ctx: *mut NativeCtx, pc: u64, words: &[u64]) -> u64 {
    let Some(e) = (unsafe { entry_of(ctx, pc) }) else {
        return unsafe { bail(ctx) };
    };
    let c = unsafe { &mut *ctx };
    let saved = c.entry_data;
    c.entry_data = e.data as u64;
    // SAFETY: the entry runs a body of at most `words.len()` read words.
    let out = unsafe { (e.entry)(ctx, words.as_ptr()) };
    unsafe { (*ctx).entry_data = saved };
    out
}

/// An `int` operation wasm code leaves to the runtime (`op`: [`WASM_INT_MUL`],
/// ...), with the trap its overflow or bad operand gives, as
/// `common::int_arith` makes them on every engine.
///
/// # Safety
/// `ctx` is the call's live context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_int_op(ctx: *mut NativeCtx, op: u64, a: i64, b: i64) -> u64 {
    use common::int_arith::{self as ia, IntTrap};
    let r = match op {
        WASM_INT_MUL => ia::mul(a, b),
        WASM_INT_DIV => ia::div(a, b),
        WASM_INT_REM => ia::rem(a, b),
        WASM_INT_SHL => ia::shl(a, b),
        WASM_INT_SHR => ia::shr(a, b),
        WASM_INT_POW => ia::pow(a, b),
        _ => return unsafe { bail(ctx) },
    };
    match r {
        Ok(v) => v as u64,
        Err(t) => {
            let code = match t {
                IntTrap::Overflow => TRAP_OVERFLOW,
                IntTrap::DivByZero => TRAP_DIV_ZERO,
                IntTrap::NegativeExponent => TRAP_NEGATIVE_EXPONENT,
                IntTrap::ShiftOutOfRange => TRAP_SHIFT,
            };
            // SAFETY: as the caller promises.
            unsafe { coil_native_unwind(ctx, code, NO_SITE) };
            0
        }
    }
}

/// `CowPin` for compiled wasm code: [`cow_pin`].
///
/// # Safety
/// As [`cow_pin`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_pin(ctx: *mut NativeCtx, word: u64) -> u64 {
    unsafe { cow_pin(ctx, word) }
}

/// `CowUnpin` for compiled wasm code: [`cow_unpin`]. Returns `0`.
///
/// # Safety
/// As [`cow_unpin`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_unpin(ctx: *mut NativeCtx, word: u64, saved: u64) -> u64 {
    unsafe { cow_unpin(ctx, word, saved) };
    0
}

/// [`cow_report_mark`] for compiled wasm code: `u64::MAX` when no copy
/// report is on.
///
/// # Safety
/// As [`cow_report_mark`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_mark(ctx: *mut NativeCtx) -> u64 {
    unsafe { cow_report_mark(ctx) }.unwrap_or(u64::MAX)
}

/// [`cow_report_note`] for compiled wasm code, after a copy-on-write op
/// at `site`, of a `mark` that [`coil_native_cow_mark`] gave. Returns `0`.
///
/// # Safety
/// As [`cow_report_note`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cow_note(ctx: *mut NativeCtx, mark: u64, site: u64) -> u64 {
    if mark != u64::MAX {
        unsafe { cow_report_note(ctx, mark, site as u32) };
    }
    0
}

/// [`coil_native_int_op`]'s operations.
pub const WASM_INT_MUL: u64 = 0;
pub const WASM_INT_DIV: u64 = 1;
pub const WASM_INT_REM: u64 = 2;
pub const WASM_INT_SHL: u64 = 3;
pub const WASM_INT_SHR: u64 = 4;
pub const WASM_INT_POW: u64 = 5;

/// `CallIndirect` of a plain function value, entered by native code
/// itself as a direct `CALL` is: a code offset, or a function object with
/// no partial arguments, rest parameter or dictionaries, taking exactly the
/// `n` argument words at `args`. Writes the body's words (the captures,
/// then the arguments) to `out` and returns its entry, which native code
/// calls with this context and `out`. `0`: anything else, which native
/// code passes to [`coil_native_call_value`]. Never collects.
///
/// # Safety
/// `ctx` is the call's live context; `args` holds `n` words; `out` has
/// room for [`FN_ENTRY_WORDS`] words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_fn_entry(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    out: *mut u64,
) -> u64 {
    // SAFETY: as the caller promises.
    unsafe { fn_entry(ctx, callee, args, n, out, false) }
}

/// [`coil_native_fn_entry`] for a call of a two-word result: the entry
/// of the body's two-word twin ([`NativeEntry::twin`]) when it has one,
/// which returns its words as a direct `CALL`'s (`lo`, then
/// [`NativeCtx::ret_hi`]), and `1` in `out[FN_ENTRY_WORDS]`; else the
/// body's own one-word entry and `0` there.
///
/// # Safety
/// As [`coil_native_fn_entry`], with room for one more word at `out`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_fn_entry_pair(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    out: *mut u64,
) -> u64 {
    // SAFETY: as the caller promises.
    unsafe { fn_entry(ctx, callee, args, n, out, true) }
}

#[inline(always)]
unsafe fn fn_entry(
    ctx: *mut NativeCtx,
    callee: u64,
    args: *const u64,
    n: u64,
    out: *mut u64,
    pair: bool,
) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.code.is_null() || c.heap.is_null() || c.machine.is_null() || c.entry_data != 0 {
        return 0;
    }
    // SAFETY: the driver keeps the code for the whole run.
    let code = unsafe { &*c.code };
    let n = n as usize;
    // SAFETY: as the caller promises.
    let given = unsafe { std::slice::from_raw_parts(args, n) };
    if pair {
        // SAFETY: as the caller promises.
        unsafe { *out.add(FN_ENTRY_WORDS) = 0 };
    }
    let words = unsafe { std::slice::from_raw_parts_mut(out, FN_ENTRY_WORDS) };
    // Word copies by hand: a call passes a few words, below what a
    // `memcpy` / `memset` call pays for.
    let (pc, len) = if callee < code.code_len() as u64 {
        // A code offset: a function with nothing captured.
        let Some(w) = words.get_mut(..n) else {
            return 0;
        };
        for (w, v) in w.iter_mut().zip(given) {
            *w = *v;
        }
        (callee as usize, n)
    } else {
        // SAFETY: the context's heap is the machine's.
        let Some(gc) = unsafe { &*c.heap }.fn_at(callee) else {
            return 0;
        };
        let f = gc.as_ref();
        if f.dicts.is_some() || f.filled_mask != 0 || f.is_rest || f.arity as usize != n {
            return 0;
        }
        let caps = f.captures.len();
        if !pair
            && caps == 0
            && crate::memory::Heap::fn_is_immortal(gc)
            && let Some(&word) = code.fast.get(f.entry as usize)
            && word >> FAST_ARITY_SHIFT == n as u64
        {
            c.fn_cache[(callee as usize >> 4) % FN_CACHE_SLOTS] = [callee, word];
        }
        let len = caps + n;
        let Some(w) = words.get_mut(..len) else {
            return 0;
        };
        for (w, v) in w.iter_mut().zip(
            f.captures
                .iter()
                .map(|v| v.bits())
                .chain(given.iter().copied()),
        ) {
            *w = v;
        }
        (f.entry as usize, len)
    };
    let Some(mut entry) = code.entry_ref(pc) else {
        return 0;
    };
    // The twin takes the same words.
    let mut tag = 0;
    if pair
        && entry.twin != 0
        && let Some(twin) = code.entry_ref(entry.twin as usize - 1)
        && twin.ret_words == 2
    {
        entry = twin;
        tag = 1;
    }
    // A generator's body is entered by a resume; a body without machine
    // code by the runtime.
    if entry.generator
        || entry.data != 0
        || len < entry.reads as usize
        || entry.arity as usize > FN_ENTRY_WORDS
    {
        return 0;
    }
    // The words past `len` up to its arity are `0`, as the runtime passes
    // them; words past its arity it does not read.
    for w in words.iter_mut().take(entry.arity as usize).skip(len) {
        *w = 0;
    }
    c.host_calls += 1;
    c.gc_epoch += 1;
    if pair {
        // SAFETY: the caller gave room for the flag past the words.
        unsafe { *out.add(FN_ENTRY_WORDS) = tag };
    }
    entry.entry as usize as u64
}

/// The words [`coil_native_fn_entry`] writes at most.
pub const FN_ENTRY_WORDS: usize = 16;

/// Where [`NativeCode::fast`] keeps an entry's arity.
pub const FAST_ARITY_SHIFT: u32 = 56;

/// `ResumeCoro`: resume a generator ([`NativeHost::resume`]).
///
/// # Safety
///
/// `ctx` is the calling native code's live context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_resume(
    ctx: *mut NativeCtx,
    handle: u64,
    send: u64,
    has_send: u64,
) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    // A resume that cannot run panics here, at native code's own site.
    // SAFETY: the context's heap is the machine's.
    let refused = match unsafe { &*c.heap }.find_object_by_addr(handle) {
        Some(crate::Object::Coroutine(gc)) if gc.as_ref().state == crate::CoroState::Done => {
            Some("resumed after completion")
        }
        Some(crate::Object::Coroutine(gc)) if has_send != 0 && !gc.as_ref().started => {
            Some("cannot send before the first yield")
        }
        Some(crate::Object::Coroutine(_)) => None,
        _ => Some("resumed invalid coroutine handle"),
    };
    if let Some(msg) = refused {
        c.trap = TRAP_MESSAGE;
        // SAFETY: `call` set `message` for the call.
        unsafe { *c.message = msg.to_string() };
        return unsafe { bail(ctx) };
    }
    c.host_calls += 1;
    c.gc_epoch += 1;
    let mut panicked = false;
    let (machine, resume) = (c.machine, c.host.resume);
    let send = (has_send != 0).then_some(send);
    // SAFETY: `machine` is the live machine `host` was made for.
    let out = unsafe { resume(machine, ctx, handle, send, &mut panicked) };
    let c = unsafe { &mut *ctx };
    if panicked {
        c.trap = TRAP_PANICKED;
        return unsafe { bail(ctx) };
    }
    out
}

/// `DoneCoro`: `1` when the generator word finished (a word that is no
/// generator is not).
///
/// # Safety
///
/// `ctx` is a live context with its heap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_coro_done(ctx: *mut NativeCtx, handle: u64) -> u64 {
    // SAFETY: the context's heap is the machine's.
    let heap = unsafe { &*(*ctx).heap };
    u64::from(matches!(
        heap.find_object_by_addr(handle),
        Some(crate::Object::Coroutine(gc)) if gc.as_ref().state == crate::CoroState::Done
    ))
}

/// The standard host natives native code may call straight
/// ([`crate::ffi::NativeFn::direct`]), by id, with their names: the ids are
/// frozen (`common::host`), so code compiled against this table calls the
/// same functions every machine registers.
pub fn direct_host_natives() -> &'static [DirectHost] {
    static TABLE: std::sync::OnceLock<Vec<DirectHost>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        crate::host_natives::build_standard_host_natives(|_, _| {})
            .iter()
            .map(|n| {
                let call = crate::ffi::HostCall::of(n.as_ref());
                DirectHost {
                    name: n.name().to_string(),
                    func: call.func,
                    guarded: call.guarded,
                    collect: call.collect,
                    on_machine: call.on_machine,
                }
            })
            .collect()
    })
}

/// One entry of [`direct_host_natives`] (what [`crate::ffi::HostCall`]
/// says of a standard native, with its name).
pub struct DirectHost {
    pub name: String,
    /// The plain function (`None`: the native needs the runtime).
    pub func: Option<crate::HostValueFn>,
    /// It takes a `Stream` first, which must not be unsent.
    pub guarded: bool,
    /// `gc_collect`: a full collection on the runtime ([`NativeHost::gc`]),
    /// with native code's words rooted around the call.
    pub collect: bool,
    /// An ordinary native that needs the runtime (it may park the task, open
    /// descriptors, ...), a task op, a `region` hook
    /// or the finalizer registry's `gc_register_finalizer`:
    /// native code runs it through a host-call stub
    /// ([`host_stubs`]) in a nested interpreter execution, as a runtime call.
    pub on_machine: bool,
}

/// Arities a host-call stub exists for (the words after the native id).
pub(crate) const HOST_STUB_ARITIES: usize = 16;

/// `HostInvoke` of the direct host native `id` ([`direct_host_natives`])
/// on the `n` words at `args`, constructing enums in `layout`
/// (`common::HOST_ENUM_LAYOUT_*`), as the runtime's direct path does.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `args` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_host(
    ctx: *mut NativeCtx,
    id: u64,
    layout: u64,
    args: *const u64,
    n: u64,
) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let c = unsafe { &mut *ctx };
    // The runtime's table decides what runs: a host may have replaced a
    // native (the compile-time sandbox refuses most of them), and an AOT
    // executable links only the natives its program calls.
    // SAFETY: when set, `natives` is the live runtime's.
    let Some(natives) = (unsafe { c.natives.as_ref() }) else {
        return unsafe { bail(ctx) };
    };
    let Some(host) = natives.host_call(id as usize) else {
        return unsafe { bail(ctx) };
    };
    if heap.watching() {
        crate::realtime::note_host(id as usize);
    }
    if host.collect {
        if c.machine.is_null() {
            return unsafe { bail(ctx) };
        }
        c.host_calls += 1;
        c.gc_epoch += 1;
        let mut panicked = false;
        // SAFETY: `machine` is the live machine `host` was made for.
        let freed = unsafe { (c.host.gc)(c.machine, ctx, &mut panicked) };
        if panicked {
            let c = unsafe { &mut *ctx };
            c.trap = TRAP_PANICKED;
            return unsafe { bail(ctx) };
        }
        return freed;
    }
    let f = match host.func {
        Some(f) if !host.on_machine => f,
        _ if host.on_machine || host.func.is_some() => {
            crate::host_enum::take_pair_tag();
            // SAFETY: `args` holds `n` words.
            let before = if host.writes_words {
                heap.rc_before_all(unsafe {
                    std::slice::from_raw_parts(args.cast::<common::Value>(), n as usize)
                })
            } else {
                Vec::new()
            };
            let out = unsafe { host_invoke(ctx, id, layout, args, n) };
            if !before.is_empty()
                && let Some(heap) = unsafe { crate::native::heap(ctx) }
            {
                heap.rc_after_all(before);
            }
            return match out {
                Some(out) if layout as u32 == common::HOST_ENUM_LAYOUT_PAIR => unsafe {
                    split_pair(ctx, out)
                },
                Some(out) => out,
                None => unsafe { bail(ctx) },
            };
        }
        _ => return unsafe { bail(ctx) },
    };
    if n > 16 {
        return unsafe { bail(ctx) };
    }
    // SAFETY: `args` holds `n` words, and a `Value` is one word.
    let args = unsafe { std::slice::from_raw_parts(args.cast::<common::Value>(), n as usize) };
    if host.guarded
        && args
            .first()
            .is_some_and(|&s| crate::io::is_unsent_stream(heap, s))
    {
        c.trap = TRAP_MESSAGE;
        // SAFETY: `call` set `message` for the call.
        unsafe {
            *c.message = format!(
                "{}: {}",
                natives.get_by_id(id as usize).map_or("?", |n| n.name()),
                crate::io::UNSENT_STREAM_PANIC
            )
        };
        return unsafe { bail(ctx) };
    }
    let live_before = heap.live_object_count();
    let bits = layout as u32;
    let layout = crate::host_enum::HostEnumLayout::from_u32(bits);
    if layout == crate::host_enum::HostEnumLayout::Pair {
        crate::host_enum::take_pair_tag();
    }
    let v = if host.writes_words {
        let before = heap.rc_before_all(args);
        let v = crate::host_enum::in_host_enum_bits(bits, || f(heap, args));
        heap.rc_after_all(before);
        v
    } else {
        crate::host_enum::in_host_enum_bits(bits, || f(heap, args))
    };
    // The runtime checks for a collection once the call returns.
    let made = heap.live_object_count().saturating_sub(live_before) as u64;
    if made != 0 {
        c.allocs += made - 1;
        unsafe { note_alloc(ctx, heap) };
    }
    if layout == crate::host_enum::HostEnumLayout::Pair {
        return unsafe { split_pair(ctx, v.bits()) };
    }
    v.bits()
}

/// A two-word host result ([`common::HOST_ENUM_LAYOUT_PAIR`]): its payload
/// word returned, its tag left in [`NativeCtx::ret_hi`].
///
/// # Safety
/// `ctx` is the call's live [`NativeCtx`].
unsafe fn split_pair(ctx: *mut NativeCtx, word: u64) -> u64 {
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    match crate::host_enum::split_pair_result(heap, common::Value::from(word)) {
        Some((lo, tag)) => {
            unsafe { (*ctx).ret_hi = tag };
            lo
        }
        None => unsafe { bail(ctx) },
    }
}

/// A single handoff from the yielding context. Never dereference the
/// home base here. The engine owns the storage until resume or close.
#[derive(Default)]
pub(crate) struct YieldHomes {
    pub(crate) base: u64,
    pub(crate) mask: u64,
}

impl YieldHomes {
    pub(crate) fn take(ctx: &mut NativeCtx) -> Self {
        Self {
            base: std::mem::take(&mut ctx.gen_homes),
            mask: std::mem::take(&mut ctx.gen_mask),
        }
    }
}

/// Suspend the body with `value`. A heap-parked call takes its homes
/// when its engine returns. A fiber carries them in the yield itself.
///
/// # Safety
/// `ctx` is the yielding generator's live [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_yield(ctx: *mut NativeCtx, value: u64) -> u64 {
    if parks() {
        let c = unsafe { &mut *ctx };
        c.park = PARK_YIELD;
        c.park_word = value;
        return unsafe { bail(ctx) };
    }
    let homes = YieldHomes::take(unsafe { &mut *ctx });
    let send = gen_suspend(homes, value);
    let c = unsafe { &mut *ctx };
    // The words may have moved while it was away.
    c.gc_epoch += 1;
    if GEN_CLOSING.replace(false) {
        // Closed while suspended: unwind from here, as a panic does.
        c.trap = TRAP_CLOSE;
        c.bail = BAIL_PANIC;
        return 0;
    }
    c.ret_hi = u64::from(send.is_none());
    send.unwrap_or_default()
}

thread_local! {
    /// The next generator resume is a close ([`coil_native_yield`]).
    pub(crate) static GEN_CLOSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(not(target_family = "wasm"))]
fn gen_suspend(homes: YieldHomes, value: u64) -> Option<u64> {
    let y = GEN_YIELDER
        .get()
        .cast::<corosensei::Yielder<Option<u64>, (u64, YieldHomes)>>();
    assert!(!y.is_null(), "a yield outside a generator's fiber");
    crate::conservative::note_suspend();
    // SAFETY: the running generator fiber set its yielder.
    unsafe { (*y).suspend((value, homes)) }
}

#[cfg(target_family = "wasm")]
fn gen_suspend(_homes: YieldHomes, _value: u64) -> Option<u64> {
    unreachable!("no generator fibers on wasm")
}

#[cfg(not(target_family = "wasm"))]
thread_local! {
    /// The running generator fiber's yielder.
    pub(crate) static GEN_YIELDER: std::cell::Cell<*const ()> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// A generator's fiber, for a generator whose body is native code: resumes
/// send it a word, a yield gives back the yielded word and its homes,
/// and it returns the body's outcome.
#[cfg(not(target_family = "wasm"))]
pub(crate) type GenCoro =
    corosensei::Coroutine<Option<u64>, (u64, YieldHomes), NativeOutcome, crate::stacks::FiberStack>;

/// The native side of a generator whose body runs natively: owned by its
/// `ObjCoroutine` while it is suspended (`gen_fiber.rs`).
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub struct GenFiber {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) coro: Option<GenCoro>,
    pub(crate) stack_limit: usize,
    /// Its stack's base (highest address), for the tracing collector's
    /// scan ([`crate::conservative`]).
    pub(crate) stack_base: usize,
    pub(crate) yielder: *const (),
    /// The call, where it parks ([`parks`]) instead of holding a fiber.
    pub(crate) call: Option<ParkedCall>,
    /// Its body has `defer`s: a close resumes it to unwind them.
    pub(crate) cleanup: bool,
}

impl Drop for GenFiber {
    fn drop(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        if let Some(coro) = &mut self.coro
            && coro.started()
            && !coro.done()
        {
            // A generator dropped while suspended: its native frames cannot
            // unwind (no unwind tables), so the stack is reclaimed as it is.
            crate::conservative::forget(self.stack_base);
            // SAFETY: nothing runs on the fiber's stack again.
            unsafe { coro.force_reset() };
        }
    }
}

/// An FFI op from native code (`MirInst::Ffi`): opcode byte `op` with
/// `operand` on the `n` words at `args`, on the runtime
/// ([`NativeHost::ffi`]), with the panic rules of a host call.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `args` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi(
    ctx: *mut NativeCtx,
    op: u64,
    operand: u64,
    args: *const u64,
    n: u64,
) -> u64 {
    let ffi = unsafe { (*ctx).host.ffi };
    if op as u8 != common::FFI_OP_CALL {
        return unsafe { host_on_machine(ctx, ffi, op, operand, args, n) };
    }
    // A C callback during the call (a native thunk's) runs in this call's
    // context, as in a direct call's trampoline (#3312); the runtime's call
    // saves and reports the driver's panic flag itself.
    let prev = CB_CTX.replace(ctx);
    let r = unsafe { host_on_machine(ctx, ffi, op, operand, args, n) };
    CB_CTX.set(prev);
    r
}

/// How a direct extern call passes an argument ([`coil_native_ffi_arg`]).
pub const FFI_ARG_CSTR: u64 = 0;
pub const FFI_ARG_CONST_BYTES: u64 = 1;
pub const FFI_ARG_BYTES: u64 = 2;
pub const FFI_ARG_PTR: u64 = 3;
pub const FFI_ARG_FLOATS32: u64 = 4;
/// A `Vec<S>` of an `extern struct` as a packed C array `S *` (#3271): the
/// struct's id in bits 16 to 31 of the kind, its C size from bit 32
/// ([`ffi_arg_structs`]).
pub const FFI_ARG_STRUCTS: u64 = 5;
/// A `Vec` of a sized integer type as a packed C array (#3272): the
/// element tag, with `common::ffi::INTS_CONST` for a `readonly` one, in
/// bits 16 to 31 of the kind.
pub const FFI_ARG_INTS: u64 = 6;
/// A `readonly Vec<string>` as `const char *const *` (#3272).
pub const FFI_ARG_STRINGS: u64 = 7;
/// [`FFI_ARG_STRUCTS`] flag: C gets a `const` pointer, nothing goes back.
pub const FFI_STRUCTS_CONST: u64 = 1 << 9;
/// [`FFI_ARG_STRUCTS`] flag: the word is one record passed by pointer
/// (`readonly S` / `mut S`, #3272), not a `Vec` of them.
pub const FFI_STRUCTS_ONE: u64 = 1 << 10;

/// [`NativeHost::ffi_struct`]'s modes.
pub const FFI_STRUCT_PACK: u8 = 0;
pub const FFI_STRUCT_NEW: u8 = 1;
pub const FFI_STRUCT_INTO: u8 = 2;

/// [`FFI_ARG_STRUCTS`]'s kind for struct `id` of `size` bytes, with
/// [`FFI_STRUCTS_CONST`] / [`FFI_STRUCTS_ONE`] `flags`.
pub const fn ffi_arg_structs(id: u32, size: u32, flags: u64) -> u64 {
    FFI_ARG_STRUCTS | flags | ((id as u64 & 0xFFFF) << 16) | ((size as u64) << 32)
}

/// [`coil_native_ffi_arg`]'s kind bit: another argument of the call is
/// the same word, so a buffer is copied, not lent.
pub const FFI_ARG_SHARED: u64 = 1 << 8;

thread_local! {
    /// The copies the pointer arguments of the direct extern call on this
    /// thread made, until [`coil_native_ffi_done`]. A callback that runs
    /// between the two has copies of its own ([`own_ffi_copies`]).
    static FFI_COPIES: std::cell::RefCell<crate::ffi::DirectCopies> = std::cell::RefCell::new(crate::ffi::DirectCopies::default());
}

/// One argument of a direct extern call as the C pointer it passes, at
/// `out`, as the runtime's call makes it: a `string` as a NUL-terminated
/// copy ([`FFI_ARG_CSTR`]), a byte view or buffer lent in place or copied
/// (unless [`FFI_ARG_SHARED`]: then always copied), a `ptr` word, or an
/// `int` array or tuple as an `int64_t[]` copy. The call's copies live
/// (and are written back) until [`coil_native_ffi_done`]. `0`, with the
/// panic message set and the bail flag up, when it cannot be passed (a
/// string with a NUL byte).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `out` points at a word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi_arg(
    ctx: *mut NativeCtx,
    kind: u64,
    word: u64,
    out: *mut u64,
) -> u64 {
    use crate::ffi::DirectPtr;
    if kind & 0xFF == FFI_ARG_STRUCTS {
        return unsafe { ffi_struct_array_arg(ctx, kind, word, out) };
    }
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    let how = match kind & 0xFF {
        FFI_ARG_CSTR => DirectPtr::CStr,
        FFI_ARG_CONST_BYTES => DirectPtr::ConstBytes,
        FFI_ARG_BYTES => DirectPtr::Bytes,
        FFI_ARG_FLOATS32 => DirectPtr::Floats32,
        FFI_ARG_INTS => DirectPtr::Ints(((kind >> 16) & 0xFFFF) as u32),
        FFI_ARG_STRINGS => DirectPtr::Strings,
        _ => DirectPtr::Ptr,
    };
    let lend = kind & FFI_ARG_SHARED == 0;
    match FFI_COPIES.with_borrow_mut(|c| c.arg(heap, how, common::Value::from(word), lend)) {
        Ok(p) => {
            // SAFETY: the caller passes a word to write.
            unsafe { *out = p };
            1
        }
        Err(e) => {
            FFI_COPIES.with_borrow_mut(|c| c.discard(heap));
            let c = unsafe { &mut *ctx };
            c.trap = TRAP_MESSAGE;
            // SAFETY: `call` set `message` for the call.
            unsafe { *c.message = e.to_string() };
            unsafe { bail(ctx) }
        }
    }
}

/// [`coil_native_ffi_arg`] of a `Vec<S>` of an `extern struct` (#3271):
/// each record packed in the struct's C layout into an array the call
/// keeps until [`coil_native_ffi_done`] writes the elements C changed back.
///
/// # Safety
/// As [`coil_native_ffi_arg`].
unsafe fn ffi_struct_array_arg(ctx: *mut NativeCtx, kind: u64, word: u64, out: *mut u64) -> u64 {
    let id = ((kind >> 16) & 0xFFFF) as u32;
    let size = (kind >> 32) as usize;
    let fail = |ctx: *mut NativeCtx, msg: String| {
        if let Some(heap) = unsafe { heap(ctx) } {
            FFI_COPIES.with_borrow_mut(|c| c.discard(heap));
        }
        let c = unsafe { &mut *ctx };
        c.trap = TRAP_MESSAGE;
        // SAFETY: `call` set `message` for the call.
        unsafe { *c.message = msg };
        unsafe { bail(ctx) }
    };
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    use crate::ffi::StructBack;
    let one = kind & FFI_STRUCTS_ONE != 0;
    let back = match (kind & FFI_STRUCTS_CONST != 0, one) {
        (true, _) => StructBack::Nothing,
        (false, true) => StructBack::Record,
        (false, false) => StructBack::Elements,
    };
    let elements = if one {
        vec![common::Value::from(word)]
    } else {
        match crate::ffi::struct_array_elements(heap, &common::Value::from(word)) {
            Ok(e) => e,
            Err(e) => return fail(ctx, e.to_string()),
        }
    };
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    let mut array = crate::ffi::StructArray::new(word, id, size, elements.len()).with_back(back);
    for (i, e) in elements.iter().enumerate() {
        let at = array.element_mut(i).as_mut_ptr();
        // SAFETY: `machine` is the live machine the host was made for; `at`
        // has the struct's size.
        let packed = e.bits() != 0
            && unsafe { (c.host.ffi_struct)(c.machine, id, e.bits(), at, FFI_STRUCT_PACK) }
                .unwrap_or(0)
                != 0;
        if !packed {
            let what = if one {
                "an extern struct argument".to_string()
            } else {
                format!("element {i} of an extern struct array")
            };
            return fail(ctx, format!("{what} is not a record of its fields"));
        }
    }
    array.packed();
    let p = FFI_COPIES.with_borrow_mut(|copies| copies.struct_array(array));
    // SAFETY: the caller passes a word to write.
    unsafe { *out = p };
    1
}

/// After a direct extern call that passed a pointer: write its copies
/// back and drop them.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi_done(ctx: *mut NativeCtx) {
    // The elements of packed struct arrays C changed, as new records.
    let arrays = FFI_COPIES.with_borrow_mut(|c| c.take_struct_arrays());
    if !arrays.is_empty() {
        let c = unsafe { &mut *ctx };
        if !c.machine.is_null() {
            for mut array in arrays {
                for i in array.changed() {
                    let at = array.element_mut(i).as_mut_ptr();
                    if array.back == crate::ffi::StructBack::Record {
                        // SAFETY: as in `ffi_struct_array_arg`.
                        let _ = unsafe {
                            (c.host.ffi_struct)(
                                c.machine,
                                array.id,
                                array.addr,
                                at,
                                FFI_STRUCT_INTO,
                            )
                        };
                        continue;
                    }
                    // SAFETY: as in `ffi_struct_array_arg`.
                    let Some(record) = (unsafe {
                        (c.host.ffi_struct)(c.machine, array.id, 0, at, FFI_STRUCT_NEW)
                    }) else {
                        continue;
                    };
                    if let Some(heap) = unsafe { heap(ctx) } {
                        crate::ffi::store_struct_element(
                            heap,
                            array.addr,
                            i,
                            common::Value::from(record),
                        );
                    }
                }
            }
        }
    }
    if let Some(heap) = unsafe { heap(ctx) } {
        FFI_COPIES.with_borrow_mut(|c| c.finish(heap));
    }
}

/// A direct extern call's `string` result: a new string of the C string
/// at `ptr` (invalid UTF-8 replaced), or `0` for a null pointer, as the
/// runtime's call makes it.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `ptr` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi_str(ctx: *mut NativeCtx, ptr: u64) -> u64 {
    if ptr == 0 {
        return 0;
    }
    let Some(heap) = (unsafe { heap(ctx) }) else {
        return unsafe { bail(ctx) };
    };
    // SAFETY: C returned a NUL-terminated string.
    let text = unsafe { std::ffi::CStr::from_ptr(ptr as *const std::ffi::c_char) }
        .to_string_lossy()
        .into_owned();
    let s = heap.alloc_string(text);
    unsafe { note_alloc(ctx, heap) };
    s.as_ptr() as *mut u8 as u64
}

/// A direct extern call's struct argument: the record `word` as struct
/// `id`'s C bytes at `buf` (its size, rounded up to a word). `0`, with the
/// panic message set and the bail flag up, when it is not such a record.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `buf` points at the struct's bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi_struct_in(
    ctx: *mut NativeCtx,
    id: u64,
    word: u64,
    buf: *mut u8,
) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    // SAFETY: `machine` is the live machine the host was made for.
    if word != 0
        && unsafe { (c.host.ffi_struct)(c.machine, id as u32, word, buf, FFI_STRUCT_PACK) }
            .unwrap_or(0)
            != 0
    {
        return 1;
    }
    if let Some(heap) = unsafe { heap(ctx) } {
        FFI_COPIES.with_borrow_mut(|c| c.discard(heap));
    }
    let c = unsafe { &mut *ctx };
    c.trap = TRAP_MESSAGE;
    // SAFETY: `call` set `message` for the call.
    unsafe { *c.message = "an extern struct argument is not a record of its fields".to_string() };
    unsafe { bail(ctx) }
}

/// [`NativeHost::callback`]'s ops: a C call begins (the driver's panic
/// flag is saved and cleared; its operand is nothing), ends (the saved flag
/// is the operand; the result says whether a callback panicked), a C
/// callback runs (the body's id and the callback signature), or an `extern
/// fn` (the body's id and its `common::ExportSig` word).
pub const CB_ENTER: u8 = 0;
pub const CB_LEAVE: u8 = 1;
pub const CB_CALL: u8 = 2;
pub const CB_EXPORT: u8 = 3;

thread_local! {
    /// The context of the extern call a C callback on this thread runs
    /// in: the coil frames below it are that call's caller's.
    static CB_CTX: std::cell::Cell<*mut NativeCtx> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// A direct extern call in a program whose C code may call back: before
/// it, from the call's trampoline (which has recorded the frame pointer),
/// make `ctx` the one a callback runs in. Returns what
/// [`coil_native_cb_leave`] takes: the context before (a callback's own
/// extern call nests) and the driver's panic flag.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cb_enter(ctx: *mut NativeCtx) -> u64 {
    let c = unsafe { &mut *ctx };
    // A callback may allocate and collect.
    c.host_calls += 1;
    c.gc_epoch += 1;
    let prev = CB_CTX.replace(ctx);
    let was = if c.machine.is_null() {
        0
    } else {
        unsafe { (c.host.callback)(c.machine, ctx, CB_ENTER, 0, 0, std::ptr::null(), 0) }
    };
    prev as u64 | was
}

/// After [`coil_native_cb_enter`]'s call: put back the context before, and
/// bail (the callback's panic was reported) if a callback panicked.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `saved` is what its enter returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cb_leave(ctx: *mut NativeCtx, saved: u64) -> u64 {
    CB_CTX.set((saved & !1) as *mut NativeCtx);
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return 0;
    }
    if unsafe { (c.host.callback)(c.machine, ctx, CB_LEAVE, saved & 1, 0, std::ptr::null(), 0) }
        != 0
    {
        c.trap = TRAP_PANICKED;
        return unsafe { bail(ctx) };
    }
    0
}

/// A C callback into coil (a native thunk calls it): run body `pc`, of
/// callback signature `aux` (`common::decode_callback_sig`), on the `n` C
/// argument words at `words`, in the context of the extern call it runs
/// in, or on this thread's own runtime when C started the thread
/// ([`crate::foreign`]). Its C result word; `0` after a panic, which the
/// call reports when it returns.
///
/// # Safety
/// `words` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_callback(pc: u64, aux: u64, words: *const u64, n: u64) -> u64 {
    let ctx = CB_CTX.get();
    if ctx.is_null() {
        // C called it on a thread of its own, outside any extern call on
        // this thread: it runs on this thread's own runtime.
        // SAFETY: the thunk passes its `n` argument words.
        let words = if n == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(words, n as usize) }
        };
        return crate::foreign::callback(pc as u32, aux as u32, words);
    }
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return 0;
    }
    own_ffi_copies(|| unsafe {
        (c.host.callback)(c.machine, ctx, CB_CALL, pc, aux, words, n as usize)
    })
}

/// A direct extern call's callback argument whose function is a value
/// (not known where the call is): a C function pointer that runs body
/// `pc` of callback signature `aux` as a compiled thunk does
/// ([`coil_native_callback`]), made once per body and signature and kept.
/// `0`, the call's panic set, when none can be made.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_cb_fn(ctx: *mut NativeCtx, pc: u64, aux: u64) -> u64 {
    type Fns = std::collections::HashMap<(u32, u32), usize>;
    static FNS: std::sync::Mutex<Option<Fns>> = std::sync::Mutex::new(None);
    unsafe fn run(
        _program: *mut std::ffi::c_void,
        pc: u32,
        aux: u32,
        words: *const u64,
        n: usize,
    ) -> u64 {
        // SAFETY: the closure passes its `n` argument words.
        unsafe { coil_native_callback(u64::from(pc), u64::from(aux), words, n as u64) }
    }
    let key = (common::Value::from(pc).as_int() as u32, aux as u32);
    let mut fns = FNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&at) = fns.get_or_insert_with(Fns::default).get(&key) {
        return at as u64;
    }
    match crate::ffi::make_callback(std::ptr::null_mut(), key.0, key.1, run) {
        Ok(closure) => {
            // A thunk lives for the process: C may hold it.
            let at = closure.code_ptr_usize();
            fns.get_or_insert_with(Fns::default).insert(key, at);
            at as u64
        }
        Err(e) => {
            drop(fns);
            let c = unsafe { &mut *ctx };
            c.trap = TRAP_MESSAGE;
            // SAFETY: `call` set `message` for the call.
            unsafe { *c.message = format!("cannot make a C callback: {e}") };
            unsafe { bail(ctx) }
        }
    }
}

/// `f` on this thread's direct extern call copies ([`FFI_COPIES`]).
pub(crate) fn with_ffi_copies<R>(f: impl FnOnce(&mut crate::ffi::DirectCopies) -> R) -> R {
    FFI_COPIES.with_borrow_mut(f)
}

/// `run` with [`FFI_COPIES`] of its own: a callback's extern calls make
/// and write back their copies while the call that C runs it from still
/// holds its own, which it writes back once C returns.
fn own_ffi_copies(run: impl FnOnce() -> u64) -> u64 {
    let outer = FFI_COPIES.take();
    let r = run();
    FFI_COPIES.set(outer);
    r
}

/// An `extern fn`'s C entry: the host application calls the body at `pc`
/// of signature `sig` (a `common::ExportSig` word) on its `n` argument
/// words (docs/internals/embedding.md). Inside a C call Coil made it runs
/// on that call's driver, as a callback does; otherwise on the runtime
/// attached to this thread ([`crate::embed`]). With neither, or while that
/// runtime is in a call this one did not come from, it does nothing and
/// returns `0`, and `coil_last_error` says why.
///
/// # Safety
/// `words` holds `n` argument words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_export(pc: u64, sig: u64, words: *const u64, n: u64) -> u64 {
    let ctx = CB_CTX.get();
    if !ctx.is_null() {
        // SAFETY: the extern call that set it is running on this thread.
        let c = unsafe { &mut *ctx };
        if c.machine.is_null() {
            return 0;
        }
        return own_ffi_copies(|| unsafe {
            (c.host.callback)(c.machine, ctx, CB_EXPORT, pc, sig, words, n as usize)
        });
    }
    let e = crate::embed::attached();
    if e.is_null() {
        crate::embed::set_last_error(
            "a Coil function was called on a thread with no Coil runtime attached (coil_runtime_new, coil_thread_attach)",
        );
        return 0;
    }
    // SAFETY: `coil_thread_attach` takes a live runtime, which the host keeps until `coil_runtime_free` detaches it.
    let e = unsafe { &mut *e };
    if e.busy() {
        crate::embed::set_last_error(
            "a Coil function was called while the runtime ran another call, from outside a C call that call made",
        );
        return 0;
    }
    // SAFETY: the thunk passes its `n` argument words, then its structs' layout ids.
    let words = unsafe { export_words(words, n as usize, sig) };
    e.call_export(pc as u32, sig, words)
}

/// An export's argument words at `words`: its `n` arguments, then a layout
/// id per struct its signature `sig` names (`common::ExportSig`).
///
/// # Safety
/// The C entry of signature `sig` stored them there.
pub(crate) unsafe fn export_words<'a>(words: *const u64, n: usize, sig: u64) -> &'a [u64] {
    let k = common::ExportSig::decode(sig).map_or(0, |s| s.struct_count());
    if n + k == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(words, n + k) }
    }
}

/// A direct call to a variadic C function on x86-64 System V goes through
/// this: the C function's address is the sixth integer argument (`r9`,
/// after zero words), and `al` must bound the vector registers the call
/// uses, which Cranelift does not set. It sets `al` to 8 and jumps to the
/// function, which returns to the caller. The callee reads no integer
/// register past the ones its arguments took.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call() {
    core::arch::naked_asm!("mov r11, r9", "mov al, 8", "jmp r11")
}

/// Only x86-64 System V calls through [`coil_native_va_call`] there.
#[cfg(not(target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call() {
    std::process::abort()
}

/// [`coil_native_va_call`] for a call whose arguments take every integer
/// register: the C function's address is the eighth `double` argument
/// (`xmm7`, after zero words). Eight vector registers are then in use.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call_f() {
    core::arch::naked_asm!("movq r11, xmm7", "mov al, 8", "jmp r11")
}

/// Only x86-64 System V calls through [`coil_native_va_call_f`] there.
#[cfg(not(target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call_f() {
    std::process::abort()
}

/// [`coil_native_va_call`] for a call whose arguments take every integer
/// and vector register: the caller puts the C function's address in the
/// pinned register (`r15`, callee-saved in C, and put back to the context
/// by the caller after the call).
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call_p() {
    core::arch::naked_asm!("mov r11, r15", "mov al, 8", "jmp r11")
}

/// Only x86-64 System V calls through [`coil_native_va_call_p`] there.
#[cfg(not(target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_va_call_p() {
    std::process::abort()
}

/// A direct extern call's struct result: a new record of struct `id`'s C
/// bytes at `buf`.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `buf` points at the struct's bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ffi_struct_out(
    ctx: *mut NativeCtx,
    id: u64,
    buf: *mut u8,
) -> u64 {
    let c = unsafe { &*ctx };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    // SAFETY: `machine` is the live machine the host was made for.
    let Some(w) = (unsafe { (c.host.ffi_struct)(c.machine, id as u32, 0, buf, FFI_STRUCT_NEW) })
    else {
        return unsafe { bail(ctx) };
    };
    if let Some(heap) = unsafe { heap(ctx) } {
        unsafe { note_alloc(ctx, heap) };
    }
    w
}

/// [`coil_native_host`] of an ordinary native that is no plain function:
/// the machine runs it in Rust ([`NativeHost::invoke`]), no interpreted body.
/// `None`: it is no ordinary native.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `args` points at `n` words.
unsafe fn host_invoke(
    ctx: *mut NativeCtx,
    id: u64,
    layout: u64,
    args: *const u64,
    n: u64,
) -> Option<u64> {
    let c = unsafe { &mut *ctx };
    let mut buf = [common::Value::default(); HOST_STUB_ARITIES];
    let words = buf.get_mut(..n as usize)?;
    if c.machine.is_null() || c.heap.is_null() {
        return None;
    }
    for (i, w) in words.iter_mut().enumerate() {
        // SAFETY: `args` holds `n` words.
        *w = common::Value::from(unsafe { *args.add(i) });
    }
    // SAFETY: the context's heap is the machine's.
    let live_before = unsafe { &*c.heap }.live_object_count();
    // A wait lets other tasks run, and they may collect.
    c.gc_epoch += 1;
    let (machine, invoke) = (c.machine, c.host.invoke);
    // SAFETY: `machine` is the live machine `host` was made for.
    let out = unsafe { invoke(machine, ctx, id, layout, words) };
    let c = unsafe { &mut *ctx };
    // A `signal` stop poisoned this call while the host ran (a wait it woke
    // returns early): unwind here, before the caller sees what it returned.
    if crate::thread::stopping()
        && c.stack_limit == crate::thread::CANCELLED_STACK_LIMIT
        && !matches!(out, Some(Invoked::Panic(_)))
    {
        c.trap = TRAP_STACK;
        return Some(unsafe { bail(ctx) });
    }
    match out {
        None => None,
        Some(Invoked::Value(v)) => {
            // SAFETY: as above.
            let heap = unsafe { &*c.heap };
            let made = heap.live_object_count().saturating_sub(live_before) as u64;
            if made != 0 {
                c.allocs += made - 1;
                unsafe { note_alloc(ctx, heap) };
            }
            Some(v)
        }
        Some(Invoked::Panic(msg)) => {
            c.trap = TRAP_MESSAGE;
            // SAFETY: `call` set `message` for the call.
            unsafe { *c.message = msg };
            Some(unsafe { bail(ctx) })
        }
        Some(Invoked::Unwound) => {
            c.trap = TRAP_PANICKED;
            Some(unsafe { bail(ctx) })
        }
    }
}

/// Run a host entry on the machine, with the panic rules of a call.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `args` points at `n` words.
unsafe fn host_on_machine(
    ctx: *mut NativeCtx,
    host: MachineHostFn,
    id: u64,
    layout: u64,
    args: *const u64,
    n: u64,
) -> u64 {
    let c = unsafe { &mut *ctx };
    let mut buf = [common::Value::default(); HOST_STUB_ARITIES];
    // An extern call through the runtime may pass more words.
    let mut more = Vec::new();
    let words = match buf.get_mut(..n as usize) {
        Some(words) => words,
        None if n as usize <= common::FFI_CALL_MAX_WORDS => {
            more.resize(n as usize, common::Value::default());
            &mut more[..]
        }
        None => return unsafe { bail(ctx) },
    };
    if c.machine.is_null() {
        return unsafe { bail(ctx) };
    }
    for (i, w) in words.iter_mut().enumerate() {
        // SAFETY: `args` holds `n` words.
        *w = common::Value::from(unsafe { *args.add(i) });
    }
    // It may allocate (the call reports `allocated`).
    c.host_calls += 1;
    c.gc_epoch += 1;
    let mut panicked = false;
    let machine = c.machine;
    // SAFETY: `machine` is the live machine `host` was made for.
    let out = unsafe { host(machine, ctx, id, layout, words, &mut panicked) };
    let c = unsafe { &mut *ctx };
    let Some(out) = out else {
        // Nothing ran.
        return unsafe { bail(ctx) };
    };
    if panicked {
        c.trap = TRAP_PANICKED;
        return unsafe { bail(ctx) };
    }
    out
}

/// A frame with `defer`s on its way out: after a panic, keep its
/// cleanup pad `func` and a copy of its `n` homes at `homes` for the
/// runtime to run ([`NativeCtx::pads`]).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `homes` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_defer(
    ctx: *mut NativeCtx,
    func: u64,
    homes: *const u64,
    n: u64,
) {
    if func == 0 {
        return;
    }
    // SAFETY: the backend passes a function with the `NativePadFn` ABI.
    let func = unsafe { std::mem::transmute::<usize, NativePadFn>(func as usize) };
    // SAFETY: as this function's.
    unsafe { defer_pad(ctx, func, 0, homes, n) };
}

/// [`coil_native_defer`] of a pad that reads `data` from
/// [`NativeCtx::entry_data`].
///
/// # Safety
/// As [`coil_native_defer`].
pub unsafe fn defer_pad(
    ctx: *mut NativeCtx,
    func: NativePadFn,
    data: usize,
    homes: *const u64,
    n: u64,
) {
    let c = unsafe { &mut *ctx };
    if c.bail != BAIL_PANIC || c.pads.is_null() {
        return;
    }
    // SAFETY: `homes` holds `n` words.
    let homes = (0..n as usize).map(|i| unsafe { *homes.add(i) }).collect();
    unsafe { (*c.pads).push(NativePad { func, homes, data }) };
}

/// Run the cleanup pads of a native panic, innermost first, on `env`'s
/// machine.
pub(crate) fn run_pads(
    pads: Vec<NativePad>,
    env: &NativeEnv,
    on_panic: &mut dyn FnMut(NativePanic),
) {
    let marker = 0u8;
    let sp = std::ptr::addr_of!(marker) as u64;
    for pad in &pads {
        let mut ctx = unsafe { NativeCtx::with_heap(stack_limit_at(sp), env.heap) };
        ctx.machine = env.machine;
        ctx.host = env.host;
        ctx.fuel = env.fuel;
        ctx.natives = env.natives;
        ctx.probes = env.probes;
        ctx.strings = env.strings;
        ctx.string_cache = env.string_cache;
        ctx.strings_len = env.strings_len as u64;
        ctx.has_finalizers = u64::from(env.has_finalizers);
        ctx.statics = env.statics;
        ctx.statics_len = env.statics_len as u64;
        // A pad's calls reach the program's other bodies as any call's do
        // (compiled wasm code's calls of interpreted ones, `call_pc`).
        ctx.code = env.code;
        let mut trace = Vec::new();
        ctx.trace = &mut trace;
        let mut message = String::new();
        ctx.message = &mut message;
        let mut inner = Vec::new();
        ctx.pads = &mut inner;
        ctx.entry_data = pad.data as u64;
        // SAFETY: the backend compiled `func` as this frame's pad.
        let _ = unsafe { (pad.func)(&mut ctx, pad.homes.as_ptr()) };
        if ctx.bail == BAIL_PANIC {
            on_panic(NativePanic {
                code: ctx.trap,
                trace,
                message,
                pads: inner,
            });
        }
    }
}

/// Before native code calls the body at `pc` on `word`: whether to make
/// the call (`0`: a `drop` that ran already).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_claim(ctx: *mut NativeCtx, pc: u64, word: u64) -> u64 {
    let c = unsafe { &mut *ctx };
    if c.machine.is_null() {
        return 1;
    }
    // SAFETY: `machine` is the live machine `host` was made for.
    let got = unsafe { (c.host.claim)(c.machine, pc as u32, word) };
    u64::from(got != 0)
}

/// `Panic` of the string `msg`: a native panic with that message,
/// [`TRAP_EXPLICIT`] for an explicit `panic` (`explicit` not zero), else
/// [`TRAP_MESSAGE`], a compiler-made check's, which reports its call stack
/// (#2859).
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `msg` is a heap word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_panic(ctx: *mut NativeCtx, msg: u64, explicit: u64) -> u64 {
    let c = unsafe { &mut *ctx };
    if let Some(crate::memory::Object::String(gc)) = object(msg) {
        c.trap = if explicit != 0 {
            TRAP_EXPLICIT
        } else {
            TRAP_MESSAGE
        };
        // SAFETY: `call` set `message` for the call.
        unsafe { *c.message = gc.as_ref().data.as_str().to_string() };
    }
    unsafe { bail(ctx) }
}

/// `float %`.
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_fmod(a: f64, b: f64) -> f64 {
    a % b
}

/// `float **`.
#[unsafe(no_mangle)]
pub extern "C" fn coil_native_powf(a: f64, b: f64) -> f64 {
    a.powf(b)
}

/// `int **` (`common::int_arith::pow`): the power goes to `out`; returns
/// `0`, or the trap code of its failure.
///
/// # Safety
///
/// `out` is a writable slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_ipow(a: i64, b: i64, out: *mut i64) -> i64 {
    match common::int_arith::pow(a, b) {
        Ok(v) => {
            // SAFETY: native code passes a slot of its frame.
            unsafe { *out = v };
            0
        }
        Err(common::int_arith::IntTrap::NegativeExponent) => TRAP_NEGATIVE_EXPONENT as i64,
        Err(_) => TRAP_OVERFLOW as i64,
    }
}

/// `VScan` / `VLoop` ops native code ran ([`coil_native_vector`]), for
/// `COIL_NATIVE_STATS`.
pub static VECTOR_OPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A `ByteScan` or `VecLoop` native code cannot reduce to lane code, run
/// by the runtime's lane kernels (`lanes_on_frame`). `kind` bit 0: a
/// loop (else a scan). `body` holds `nbody`
/// words `opcode | operand << 32`, `slots` the frame's `nslots` words.
/// Returns a scan's stop; a trap panics with the runtime's message.
///
/// # Safety
/// `ctx` is the call's [`NativeCtx`]; `body` and `slots` point at
/// `nbody` and `nslots` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_vector(
    ctx: *mut NativeCtx,
    kind: u64,
    flags: u64,
    body: *const u64,
    nbody: u64,
    slots: *mut u64,
    nslots: u64,
    from: u64,
    bound: u64,
) -> u64 {
    let c = unsafe { &mut *ctx };
    // A hit-dense scan re-enters here once per hit, so decode only the
    // `nbody` words (no 128-word fill per call).
    let mut words = [std::mem::MaybeUninit::<common::LaneWord>::uninit(); 128];
    let n = nbody as usize;
    if n > words.len() || c.heap.is_null() {
        return unsafe { bail(ctx) };
    }
    for (i, w) in words[..n].iter_mut().enumerate() {
        // SAFETY: `body` holds `nbody` words.
        let Some(word) = common::LaneWord::from_bits(unsafe { *body.add(i) }) else {
            return unsafe { bail(ctx) };
        };
        w.write(word);
    }
    // SAFETY: the loop above wrote the first `n` words.
    let code: &[common::LaneWord] = unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), n) };
    // SAFETY: `slots` holds `nslots` words.
    let frame = unsafe { std::slice::from_raw_parts_mut(slots, nslots as usize) };
    // SAFETY: `call` set `heap` to the machine's live heap.
    let heap = unsafe { &mut *c.heap };
    let scan = kind & 1 == 0;
    // The loop's arrays: what it pushes and stores counts once it ends. A
    // scan (`vscan` takes the heap and the frame read-only) changes no count.
    // SAFETY: a `Value` is one word (no copy of the frame per call).
    let before = if scan {
        Vec::new()
    } else {
        heap.rc_before_all(unsafe {
            std::slice::from_raw_parts(frame.as_ptr().cast::<common::Value>(), frame.len())
        })
    };
    let stop = kind & common::simd::VECTOR_LOOP_STOP != 0;
    let out = crate::lanes::lanes_on_frame(
        heap,
        scan,
        stop,
        flags as u8,
        code,
        frame,
        from as i64,
        bound as i64,
    );
    heap.rc_after_all(before);
    match out {
        Ok(p) => {
            VECTOR_OPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            p as u64
        }
        Err(msg) => {
            let c = unsafe { &mut *ctx };
            c.trap = TRAP_MESSAGE;
            // SAFETY: `call` set `message` for the call.
            unsafe { *c.message = msg.to_string() };
            unsafe { bail(ctx) }
        }
    }
}

/// Every runtime helper native code calls, by symbol name: the JIT binds
/// them, an AOT object imports them (the runtime library exports them
/// under these names).
pub fn helper_symbols() -> &'static [(&'static str, *const u8)] {
    struct Table([(&'static str, *const u8); HELPERS]);
    // SAFETY: function addresses, read-only.
    unsafe impl Sync for Table {}
    static TABLE: Table = Table([
        ("coil_native_fmod", coil_native_fmod as *const u8),
        ("coil_native_powf", coil_native_powf as *const u8),
        ("coil_native_ipow", coil_native_ipow as *const u8),
        ("coil_native_index", coil_native_index as *const u8),
        ("coil_native_len", coil_native_len as *const u8),
        (
            "coil_native_product_load",
            coil_native_product_load as *const u8,
        ),
        (
            "coil_native_store_index",
            coil_native_store_index as *const u8,
        ),
        ("coil_native_set_field", coil_native_set_field as *const u8),
        ("coil_native_view", coil_native_view as *const u8),
        ("coil_native_str_view", coil_native_str_view as *const u8),
        (
            "coil_native_map_str_eq",
            coil_native_map_str_eq as *const u8,
        ),
        ("coil_native_fn_entry", coil_native_fn_entry as *const u8),
        (
            "coil_native_fn_entry_pair",
            coil_native_fn_entry_pair as *const u8,
        ),
        ("coil_native_cow", coil_native_cow as *const u8),
        ("coil_native_cow_field", coil_native_cow_field as *const u8),
        ("coil_native_cow_index", coil_native_cow_index as *const u8),
        ("coil_native_rc", coil_native_rc as *const u8),
        ("coil_native_rc_reuse", coil_native_rc_reuse as *const u8),
        ("coil_native_rc_take", coil_native_rc_take as *const u8),
        (
            "coil_native_offer_slot",
            coil_native_offer_slot as *const u8,
        ),
        ("coil_native_alloc", coil_native_alloc as *const u8),
        (
            "coil_native_array_push",
            coil_native_array_push as *const u8,
        ),
        (
            "coil_native_array_reserve",
            coil_native_array_reserve as *const u8,
        ),
        (
            "coil_native_lane_index",
            coil_native_lane_index as *const u8,
        ),
        (
            "coil_native_lane_store",
            coil_native_lane_store as *const u8,
        ),
        ("coil_native_lane_push", coil_native_lane_push as *const u8),
        (
            "coil_native_lanes_to_words",
            coil_native_lanes_to_words as *const u8,
        ),
        (
            "coil_native_lane_index_wide",
            coil_native_lane_index_wide as *const u8,
        ),
        (
            "coil_native_lane_store_wide",
            coil_native_lane_store_wide as *const u8,
        ),
        (
            "coil_native_lane_push_wide",
            coil_native_lane_push_wide as *const u8,
        ),
        ("coil_native_lane_view", coil_native_lane_view as *const u8),
        ("coil_native_probe", coil_native_probe as *const u8),
        (
            "coil_native_free_early",
            coil_native_free_early as *const u8,
        ),
        ("coil_native_stringify", coil_native_stringify as *const u8),
        ("coil_native_eq", coil_native_eq as *const u8),
        ("coil_native_str_eq", coil_native_str_eq as *const u8),
        ("coil_native_string", coil_native_string as *const u8),
        ("coil_native_enum_tag", coil_native_enum_tag as *const u8),
        ("coil_native_unwind", coil_native_unwind as *const u8),
        ("coil_native_print", coil_native_print as *const u8),
        ("coil_native_host", coil_native_host as *const u8),
        (
            "coil_native_call_value",
            coil_native_call_value as *const u8,
        ),
        ("coil_native_resume", coil_native_resume as *const u8),
        ("coil_native_coro_done", coil_native_coro_done as *const u8),
        ("coil_native_yield", coil_native_yield as *const u8),
        ("coil_native_ffi", coil_native_ffi as *const u8),
        ("coil_native_ffi_arg", coil_native_ffi_arg as *const u8),
        ("coil_native_ffi_done", coil_native_ffi_done as *const u8),
        ("coil_native_ffi_str", coil_native_ffi_str as *const u8),
        (
            "coil_native_ffi_struct_in",
            coil_native_ffi_struct_in as *const u8,
        ),
        (
            "coil_native_ffi_struct_out",
            coil_native_ffi_struct_out as *const u8,
        ),
        ("coil_native_cb_enter", coil_native_cb_enter as *const u8),
        ("coil_native_cb_leave", coil_native_cb_leave as *const u8),
        ("coil_native_callback", coil_native_callback as *const u8),
        ("coil_native_cb_fn", coil_native_cb_fn as *const u8),
        ("coil_native_export", coil_native_export as *const u8),
        ("coil_native_va_call", coil_native_va_call as *const u8),
        ("coil_native_va_call_f", coil_native_va_call_f as *const u8),
        ("coil_native_va_call_p", coil_native_va_call_p as *const u8),
        ("coil_native_defer", coil_native_defer as *const u8),
        ("coil_native_claim", coil_native_claim as *const u8),
        ("coil_native_collect", coil_native_collect as *const u8),
        ("coil_native_panic", coil_native_panic as *const u8),
        ("coil_native_vector", coil_native_vector as *const u8),
    ]);
    &TABLE.0
}

const HELPERS: usize = 64;

#[cfg(test)]
mod pin_tests {
    use super::*;

    /// A function value that captures and fills nothing is one shared
    /// object, so a lambda evaluated on every loop pass allocates once.
    #[test]
    fn a_capture_free_fn_value_is_allocated_once() {
        let mut heap = crate::memory::Heap::default();
        let mut ctx = NativeCtx::new(0);
        ctx.heap = &mut heap;
        // Arity 1 in the operand's third byte; the only word is the mask.
        let extra = 7 | (1u64 << 16) << 32;
        let mask = [0u64];
        // SAFETY: `ctx` names a live heap; one word is passed.
        let (a, b) = unsafe {
            (
                coil_native_alloc(&mut ctx, ALLOC_FN, mask.as_ptr(), 1, extra),
                coil_native_alloc(&mut ctx, ALLOC_FN, mask.as_ptr(), 1, extra),
            )
        };
        assert_ne!(a, 0);
        assert_eq!(a, b, "both evaluations name one object");
        // A capture is its own object each time.
        let words = [5u64, 0];
        // SAFETY: as above, two words.
        let (c, d) = unsafe {
            (
                coil_native_alloc(&mut ctx, ALLOC_FN, words.as_ptr(), 2, extra),
                coil_native_alloc(&mut ctx, ALLOC_FN, words.as_ptr(), 2, extra),
            )
        };
        assert!(c != d && c != a);
    }

    /// A callback argument's C pointer made at run time
    /// ([`coil_native_cb_fn`]): one per body and signature, kept.
    #[test]
    fn a_run_time_callback_pointer_is_made_once_per_body() {
        let mut ctx = NativeCtx::new(0);
        let aux = u64::from(
            common::encode_callback_sig(&[common::tag::INT], common::tag::INT).expect("signature"),
        );
        // SAFETY: `ctx` is a live context; no C code calls the pointers.
        let (a, b, c) = unsafe {
            (
                coil_native_cb_fn(&mut ctx, 7, aux),
                coil_native_cb_fn(&mut ctx, 7, aux),
                coil_native_cb_fn(&mut ctx, 8, aux),
            )
        };
        assert_ne!(a, 0);
        assert_eq!(a, b, "one pointer per body and signature");
        assert!(c != 0 && c != a);
    }

    /// The interpreter's `CowPin` / `CowUnpin` ([`cow_pin`], [`cow_unpin`]):
    /// the pin nests, and a share between them copies.
    #[test]
    fn the_pin_helpers_nest_and_a_pinned_share_copies() {
        let mut heap = crate::memory::Heap::default();
        let (obj, _) = heap.alloc(
            crate::memory::ObjInstance::with_slots(5, vec![common::Value::from(1i64)]),
            crate::memory::Object::Instance,
        );
        let mut ctx = NativeCtx::new(0);
        ctx.heap = &mut heap;
        let w = obj.addr();
        // SAFETY: `ctx` names a live heap; `w` is one of its objects.
        unsafe {
            let outer = cow_pin(&mut ctx, w);
            let inner = cow_pin(&mut ctx, w);
            assert_eq!((outer, inner), (0, 1));
            let copy = coil_native_cow(&mut ctx, w, 0);
            assert_ne!(copy, w, "a share of a pinned object copies it");
            assert!(!obj.is_shared());
            cow_unpin(&mut ctx, w, inner);
            assert!(obj.is_pinned(), "an inner unpin leaves the outer pin");
            cow_unpin(&mut ctx, w, outer);
            assert!(!obj.is_pinned());
            assert_eq!(
                coil_native_cow(&mut ctx, w, 0),
                w,
                "unpinned, a share marks it"
            );
            assert!(obj.is_shared());
            assert_eq!(cow_pin(&mut ctx, 0), 0, "no object: no pin");
        }
    }
}
