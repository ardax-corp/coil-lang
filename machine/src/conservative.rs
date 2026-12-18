//! Conservative roots for the tracing collector (`docs/internals/memory-strategy.md`,
//! step 5, decision 6): native code keeps no map of the words its frames
//! hold, so every word of every machine stack the program's code is
//! running or suspended on is taken as a root, and so are the registers
//! the collecting thread's callers keep words in.
//!
//! A stack is a span from the lowest address in use to its base (stacks
//! grow down). The running thread's stacks form a chain: its own stack, then
//! each fiber (a task's, a generator's, the deep stack) it switched into,
//! innermost last ([`enter`], [`leave`]); a stack it left for an inner one
//! is in use down to where it left it. A fiber that suspends
//! ([`note_suspend`]) keeps its span in a table every thread's collection
//! reads, until it runs again or goes ([`forget`]).
//!
//! Interpreted code keeps its registers in heap buffers: the interpreter
//! names each running or parked activation's ([`register_words`]), and
//! those words are roots too.
//!
//! Only a program of a tracing strategy pays for any of this: [`on`] is
//! set once, by the heap that takes the strategy, and every hook here is
//! one relaxed load until then.

// wasm parks frames instead of switching stacks: no fiber hook is called,
// and there are no registers to spill.
#![cfg_attr(target_family = "wasm", allow(dead_code, unused_mut))]

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

static ON: AtomicBool = AtomicBool::new(false);

/// Keep the spans and buffers: the program's strategy traces.
pub(crate) fn turn_on() {
    ON.store(true, Ordering::Relaxed);
}

/// Whether the program's strategy traces, so the hooks keep their spans.
#[inline]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

thread_local! {
    /// The stacks this thread runs on: `(base, left_at)`, innermost last.
    /// `left_at` is where the thread was in that stack when it switched to
    /// the next one (`0` for the innermost, which is in use down to the
    /// collector's own frame).
    static CHAIN: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Suspended fibers' stacks, by base: where each was when it suspended.
static SUSPENDED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Word buffers the interpreter keeps registers in: the base of the stack
/// the activation that owns each runs on, and the address of its `Vec`
/// (which stays put while registered). A collection reads the buffers of
/// its own thread's stacks and of suspended fibers only: those of another
/// running thread change under it (and hold no word of its heap).
static WORDS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// An address in the caller's frame: where its stack is in use down to,
/// near enough (the scan starts a little below it).
#[inline(always)]
fn here() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// The calling thread switches onto the fiber stack whose base is `base`.
///
/// The chain is kept whether or not a strategy traces: a process may start
/// tracing while a thread is inside a fiber (a test harness runs programs
/// of every strategy on one reactor), and a collection on that thread must
/// still know which stack it runs on, or its scan runs off the fiber's
/// stack.
pub(crate) fn enter(base: usize) {
    let at = here();
    if on() {
        SUSPENDED.lock().retain(|&(b, _)| b != base);
    }
    CHAIN.with_borrow_mut(|c| {
        if c.is_empty() {
            c.push((thread_stack_base(), 0));
        }
        if let Some(top) = c.last_mut() {
            top.1 = at;
        }
        c.push((base, 0));
    });
}

/// The calling thread is back from the innermost fiber stack it entered
/// (kept whether or not a strategy traces, as [`enter`]).
pub(crate) fn leave() {
    CHAIN.with_borrow_mut(|c| {
        c.pop();
        if let Some(top) = c.last_mut() {
            top.1 = 0;
        }
    });
}

/// The fiber the calling thread runs on suspends: its stack is in use down
/// to here until it runs again.
pub(crate) fn note_suspend() {
    if !on() {
        return;
    }
    let at = here();
    let Some(base) = CHAIN.with_borrow(|c| c.last().map(|t| t.0)) else {
        return;
    };
    let mut s = SUSPENDED.lock();
    s.retain(|&(b, _)| b != base);
    s.push((base, at));
}

thread_local! {
    /// The stack base of the task fiber this thread runs, `0` outside one.
    static TASK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The calling thread switches onto the task fiber whose stack's base is
/// `base` ([`enter`]). Returns the task it ran before, for
/// [`leave_task`].
pub(crate) fn enter_task(base: usize) -> usize {
    enter(base);
    TASK.replace(base)
}

/// The calling thread is back from the task fiber it entered
/// ([`leave`]); `outer` is what [`enter_task`] returned.
pub(crate) fn leave_task(outer: usize) {
    leave();
    TASK.set(outer);
}

/// The fiber stacks a waiting task suspends with, past its own: the
/// generators it runs inside ([`suspend_task`]).
#[derive(Default)]
pub(crate) struct Inner {
    /// Where the task's own stack was left for the first generator.
    task_left: usize,
    /// The generators' chain entries, outermost first.
    stacks: Vec<(usize, usize)>,
}

/// The running task waits: its fiber suspends, and with it every
/// generator fiber it entered since (a wait inside a generator suspends
/// the generator too). Each of those stacks is in use down to where it was
/// left until the task runs again; the thread goes back to the stack the
/// task was entered from. [`resume_task`] undoes this once the task runs.
pub(crate) fn suspend_task() -> Inner {
    let base = TASK.get();
    if base == 0 {
        return Inner::default();
    }
    let at = here();
    CHAIN.with_borrow_mut(|c| {
        let Some(i) = c.iter().rposition(|t| t.0 == base) else {
            return Inner::default();
        };
        let stacks: Vec<(usize, usize)> = c.drain(i + 1..).collect();
        let task_left = c[i].1;
        if !on() {
            return Inner { task_left, stacks };
        }
        let mut s = SUSPENDED.lock();
        let n = stacks.len();
        let task = (base, if n == 0 { at } else { task_left });
        let inner = stacks
            .iter()
            .enumerate()
            .map(|(k, &(b, left))| (b, if k + 1 == n { at } else { left }));
        for (b, left) in std::iter::once(task).chain(inner) {
            s.retain(|&(sb, _)| sb != b);
            s.push((b, left));
        }
        Inner { task_left, stacks }
    })
}

/// The task [`suspend_task`] suspended runs again (its own stack entered
/// once more): the generators it waited inside are the chain's again.
pub(crate) fn resume_task(inner: Inner) {
    if inner.stacks.is_empty() {
        return;
    }
    if on() {
        SUSPENDED
            .lock()
            .retain(|&(b, _)| !inner.stacks.iter().any(|t| t.0 == b));
    }
    CHAIN.with_borrow_mut(|c| {
        if let Some(top) = c.last_mut() {
            top.1 = inner.task_left;
        }
        let n = inner.stacks.len();
        c.extend(
            inner
                .stacks
                .iter()
                .enumerate()
                .map(|(k, &(b, left))| (b, if k + 1 == n { 0 } else { left })),
        );
    });
}

/// The fiber stack whose base is `base` runs no more (its body is done,
/// or it is dropped suspended).
pub(crate) fn forget(base: usize) {
    if !on() {
        return;
    }
    SUSPENDED.lock().retain(|&(b, _)| b != base);
}

/// Name the word buffer `words` (the interpreter's registers): its words
/// are roots until [`unregister_words`] takes it back. `words` stays put
/// meanwhile.
#[inline]
pub fn register_words(words: *const Vec<u64>) {
    if on() {
        add_words(words);
    }
}

#[inline(never)]
fn add_words(words: *const Vec<u64>) {
    let base = CHAIN
        .with_borrow(|c| c.last().map(|t| t.0))
        .unwrap_or_else(thread_stack_base);
    WORDS.lock().push((base, words as usize));
}

/// Take back a buffer [`register_words`] named.
#[inline]
pub fn unregister_words(words: *const Vec<u64>) {
    if on() {
        remove_words(words);
    }
}

#[inline(never)]
fn remove_words(words: *const Vec<u64>) {
    let mut w = WORDS.lock();
    if let Some(i) = w.iter().rposition(|&(_, p)| p == words as usize) {
        w.swap_remove(i);
    }
}

/// How far below where a stack was left the scan starts: the switch saved
/// the registers of the code that left it in the frames below.
const BELOW: usize = 4096;

fn saved_stack_start(at: usize) -> usize {
    let from = at.saturating_sub(BELOW);
    // Windows commits stacks on demand. Only the extra margin can extend
    // into the moving guard. Query it while the stack is pinned, after the
    // switch has saved its registers, so we keep every newly committed word.
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, VirtualQuery,
        };
        let mut info = MEMORY_BASIC_INFORMATION::default();
        let size = std::mem::size_of_val(&info);
        // SAFETY: VirtualQuery writes only to info. It does not read the
        // stack or clear PAGE_GUARD. Never guess a shorter span on error.
        let written = unsafe { VirtualQuery(from as *const _, &mut info, size) };
        assert_eq!(written, size, "could not query the saved stack");
        assert_eq!(info.State, MEM_COMMIT, "uncommitted saved stack margin");
        if info.Protect & PAGE_GUARD != 0 {
            let end = (info.BaseAddress as usize)
                .checked_add(info.RegionSize)
                .unwrap();
            assert!(end <= at, "stack marker inside the guard");
            return end;
        }
    }
    from
}

#[cfg(all(test, windows))]
#[test]
fn saved_stack_margin_stops_at_the_moving_guard() {
    use corosensei::stack::{DefaultStack, Stack};
    let stack = DefaultStack::new(1024 * 1024).unwrap();
    let top = stack.base().get();
    let low = stack.teb_fields().StackLimit;
    // A new stack has a single usable page above its moving guard.
    // Compare bounds only, without touching or consuming the guard.
    assert!(saved_stack_start(low + 16) == low);
    assert!(saved_stack_start(top) == top - BELOW);
}

thread_local! {
    /// Where the host call that collects was entered ([`from_here`]): the
    /// innermost span's scan starts there, not in the collector's own
    /// frames, below which lie the dead frames of calls that returned
    /// (and their stale words).
    static ENTRY: std::cell::Cell<Option<(usize, [u64; 12])>> = const { std::cell::Cell::new(None) };
}

/// Run `f`, a collection a host call asked for, scanning the calling
/// thread's innermost stack from this frame up: its callers' registers
/// are written out here, before anything below can reuse them.
#[inline(always)]
pub(crate) fn from_here<R>(f: impl FnOnce() -> R) -> R {
    if !on() {
        return f();
    }
    let regs = spill_registers();
    let was = ENTRY.replace(Some((here().min(regs.as_ptr() as usize), regs)));
    let out = f();
    ENTRY.set(was);
    std::hint::black_box(&regs);
    out
}

/// Collect every word the program's code may hold: the calling
/// thread's registers and stacks, every suspended fiber's stack and every
/// named word buffer.
/// The words at addresses in `skip` (the runtime's own state, whose roots
/// the collector takes precisely) are left out.
#[inline(never)]
pub(crate) fn collect_words(
    skip: std::ops::Range<usize>,
    hook: Option<crate::native::SlabFn>,
    out: &mut Vec<u64>,
) {
    let regs = spill_registers();
    out.extend_from_slice(&regs);
    // Where the host call that collects was entered, or the collector's
    // own frame, the spilled registers in it included.
    let at = match ENTRY.get() {
        Some((at, entry)) => {
            out.extend_from_slice(&entry);
            at
        }
        None => here().min(regs.as_ptr() as usize),
    };
    let chain: Vec<(usize, usize)> = CHAIN.with_borrow(|c| {
        if c.is_empty() {
            vec![(thread_stack_base(), 0)]
        } else {
            c.clone()
        }
    });
    let n = chain.len();
    for (i, &(base, left_at)) in chain.iter().enumerate() {
        let from = if i + 1 == n {
            at
        } else {
            saved_stack_start(left_at)
        };
        // SAFETY: the stack is in use from below `from` up to its base.
        unsafe { scan(from, base, &skip, hook, out) };
    }
    // Held to the end: no suspended fiber runs again meanwhile.
    let suspended = SUSPENDED.lock();
    for &(base, at) in suspended.iter() {
        // SAFETY: a suspended fiber's stack is in use from below where it
        // suspended up to its base, and stays so while the table names it.
        unsafe { scan(saved_stack_start(at), base, &skip, hook, out) };
    }
    let ours =
        |base: usize| chain.iter().any(|t| t.0 == base) || suspended.iter().any(|t| t.0 == base);
    for &(_, v) in WORDS.lock().iter().filter(|w| ours(w.0)) {
        // SAFETY: a registered buffer stays put until it is unregistered,
        // and nothing else runs on its stack meanwhile.
        let words = unsafe { &*(v as *const Vec<u64>) };
        out.extend_from_slice(words);
    }
    std::hint::black_box(&regs);
}

/// Every aligned word in `[from, to)` but those in `skip`.
///
/// # Safety
/// The range is mapped and readable.
unsafe fn scan(
    from: usize,
    to: usize,
    skip: &std::ops::Range<usize>,
    hook: Option<crate::native::SlabFn>,
    out: &mut Vec<u64>,
) {
    let capacity = to.saturating_sub(from) / 8;
    if capacity == 0 {
        return;
    }
    // Only native code may directly sample arbitrary stack bytes. An
    // interpreted load would materialize an uninitialized Rust integer.
    let scan = match hook {
        Some(scan @ crate::native::SlabFn::Native(_)) => scan,
        _ => crate::native::SlabFn::Native(crate::native::bootstrap::stack_words),
    };
    let span = [from as u64, to as u64, skip.start as u64, skip.end as u64];
    let start = out.len();
    out.resize(start + capacity, 0);
    // SAFETY: coverage() admits only targets with native bootstrap.
    // The pinned range covers at most capacity complete aligned words.
    let n = unsafe {
        scan.call(
            std::ptr::null(),
            span.as_ptr() as u64,
            out[start..].as_mut_ptr() as u64,
        )
    };
    assert!(n <= capacity as u64);
    out.truncate(start + n as usize);
}

/// The callee-saved registers, which may hold the words of the frames
/// above the collector's: written out where the stack scan can see them
/// too.
#[inline(always)]
fn spill_registers() -> [u64; 12] {
    let mut regs = [0u64; 12];
    #[cfg(target_arch = "x86_64")]
    // SAFETY: only reads registers into `regs`.
    unsafe {
        std::arch::asm!(
            "mov [{r}], rbx",
            "mov [{r} + 8], rbp",
            "mov [{r} + 16], r12",
            "mov [{r} + 24], r13",
            "mov [{r} + 32], r14",
            "mov [{r} + 40], r15",
            "mov [{r} + 48], rsi",
            "mov [{r} + 56], rdi",
            r = in(reg) regs.as_mut_ptr(),
            options(nostack, preserves_flags),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: only reads registers into `regs`.
    unsafe {
        std::arch::asm!(
            "stp x19, x20, [{r}]",
            "stp x21, x22, [{r}, #16]",
            "stp x23, x24, [{r}, #32]",
            "stp x25, x26, [{r}, #48]",
            "stp x27, x28, [{r}, #64]",
            "stp x29, x30, [{r}, #80]",
            r = in(reg) regs.as_mut_ptr(),
            options(nostack, preserves_flags),
        );
    }
    regs
}

#[cfg(any(test, all(target_arch = "wasm32", target_os = "wasi")))]
pub(crate) mod yields;

// Finish all fallible storage acquisition before entering the collector.
// This is host scratch only, never allocated through the managed heap.
#[cfg(any(test, all(target_arch = "wasm32", target_os = "wasi")))]
fn active_buffer(regs: usize, scratch: usize, limit: usize) -> Option<Vec<u64>> {
    let n = regs.checked_add(scratch)?;
    if n > limit {
        return None;
    }
    let mut words = Vec::new();
    words.try_reserve_exact(n).ok()?;
    Some(words)
}

#[cfg(any(test, all(target_arch = "wasm32", target_os = "wasi")))]
fn copy_active(regs: &[u64], scratch: &[u64], limit: usize) -> Option<Vec<u64>> {
    let mut words = active_buffer(regs.len(), scratch.len(), limit)?;
    words.extend_from_slice(regs);
    words.extend_from_slice(scratch);
    Some(words)
}

#[test]
fn active_snapshot_is_all_or_nothing() {
    let regs = [7; 575];
    let scratch = [8, 9];
    let words = copy_active(&regs, &scratch, 577).unwrap();
    assert_eq!(words, [&regs[..], &scratch[..]].concat());
    assert!(copy_active(&regs, &scratch, 576).is_none());
    assert!(active_buffer(usize::MAX, 1, usize::MAX).is_none());
    assert!(active_buffer(usize::MAX, 0, usize::MAX).is_none());
}

// A wide spill is written synchronously by generated Wasm, before any
// host invocation. Never borrow this vector across that invocation.
#[cfg(any(test, all(target_arch = "wasm32", target_os = "wasi")))]
#[derive(Default)]
struct WideSpill {
    words: Vec<u64>,
    pending: Option<(usize, u32)>,
}

#[cfg(any(test, all(target_arch = "wasm32", target_os = "wasi")))]
impl WideSpill {
    fn reserve(&mut self, key: (usize, u32), n: usize, limit: usize) -> Option<*mut u64> {
        self.pending = None;
        let bytes = n.checked_mul(8)?;
        if n == 0 || n > limit || bytes > isize::MAX as usize {
            return None;
        }
        if n > self.words.len() {
            self.words.try_reserve_exact(n - self.words.len()).ok()?;
        }
        self.words.resize(n, 0);
        let ptr = self.words.as_mut_ptr();
        (ptr as usize).checked_add(bytes)?;
        self.pending = Some(key);
        Some(ptr)
    }

    fn take(&mut self, key: (usize, u32), ptr: *const u64, n: usize) -> bool {
        self.pending.take() == Some(key) && ptr == self.words.as_ptr() && n == self.words.len()
    }
}

#[test]
fn wide_spill_requires_the_exact_one_shot_loan() {
    let mut spill = WideSpill::default();
    let key = (1, 2);
    for (other, n) in [((1, 3), 600), ((2, 2), 600), (key, 599)] {
        let ptr = spill.reserve(key, 600, 600).unwrap();
        assert!(!spill.take(other, ptr, n));
        assert!(!spill.take(key, ptr, 600));
    }
    let ptr = spill.reserve(key, 600, 600).unwrap();
    assert!(!spill.take(key, ptr.wrapping_add(1), 600));
    let ptr = spill.reserve(key, 600, 600).unwrap();
    assert!(spill.take(key, ptr, 600));
    assert!(!spill.take(key, ptr, 600));
    let ptr = spill.reserve(key, 600, 600).unwrap();
    assert!(spill.reserve(key, 600, 599).is_none());
    assert!(!spill.take(key, ptr, 600));
    assert!(spill.reserve(key, usize::MAX, usize::MAX).is_none());
    assert!(
        spill
            .reserve(key, isize::MAX as usize / 8 + 1, usize::MAX)
            .is_none()
    );
}

/// One synchronous WASI collection at an approved boundary. Never expose
/// borrowed storage across a host call or reuse it for a later safepoint.
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
pub mod wasi {
    use crate::native::NativeCtx;
    use std::cell::Cell;

    /// Fixed limits for individual compiled spills and parked censuses.
    pub use super::yields::FRAMES;
    pub const WORDS: usize = 512;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Pressure {
        Interpreter,
        Applied,
        Resolved,
        CompiledApply,
        Compiled,
    }

    // This is permission to make a new offer, never a sweep result.
    #[derive(Clone, Copy)]
    pub struct WaitLease {
        scope: crate::task::ScopeId,
        child: Option<crate::task::TaskId>,
        pub(crate) after: u64,
    }

    pub(crate) struct Attempt {
        prior: Option<WaitLease>,
        result: std::rc::Rc<Cell<Option<WaitLease>>>,
    }

    impl Attempt {
        pub(crate) fn bind(
            &self,
            scope: crate::task::ScopeId,
            child: Option<crate::task::TaskId>,
        ) -> Option<WaitLease> {
            let mut lease = self.prior.unwrap_or(WaitLease {
                scope,
                child,
                after: 0,
            });
            if lease.scope != scope || (lease.child.is_some() && lease.child != child) {
                return None;
            }
            lease.child = child;
            Some(lease)
        }

        pub(crate) fn require_fresh(&self, mut lease: WaitLease) {
            // All parked invocations already issued, including nested
            // generator calls, must be replaced. NEXT never wraps.
            lease.after = lease.after.max(NEXT.get());
            self.result.set(Some(lease));
        }

        pub(crate) fn reconciled(&self, lease: WaitLease) {
            self.result.set(Some(lease));
        }
    }

    pub(crate) struct Snapshot {
        ctx: *mut NativeCtx,
        body: usize,
        pub(crate) words: Vec<u64>,
        pub(crate) census_frames: Option<usize>,
        // Sole active entry in a mixed package. Only the independent
        // heap walk may admit its direct yields, never a scheduler census.
        pub(crate) mixed_main: bool,
        // The active closure stack alone. Never authorizes the general
        // generator, direct-wait or pressure paths.
        pub(crate) apply_depth: Option<usize>,
        pub(crate) attempt: Option<Attempt>,
        pub(crate) trigger: Option<Pressure>,
        pub(crate) compiled_chain: bool,
    }

    // A scoped handoff from the running engine to run_call. The generation
    // belongs to exactly one invocation, even when resume reuses addresses.
    enum PartialPark {
        Worker(usize, u64),
        MirLeaf {
            state: usize,
            pc: u32,
            key: u64,
            caller: u64,
        },
        Wait {
            state: usize,
            pc: u32,
            key: u64,
            frames: usize,
            mir: bool,
        },
    }

    pub(crate) struct YieldRoots {
        generation: u64,
        ctx: usize,
        body: usize,
        state: usize,
        homes: (u64, u64),
        pub(crate) wait_arg: Option<i64>,
        pub(crate) mixed_yield: bool,
        pub(crate) delegation: Option<super::yields::Delegation>,
        // Separate from direct yield and direct wait publications.
        inventory: Option<(u64, u64, usize)>,
        // An incomplete chain is never returned by receive (state = 0).
        partial: Option<PartialPark>,
        words: Vec<u64>,
    }

    thread_local! {
        static NEXT: Cell<u64> = const { Cell::new(0) };
        static OFFER: Cell<Option<YieldRoots>> = const { Cell::new(None) };
    }

    // The caller is suspended inside host_resume. A recursive engine
    // invocation, even one with identical code, has a different generation.
    pub(crate) fn caller_generation(ctx: *mut NativeCtx) -> Option<u64> {
        let r = OFFER.take()?;
        let generation = (r.ctx == ctx as usize && r.state == 0).then_some(r.generation);
        OFFER.set(Some(r));
        generation
    }

    pub(crate) fn receive(
        ctx: *mut NativeCtx,
        body: usize,
        invoke: impl FnOnce() -> u64,
    ) -> (u64, u64, Option<Box<YieldRoots>>) {
        let Some(generation) = NEXT.get().checked_add(1) else {
            return (invoke(), 0, None);
        };
        NEXT.set(generation);
        let outer = OFFER.replace(Some(YieldRoots {
            generation,
            ctx: ctx as usize,
            body,
            state: 0,
            homes: (0, 0),
            wait_arg: None,
            mixed_yield: false,
            delegation: None,
            inventory: None,
            partial: None,
            words: Vec::new(),
        }));
        // Native entries cannot unwind through their extern C boundary.
        let out = invoke();
        let roots = OFFER
            .replace(outer)
            .filter(|r| r.generation == generation && r.state != 0);
        (out, generation, roots.map(Box::new))
    }

    /// # Safety
    /// Only a direct yield, condition wait or join may offer its complete
    /// immutable state here, immediately before returning to run_call.
    pub unsafe fn offer(ctx: &NativeCtx, regs: &[u64], scratch: &[u64], wait_arg: Option<i64>) {
        offer_direct(ctx, regs, scratch, wait_arg, false, None);
    }

    /// # Safety
    /// As for offer, after checking a compiled, childless direct yield
    /// record against its generator entry and complete register layout.
    pub unsafe fn offer_compiled_yield(ctx: &NativeCtx, words: &[u64]) {
        offer_direct(ctx, words, &[], None, true, None);
    }

    /// # Safety
    /// The complete compiled generator just yielded the result of
    /// resuming this typed handle. The context owns its live heap.
    pub unsafe fn offer_delegation(ctx: &NativeCtx, words: &[u64], handle: u64) {
        // SAFETY: as in coil_native_coro_done, observe only the current
        // heap. Never retain an object pointer across a resume.
        let Some(heap) = (unsafe { ctx.heap.as_ref() }) else {
            return;
        };
        let Some(crate::Object::Coroutine(gc)) = heap.find_object_by_addr(handle) else {
            return;
        };
        let child = gc.as_ref();
        if child.state != crate::CoroState::Suspended {
            return;
        }
        let Some(call) = child.native.as_ref().and_then(|f| f.call.as_ref()) else {
            return;
        };
        let Some(identity) = call.yield_identity() else {
            return;
        };
        offer_direct(
            ctx,
            words,
            &[],
            None,
            true,
            Some(super::yields::Delegation { handle, identity }),
        );
    }

    /// # Safety
    /// As for offer, after verifying a single direct MIR yield with
    /// inline homes, no retained caller and no external child state.
    pub unsafe fn offer_mir_yield(ctx: &NativeCtx, regs: &[u64], scratch: &[u64]) {
        offer_direct(ctx, regs, scratch, None, true, None);
    }

    fn offer_direct(
        ctx: &NativeCtx,
        regs: &[u64],
        scratch: &[u64],
        wait_arg: Option<i64>,
        mixed_yield: bool,
        delegation: Option<super::yields::Delegation>,
    ) {
        let Some(mut r) = OFFER.take() else { return };
        if r.ctx != std::ptr::from_ref(ctx) as usize
            || r.body != ctx.entry_data as usize
            || r.partial.is_some()
            || r.state != 0
            || regs.len().saturating_add(scratch.len()) > WORDS
        {
            return;
        }
        r.mixed_yield = mixed_yield;
        r.delegation = delegation;
        r.wait_arg = wait_arg;
        r.state = ctx.parked as usize;
        r.homes = (ctx.gen_homes, ctx.gen_mask);
        r.words.reserve_exact(regs.len() + scratch.len());
        r.words.extend_from_slice(regs);
        r.words.extend_from_slice(scratch);
        OFFER.set(Some(r));
    }

    /// # Safety
    /// The just-parked, standalone MIR activation owns every word.
    /// The caller validated every frame and the actual blocking operand.
    /// Do not replace a direct offer or lend this copy to a direct wait.
    pub unsafe fn offer_inventory(
        ctx: &NativeCtx,
        regs: &[u64],
        scratch: &[u64],
        frames: usize,
        operand: u64,
    ) {
        let Some(mut r) = OFFER.take() else { return };
        if super::on()
            && frames != 0
            && frames <= active_limit()
            && r.ctx == std::ptr::from_ref(ctx) as usize
            && r.body == ctx.entry_data as usize
            && r.partial.is_none()
            && r.state == 0
            && !ctx.parked.is_null()
            && matches!(
                ctx.park_kind,
                crate::native::PARK_WAIT | crate::native::PARK_BELOW
            )
            && let Some(copy) = super::copy_active(regs, scratch, active_limit())
        {
            r.state = ctx.parked as usize;
            r.inventory = Some((ctx.park_kind, operand, frames));
            r.words = copy;
        }
        OFFER.set(Some(r));
    }

    /// # Safety
    /// A compiled worker parked at a typed resume, or its outer
    /// zero-argument apply parked around exactly that worker. Copies
    /// are tied to the current run_call generation, never to an address
    /// alone. No intermediate state is a direct wait or a complete offer.
    pub unsafe fn offer_below(ctx: &NativeCtx, words: &[u64], child: usize, handle: Option<u64>) {
        let Some(mut r) = OFFER.take() else { return };
        if r.ctx != std::ptr::from_ref(ctx) as usize
            || r.state != 0
            || ctx.parked.is_null()
            || ctx.park_kind != crate::native::PARK_BELOW
        {
            return;
        }
        match (r.partial, handle) {
            (None, Some(h)) if child == 0 && h != 0 && r.body != ctx.entry_data as usize => {
                let Some(copy) = super::copy_active(words, &[], active_limit()) else {
                    return;
                };
                r.words = copy;
                r.partial = Some(PartialPark::Worker(ctx.parked as usize, h));
            }
            (Some(PartialPark::Worker(state, h)), None)
                if state == child
                    && r.body == ctx.entry_data as usize
                    && state != ctx.parked as usize =>
            {
                let Some(copy) = super::copy_active(words, &r.words, active_limit()) else {
                    return;
                };
                r.words = copy;
                r.partial = None;
                r.state = ctx.parked as usize;
                r.inventory = Some((ctx.park_kind, h, 2));
            }
            _ => return,
        }
        OFFER.set(Some(r));
    }

    /// # Safety
    /// The just-boxed MIR activation owns exactly the compiled condition
    /// leaf offered under its live call record. Neither pointer is followed.
    /// A compiled caller must still take this box before publication.
    pub unsafe fn offer_mir_wait(
        ctx: &NativeCtx,
        words: &[u64],
        pc: u32,
        record: u64,
        child: usize,
        target: u32,
        operand: u64,
    ) {
        let Some(mut r) = OFFER.take() else { return };
        let Some(PartialPark::MirLeaf {
            state,
            pc: leaf,
            key,
            caller,
        }) = r.partial.take()
        else {
            return;
        };
        if r.ctx != std::ptr::from_ref(ctx) as usize
            || r.state != 0
            || ctx.parked.is_null()
            || r.body == 0
            || r.body == ctx.entry_data as usize
            || ctx.park_kind != crate::native::PARK_WAIT
            || state != child
            || state == ctx.parked as usize
            || leaf != target
            || caller != record
            || key != operand
            || words.is_empty()
            || r.words
                .len()
                .checked_add(words.len())
                .is_none_or(|n| n > active_limit())
            || r.words.try_reserve(words.len()).is_err()
        {
            return;
        }
        r.words.extend_from_slice(words);
        r.partial = Some(PartialPark::Wait {
            state: ctx.parked as usize,
            pc,
            key,
            frames: 2,
            mir: true,
        });
        OFFER.set(Some(r));
    }

    /// # Safety
    /// Each call supplies one freshly filled compiled park record, in
    /// unwind order. The leaf has a typed condition key. Every subsequent
    /// direct caller must own the exact previous record and name its body.
    pub unsafe fn offer_wait_frame(
        ctx: &NativeCtx,
        words: &[u64],
        pc: u32,
        child: usize,
        key: Option<u64>,
        generator: bool,
        calls: impl FnOnce(u32, bool) -> bool,
    ) {
        let Some(mut r) = OFFER.take() else { return };
        if r.ctx != std::ptr::from_ref(ctx) as usize
            || r.body == 0
            || r.state != 0
            || ctx.parked.is_null()
            || ctx.park_kind != crate::native::PARK_WAIT
            || generator != (ctx.calls == 0)
        {
            return;
        }
        let state = ctx.parked as usize;
        // A MIR direct call temporarily clears entry_data. A leaf
        // alone cannot authorize a wait, even if its key matches.
        if ctx.entry_data == 0 {
            let Some(key) = key else { return };
            if child != 0 || generator || r.partial.is_some() || words.is_empty() {
                return;
            }
            let Some(copy) = super::copy_active(words, &[], active_limit()) else {
                return;
            };
            r.words = copy;
            r.partial = Some(PartialPark::MirLeaf {
                state,
                pc,
                key,
                caller: ctx.calls,
            });
            OFFER.set(Some(r));
            return;
        }
        if r.body != ctx.entry_data as usize {
            return;
        }
        let (key, frames) = match (r.partial.take(), key) {
            (None, Some(key)) if child == 0 && !generator => (key, 1),
            (
                Some(PartialPark::Wait {
                    state: prev,
                    pc: target,
                    key,
                    frames,
                    mir,
                }),
                None,
            ) if prev == child && prev != state && calls(target, mir) => (key, frames + 1),
            _ => return,
        };
        if words.is_empty()
            || r.words
                .len()
                .checked_add(words.len())
                .is_none_or(|n| n > active_limit())
            || r.words.try_reserve(words.len()).is_err()
        {
            return;
        }
        r.words.extend_from_slice(words);
        if generator {
            r.state = state;
            r.inventory = Some((ctx.park_kind, key, frames));
        } else {
            r.partial = Some(PartialPark::Wait {
                state,
                pc,
                key,
                frames,
                mir: false,
            });
        }
        OFFER.set(Some(r));
    }

    impl YieldRoots {
        pub(crate) fn inventory(&self, kind: u64, operand: u64) -> Option<(usize, &[u64])> {
            let (k, value, frames) = self.inventory?;
            (k == kind && value == operand).then_some((frames, self.words.as_slice()))
        }

        pub(crate) fn identity(&self) -> (u64, usize) {
            (self.generation, self.state)
        }

        pub(crate) fn append(
            &self,
            body: usize,
            view: (u64, u64),
            words: &mut Vec<u64>,
        ) -> Option<()> {
            if self.inventory.is_some()
                || self.body != body
                || self.homes != view
                || words.len().checked_add(self.words.len())? > crate::roots::limit().min(WORDS)
            {
                return None;
            }
            words.extend_from_slice(&self.words);
            if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                let kind = if self.wait_arg.is_some() {
                    "wait"
                } else {
                    "yield"
                };
                eprintln!(
                    "coil roots: wasi {kind} generation={} words={} total={}",
                    self.generation,
                    self.words.len(),
                    words.len()
                );
            }
            Some(())
        }
    }

    thread_local! {
        static ACTIVE: Cell<Option<Snapshot>> = const { Cell::new(None) };
    }

    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            ACTIVE.set(None);
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Source {
        Interpreter,
        Compiled,
        ExplicitCompiledChain,
        MixedMain,
        Applied,
        Mixed,
    }

    thread_local! {
        static WIDE: std::cell::RefCell<super::WideSpill> = Default::default();
    }

    /// Only a complete compiled frame may request this synchronous loan.
    pub fn reserve_spill(ctx: *mut NativeCtx, pc: u32, n: usize) -> *mut u64 {
        let limit = active_limit();
        let slot = WIDE.with_borrow_mut(|s| s.reserve((ctx as usize, pc), n, limit));
        if slot.is_none() && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            let reason = if n > limit { "budget" } else { "reservation" };
            eprintln!("coil roots: wasi wide storage refused reason={reason}");
        }
        slot.unwrap_or(std::ptr::null_mut())
    }

    /// Consume a wide loan before any read, even on a mismatch.
    pub fn take_spill(ctx: *mut NativeCtx, pc: u64, words: *const u64, n: usize) -> bool {
        if n <= WORDS {
            return !words.is_null();
        }
        WIDE.with_borrow_mut(|s| s.take((ctx as usize, pc as u32), words, n))
            && pc <= u64::from(u32::MAX)
    }

    /// Budget for a complete active set, independent of the per-site
    /// scratch capacity. Caller storage is reserved before collection.
    pub fn active_limit() -> usize {
        crate::roots::limit()
    }

    // Only validated direct chains and interpreter activations can use
    // the aggregate budget. Parked owners check both bounds on append.
    fn install(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        scratch: &[u64],
        census_frames: Option<usize>,
        trigger: Option<Pressure>,
        source: Source,
    ) -> Option<Clear> {
        if ACTIVE.take().is_some() || census_frames == Some(0) {
            return None;
        }
        let limit = match (source, census_frames, trigger) {
            (Source::Interpreter, None, _) => return None,
            (Source::Interpreter, Some(_), _)
            | (
                Source::Applied,
                Some(_),
                None | Some(Pressure::Applied | Pressure::CompiledApply | Pressure::Resolved),
            )
            | (Source::ExplicitCompiledChain | Source::MixedMain, _, None)
            | (Source::Compiled, Some(1), None)
            | (Source::Compiled, Some(_), Some(Pressure::Compiled)) => active_limit(),
            _ => {
                if census_frames.is_some_and(|n| n > FRAMES) {
                    return None;
                }
                active_limit().min(WORDS)
            }
        };
        let Some(words) = super::copy_active(regs, scratch, limit) else {
            if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                let reason = match regs.len().checked_add(scratch.len()) {
                    None => "overflow",
                    Some(n) if n > limit => "budget",
                    _ => "reservation",
                };
                eprintln!("coil roots: wasi active storage refused reason={reason}");
            }
            return None;
        };
        let compiled_chain = matches!(
            source,
            Source::ExplicitCompiledChain | Source::MixedMain | Source::Mixed
        );
        let mixed_main = source == Source::MixedMain;
        let (apply_depth, census_frames) = if source == Source::Applied {
            (census_frames, None)
        } else {
            (None, census_frames)
        };
        ACTIVE.set(Some(Snapshot {
            ctx,
            body,
            census_frames,
            mixed_main,
            apply_depth,
            attempt: None,
            trigger,
            compiled_chain,
            words,
        }));
        Some(Clear)
    }

    /// # Safety
    /// Supply the complete contiguous register and home buffer of a
    /// verified direct interpreter chain through main. Invoke only the
    /// matching explicit collection while the activation is suspended.
    pub unsafe fn publish_interpreted(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        frames: usize,
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let _clear = install(
            ctx,
            body,
            regs,
            &[],
            Some(frames),
            None,
            Source::Interpreter,
        );
        invoke()
    }

    /// # Safety
    /// A standalone all-MIR activation validated through each resolved
    /// call, with no outstanding arguments. For this explicit call only.
    pub unsafe fn publish_applied(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        depth: usize,
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let _clear = install(ctx, body, regs, &[], Some(depth), None, Source::Applied);
        invoke()
    }

    /// # Safety
    /// A synchronous, revalidated compiled prefix and its single MIR
    /// closure, including all materialized arguments. Never authorize
    /// another call from this copy, even if park addresses are reused.
    /// Only a committed header edge supplies scratch, including when empty.
    pub unsafe fn publish_resolved<R>(
        ctx: *mut NativeCtx,
        main: usize,
        words: &[u64],
        depth: usize,
        prior: Option<WaitLease>,
        scratch: Option<&[u64]>,
        invoke: impl FnOnce() -> R,
    ) -> (R, Option<WaitLease>) {
        let poll = scratch.map(|_| Pressure::Resolved);
        let Some(_guard) = install(
            ctx,
            main,
            words,
            scratch.unwrap_or_default(),
            Some(depth),
            poll,
            Source::Applied,
        ) else {
            return (invoke(), None);
        };
        let mut snap = ACTIVE.take().expect("freshly installed active snapshot");
        let receipt = std::rc::Rc::new(Cell::new(None));
        snap.attempt = Some(Attempt {
            prior,
            result: receipt.clone(),
        });
        snap.compiled_chain = true;
        ACTIVE.set(Some(snap));
        let result = invoke();
        (result, receipt.get())
    }

    /// # Safety
    /// Publish a complete compiled spill for the matching explicit
    /// collection. Only a fully compiled sole main may supply depth here.
    pub unsafe fn publish(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        census_frames: Option<usize>,
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let _clear = install(ctx, body, regs, &[], census_frames, None, Source::Compiled);
        invoke()
    }

    /// # Safety
    /// Match the entire compiled caller chain to live call records,
    /// including the current spill. Only a fully compiled application
    /// may supply census depth. Drop the guard after this host call.
    pub unsafe fn publish_chain(
        ctx: *mut NativeCtx,
        body: usize,
        callers: &[u64],
        current: &[u64],
        frames: Option<usize>,
    ) -> Option<impl Drop + use<>> {
        install(
            ctx,
            body,
            callers,
            current,
            frames,
            None,
            Source::ExplicitCompiledChain,
        )
    }

    /// # Safety
    /// The spill belongs to the sole compiled entry with no caller. MIR
    /// links both register buffers while running, even across compiled
    /// calls. An unlinked park needs its own proof in the driver's walk.
    pub unsafe fn publish_mixed_main(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let _clear = if super::on() && super::WORDS.lock().is_empty() {
            install(ctx, body, regs, &[], None, None, Source::MixedMain)
        } else {
            ACTIVE.take();
            None
        };
        invoke()
    }

    /// # Safety
    /// The sole MIR entry has no outstanding compiled call, borrowed
    /// arguments or external homes. Match both Vec identities registered
    /// by Activation::link, including empty scratch. No other activation
    /// may be linked. This grants no authority over scheduler owners.
    #[allow(clippy::ptr_arg)] // Registration identifies Vecs, not their allocations.
    pub unsafe fn publish_mir_main(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &Vec<u64>,
        scratch: &Vec<u64>,
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let linked = matches!(super::WORDS.lock().as_slice(), [(base, r), (other, s)]
            if base == other && *r == std::ptr::from_ref(regs) as usize && *s == std::ptr::from_ref(scratch) as usize);
        let _clear = if super::on() && linked && scratch.is_empty() {
            install(ctx, body, regs, scratch, None, None, Source::MixedMain)
        } else {
            ACTIVE.take();
            None
        };
        invoke()
    }

    /// # Safety
    /// As for publish_chain, with the matching MIR entry and its copied
    /// argument also validated. Never certify parked owners on this path.
    pub unsafe fn publish_mixed(
        ctx: *mut NativeCtx,
        main: usize,
        regs: &[u64],
        invoke: impl FnOnce() -> u64,
    ) -> u64 {
        let _clear = install(ctx, main, regs, &[], None, None, Source::Mixed);
        invoke()
    }

    /// # Safety
    /// After the back edge's last move, supply the complete active
    /// chain and its actual depth. Keep the guard only across this poll.
    pub unsafe fn header(
        ctx: *mut NativeCtx,
        body: usize,
        regs: &[u64],
        scratch: &[u64],
        frames: usize,
        trigger: Pressure,
    ) -> Option<impl Drop + use<>> {
        let source = match trigger {
            Pressure::Resolved => return None, // requires a caller receipt
            Pressure::Interpreter => Source::Interpreter,
            Pressure::Compiled => Source::Compiled,
            Pressure::Applied | Pressure::CompiledApply => {
                // SAFETY: the running engine owns this context and heap.
                // Never lend the caller across a pending cleanup. Scheduler
                // releases are separately checked by host_collect.
                let heap = unsafe { ctx.as_ref()?.heap.as_ref()? };
                if heap.drops_due() || heap.slab_remote_frees_due() || crate::memory::orphans_due()
                {
                    return None;
                }
                // Only apply_depth is set. A coroutine requires an
                // independent driver proof for this exact trigger.
                Source::Applied
            }
        };
        install(
            ctx,
            body,
            regs,
            scratch,
            Some(frames),
            Some(trigger),
            source,
        )
    }

    // Explicit collection can run task releases or drops before it
    // traces. A suspended chain cannot lend its words across that work.
    // With a registered callback even an interpreted caller needs
    // a fresh publication after user code could have run.
    pub(crate) fn withdraw_chain(registered: bool) {
        if let Some(snap) = ACTIVE.take()
            && !registered
            && !snap.compiled_chain
            && snap.apply_depth.is_none()
        {
            ACTIVE.set(Some(snap));
        }
    }

    // A scheduled poll cannot span cleanup. Withdraw the matching
    // publication before running an ordinary interpreter safepoint.
    pub(crate) fn withdraw_pressure(ctx: *mut NativeCtx) -> Option<Pressure> {
        let snap = ACTIVE.take()?;
        if snap.ctx == ctx && snap.trigger.is_some() {
            return snap.trigger;
        }
        ACTIVE.set(Some(snap));
        None
    }

    pub(crate) fn take(ctx: *mut NativeCtx, body: usize, pressure: bool) -> Option<Snapshot> {
        let snap = ACTIVE.take()?;
        (snap.ctx == ctx && snap.body == body && snap.trigger.is_some() == pressure).then_some(snap)
    }
}

/// A parked activation has no stack to scan. Its immutable copy is
/// keyed by the box identity, never by a dereferenceable borrowed view.
/// No other thread can revoke or reuse that key while the host owns it.
struct Publication {
    operand: Option<u64>,
    key: usize,
    generation: std::num::NonZeroUsize,
    words: Vec<u64>,
}

struct Registry {
    last: usize,
    entries: Vec<Publication>,
}

static PARKED: Mutex<Registry> = Mutex::new(Registry {
    last: 0,
    entries: Vec::new(),
});

pub struct ParkedWords(usize);

impl ParkedWords {
    /// Publish all registers (including homes), scratch and any pending
    /// send. A failed reservation leaves no partial publication.
    ///
    /// # Safety
    /// The caller owns the unique stable box at `key`, supplies its entire
    /// immutable word set, and revokes the token before moving or freeing it.
    pub unsafe fn publish(
        key: usize,
        regs: &[u64],
        scratch: &[u64],
        send: Option<u64>,
    ) -> Option<Self> {
        // SAFETY: same immutable lease, without an operation witness.
        unsafe { Self::publish_stop(key, regs, scratch, send, None) }
    }

    /// Publish an immutable activation with a checked leaf operand.
    ///
    /// # Safety
    /// Same as publish. A supplied operand must name the actual suspended
    /// resume handle or condition key, including its validated caller chain.
    pub unsafe fn publish_stop(
        key: usize,
        regs: &[u64],
        scratch: &[u64],
        send: Option<u64>,
        operand: Option<u64>,
    ) -> Option<Self> {
        let n = regs
            .len()
            .checked_add(scratch.len())?
            .checked_add(usize::from(send.is_some()))?;
        if key == 0 || regs.is_empty() {
            return None;
        }
        let mut words = Vec::new();
        words.try_reserve_exact(n).ok()?;
        words.extend_from_slice(regs);
        words.extend_from_slice(scratch);
        words.extend(send);
        let mut registry = PARKED.lock();
        registry.entries.try_reserve(1).ok()?;
        assert!(!registry.entries.iter().any(|p| p.key == key));
        // Never reuse a generation, even if the allocator reuses a box.
        // On exhaustion all future publications fail closed.
        registry.last = registry.last.checked_add(1)?;
        let generation = std::num::NonZeroUsize::new(registry.last)?;
        registry.entries.push(Publication {
            operand,
            key,
            generation,
            words,
        });
        Some(Self(key))
    }
}

impl Drop for ParkedWords {
    fn drop(&mut self) {
        let all = &mut PARKED.lock().entries;
        let i = all
            .iter()
            .position(|p| p.key == self.0)
            .expect("published activation");
        all.swap_remove(i);
    }
}

pub(crate) fn stop_operand(key: usize) -> Option<(std::num::NonZeroUsize, u64)> {
    let registry = PARKED.lock();
    let p = registry.entries.iter().find(|p| p.key == key)?;
    Some((p.generation, p.operand?))
}

pub(crate) fn parked_generation(key: usize) -> Option<std::num::NonZeroUsize> {
    PARKED
        .lock()
        .entries
        .iter()
        .find(|p| p.key == key)
        .map(|p| p.generation)
}

/// A status-only wake cannot mutate the exclusively parked activation.
/// Invalidate its blocked receipt before issuing the ready receipt.
pub(crate) fn renew_wait(
    key: usize,
    old: std::num::NonZeroUsize,
) -> Option<std::num::NonZeroUsize> {
    let mut registry = PARKED.lock();
    let i = registry
        .entries
        .iter()
        .position(|p| p.key == key && p.generation == old)?;
    registry.last = registry.last.checked_add(1)?;
    let fresh = std::num::NonZeroUsize::new(registry.last)?;
    registry.entries[i].generation = fresh;
    Some(fresh)
}

/// A condition notification only delivers a scalar status. Both boxes
/// still own their immutable words. Supersede both generations together,
/// preserving the child-before-parent order of the original stops.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn renew_pair(
    [(outer, later), (inner, earlier)]: [(usize, std::num::NonZeroUsize); 2],
) -> Option<(std::num::NonZeroUsize, std::num::NonZeroUsize)> {
    if outer == inner || earlier >= later {
        return None;
    }
    let mut registry = PARKED.lock();
    let find = |key, generation| {
        registry
            .entries
            .iter()
            .position(|p| p.key == key && p.generation == generation)
    };
    let parent = find(outer, later)?;
    let child = find(inner, earlier)?;
    let first = std::num::NonZeroUsize::new(registry.last.checked_add(1)?)?;
    let second = std::num::NonZeroUsize::new(first.get().checked_add(1)?)?;
    registry.last = second.get();
    registry.entries[child].generation = first;
    registry.entries[parent].generation = second;
    Some((second, first))
}

pub(crate) fn append_parked(key: usize, out: &mut Vec<u64>) -> bool {
    let all = &PARKED.lock().entries;
    let Some(p) = all.iter().find(|p| p.key == key) else {
        return false;
    };
    if out.try_reserve(p.words.len()).is_err() {
        return false;
    }
    out.extend_from_slice(&p.words);
    true
}

/// The driver holds every call exclusively. Check the whole batch under
/// one registry lock before exposing even the first activation's words.
pub(crate) fn append_waits(
    keys: &mut [(usize, std::num::NonZeroUsize)],
    out: &mut Vec<u64>,
) -> bool {
    append_publications(keys, out, usize::MAX)
}

pub(crate) fn append_publications(
    keys: &mut [(usize, std::num::NonZeroUsize)],
    out: &mut Vec<u64>,
    budget: usize,
) -> bool {
    keys.sort_unstable_by_key(|k| k.0);
    if keys.is_empty() || keys.windows(2).any(|w| w[0].0 == w[1].0) {
        return false;
    }
    let mut copies = Vec::new();
    if copies.try_reserve_exact(keys.len()).is_err() {
        return false;
    }
    let all = &PARKED.lock().entries;
    let mut len = 0usize;
    for &(key, generation) in keys.iter() {
        let Some(p) = all
            .iter()
            .find(|p| p.key == key && p.generation == generation)
        else {
            return false;
        };
        let Some(total) = len.checked_add(p.words.len()) else {
            return false;
        };
        if total > budget {
            return false;
        }
        len = total;
        copies.push(&p.words);
    }
    if out.try_reserve(len).is_err() {
        return false;
    }
    for words in copies {
        out.extend_from_slice(words);
    }
    true
}

fn active_mir_base() -> Option<usize> {
    // The driver can switch onto its deep stack even when task fibers
    // are disabled. Match the exact chain used by add_words/collect_words.
    let thread = thread_stack_base();
    let top = CHAIN.with_borrow(|chain| match chain.as_slice() {
        [] => thread,
        [(base, 0)] if *base == thread => thread,
        [(base, left), (deep, 0)] if *base == thread && *left != 0 => *deep,
        _ => 0,
    });
    (on()
        && thread != 0
        && top != 0
        && TASK.get() == 0
        && (top == thread || WORDS.lock().iter().all(|(base, _)| *base != thread)))
    .then_some(top)
}

pub(crate) fn active_mir_buffers() -> bool {
    active_mir_base()
        .is_some_and(|top| WORDS.lock().iter().filter(|(base, _)| *base == top).count() == 2)
}

// Each synchronous resume lends one edge for exactly the duration of
// the call. The leaf lends an explicit collect. Addresses below are
// identities only. collect_words still reads the registered buffers.
#[cfg(not(target_family = "wasm"))]
mod active {
    use super::*;
    use crate::native::NativeCtx;

    struct Frame {
        ctx: usize,
        entry: u64,
        buffers: [usize; 2],
        words: usize,
        resume: Option<u64>,
    }

    thread_local! {
        static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    }

    struct Loan;
    impl Drop for Loan {
        fn drop(&mut self) {
            FRAMES.with_borrow_mut(|stack| {
                stack.pop();
            });
        }
    }

    /// Lend a single fully resident MIR frame for one synchronous call.
    ///
    /// # Safety
    /// The interpreter must verify the operation, context, and complete
    /// frame. Both registered vectors must stay linked and unchanged until
    /// the call returns. None denotes only an explicit collection.
    pub unsafe fn with_active_mir(
        ctx: *mut NativeCtx,
        buffers: [*const Vec<u64>; 2],
        words: usize,
        resume: Option<u64>,
        call: impl FnOnce() -> u64,
    ) -> u64 {
        let _loan = FRAMES.with_borrow_mut(|stack| {
            stack.try_reserve(1).ok()?;
            // SAFETY: the caller owns this linked context until return.
            let entry = unsafe { (*ctx).entry_data };
            stack.push(Frame {
                ctx: ctx as usize,
                entry,
                buffers: buffers.map(|p| p as usize),
                words,
                resume,
            });
            Some(Loan)
        });
        call()
    }

    // Match by vector identity, never registration order. Removal uses
    // swap_remove. A missing, extra, duplicated or foreign row fails closed.
    pub(crate) fn generator_buffers(
        roots: &[(*mut NativeCtx, usize)],
        chain: &[(u64, u64)],
    ) -> Option<usize> {
        let top = active_mir_base()?;
        FRAMES.with_borrow(|frames| census(frames, roots, chain, top, &WORDS.lock()))
    }

    fn census(
        frames: &[Frame],
        roots: &[(*mut NativeCtx, usize)],
        chain: &[(u64, u64)],
        top: usize,
        words: &[(usize, usize)],
    ) -> Option<usize> {
        if chain.is_empty()
            || frames.len() != chain.len().checked_add(1)?
            || roots.len() != frames.len()
            || words.iter().filter(|(base, _)| *base == top).count()
                != frames.len().checked_mul(2)?
        {
            return None;
        }
        let mut size = 0usize;
        for (i, (f, &(ctx, depth))) in frames.iter().zip(roots).enumerate() {
            if depth != 1
                || f.ctx != ctx as usize
                || ctx.is_null()
                || f.words == 0
                || f.resume != chain.get(i).map(|e| e.0)
                || (i > 0 && f.entry != chain[i - 1].1)
                || f.buffers[0] == f.buffers[1]
                || frames[..i]
                    .iter()
                    .any(|p| p.ctx == f.ctx || p.buffers.iter().any(|b| f.buffers.contains(b)))
                || f.buffers
                    .iter()
                    .any(|&b| b == 0 || words.iter().filter(|&&row| row == (top, b)).count() != 1)
            {
                return None;
            }
            size = size.checked_add(f.words)?;
        }
        (size <= crate::roots::limit()).then_some(size)
    }

    #[test]
    fn generator_census_binds_contexts_edges_and_buffer_owners() {
        // Identities only, never read through these pointers.
        let mut ids = [0u8; 2];
        let a = std::ptr::from_mut(&mut ids[0]).cast::<NativeCtx>();
        let b = std::ptr::from_mut(&mut ids[1]).cast::<NativeCtx>();
        let mut f = [
            Frame {
                ctx: a as usize,
                entry: 7,
                buffers: [10, 11],
                words: 4,
                resume: Some(42),
            },
            Frame {
                ctx: b as usize,
                entry: 8,
                buffers: [12, 13],
                words: 5,
                resume: None,
            },
        ];
        let roots = [(a, 1), (b, 1)];
        let edge = [(42, 8)];
        let mut rows = [(1, 13), (1, 11), (1, 10), (1, 12)];
        assert_eq!(census(&f, &roots, &edge, 1, &rows), Some(9));
        assert_eq!(census(&f, &roots, &edge, 1, &rows[..3]), None);
        assert_eq!(census(&f, &roots, &[(42, 9)], 1, &rows), None);
        assert_eq!(census(&f, &roots, &[(41, 8)], 1, &rows), None);
        assert_eq!(census(&f, &[(b, 1), (a, 1)], &edge, 1, &rows), None);
        rows[3] = (1, 11);
        assert_eq!(census(&f, &roots, &edge, 1, &rows), None);
        rows[3] = (2, 12);
        assert_eq!(census(&f, &roots, &edge, 1, &rows), None);
        rows[3] = (1, 12);
        f[1].buffers[1] = 10;
        assert_eq!(census(&f, &roots, &edge, 1, &rows), None);
        f[1].buffers[1] = 13;
        f[0].words = usize::MAX;
        assert_eq!(census(&f, &roots, &edge, 1, &rows), None);
    }
}
#[cfg(not(target_family = "wasm"))]
pub(crate) use active::generator_buffers;
#[cfg(not(target_family = "wasm"))]
pub use active::with_active_mir;

/// A complete dense snapshot still needs every live execution stack.
/// No partial register mask can substitute for an opaque activation.
pub(crate) fn coverage() -> Result<(), &'static str> {
    if cfg!(target_family = "wasm") {
        return Err("wasm");
    }
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return Err("registers");
    }
    if thread_stack_base() == 0 {
        return Err("stack-base");
    }
    Ok(())
}

thread_local! {
    static THREAD_BASE: std::cell::OnceCell<usize> = const { std::cell::OnceCell::new() };
}

/// The stack may already have registered interpreter buffers or switched
/// to a fiber when collection first runs. Keep its identity stable even
/// when the query failed. Zero never authorizes a scan.
fn thread_stack_base() -> usize {
    THREAD_BASE.with(|base| *base.get_or_init(|| os_stack_base().unwrap_or(0)))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn os_stack_base() -> Option<usize> {
    // SAFETY: plain pthread queries on the calling thread.
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
            return None;
        }
        let (mut addr, mut size) = (std::ptr::null_mut(), 0usize);
        let ok = libc::pthread_attr_getstack(&attr, &mut addr, &mut size) == 0;
        libc::pthread_attr_destroy(&mut attr);
        if ok && size != 0 {
            (addr as usize).checked_add(size)
        } else {
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn os_stack_base() -> Option<usize> {
    // SAFETY: a plain pthread query on the calling thread.
    Some(unsafe { libc::pthread_get_stackaddr_np(libc::pthread_self()) } as usize)
}

#[cfg(windows)]
fn os_stack_base() -> Option<usize> {
    unsafe extern "system" {
        fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    }
    let (mut low, mut high) = (0usize, 0usize);
    // SAFETY: a plain query on the calling thread.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    (high != 0).then_some(high)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn os_stack_base() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn missing_stack_bound_never_authorizes_a_scan() {
        std::thread::spawn(|| {
            THREAD_BASE.with(|base| base.set(0).unwrap());
            assert_eq!(thread_stack_base(), 0);
            assert!(coverage().is_err());
            assert_eq!(thread_stack_base(), 0);
        })
        .join()
        .unwrap();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn paired_notification_requires_both_original_stops_and_revokes_both() {
        let child = Box::new([11u64]);
        let parent = Box::new([22u64]);
        let a = child.as_ptr() as usize;
        let b = parent.as_ptr() as usize;
        // SAFETY: both boxes stay immutable until their guards drop.
        let _inner = unsafe { ParkedWords::publish(a, &*child, &[], None) }.unwrap();
        let outer = unsafe { ParkedWords::publish(b, &*parent, &[], None) }.unwrap();
        let x = (a, parked_generation(a).unwrap());
        let y = (b, parked_generation(b).unwrap());
        assert!(renew_pair([x, y]).is_none());
        assert!(renew_pair([y, (b, x.1)]).is_none());
        let (second, first) = renew_pair([y, x]).unwrap();
        assert!(y.1 < first && first < second);
        assert!(renew_pair([y, x]).is_none());
        let mut words = Vec::new();
        assert!(!append_waits(&mut [(b, second), x], &mut words));
        assert!(!append_waits(&mut [y, (a, first)], &mut words));
        assert!(words.is_empty());
        assert!(append_waits(&mut [(b, second), (a, first)], &mut words));
        words.sort_unstable();
        assert_eq!(words, [11, 22]);
        drop(outer);
        assert!(renew_pair([(b, second), (a, first)]).is_none());
        assert_eq!(parked_generation(a), Some(first));
    }

    #[test]
    fn task_census_requires_every_current_publication_once() {
        let a = Box::new([11u64]);
        let b = Box::new([22u64]);
        let ka = a.as_ptr() as usize;
        let kb = b.as_ptr() as usize;
        // SAFETY: both boxes live through every token. No overlapping
        // publication for the same key, including on simulated re-park.
        let first = unsafe { ParkedWords::publish(ka, &*a, &[], None) }.unwrap();
        let second = unsafe { ParkedWords::publish(kb, &*b, &[], None) }.unwrap();
        let x = (ka, parked_generation(ka).unwrap());
        let y = (kb, parked_generation(kb).unwrap());
        let mut out = vec![9];
        assert!(!append_publications(&mut [x, y], &mut out, 1));
        assert_eq!(out, [9]);
        assert!(!append_waits(&mut [x, x], &mut out));
        assert!(!append_waits(&mut [(ka, y.1), (kb, x.1)], &mut out));
        let ready = renew_wait(ka, x.1).unwrap();
        assert_ne!(ready, x.1);
        assert!(renew_wait(ka, x.1).is_none());
        assert!(!append_waits(&mut [x, y], &mut out));
        assert!(append_waits(&mut [(ka, ready), y], &mut Vec::new()));
        drop(first);
        assert!(renew_wait(ka, ready).is_none());
        assert!(!append_waits(&mut [x, y], &mut out));
        // SAFETY: the old publication was withdrawn and a is unchanged.
        let fresh = unsafe { ParkedWords::publish(ka, &*a, &[], None) }.unwrap();
        assert!(!append_waits(&mut [x, y], &mut out));
        assert_eq!(out, [9]);
        let current = (ka, parked_generation(ka).unwrap());
        assert!(append_waits(&mut [current, y], &mut out));
        out.sort_unstable();
        assert_eq!(out, [9, 11, 22]);
        drop((second, fresh));
        assert!(!append_waits(&mut [current, y], &mut out));
        assert_eq!(out, [9, 11, 22]);
    }

    #[test]
    fn parked_words_are_all_or_nothing_and_end_before_box_reuse() {
        let first = Box::new([11u64, 12, 13]);
        let other = Box::new([21u64]);
        let a = first.as_ptr() as usize;
        let b = other.as_ptr() as usize;
        let mut words = vec![];
        assert!(!append_parked(a, &mut words));
        // SAFETY: both boxes stay here unchanged until their guards drop.
        let token = unsafe { ParkedWords::publish(a, &first[..2], &first[2..], Some(14)) }.unwrap();
        let second = unsafe { ParkedWords::publish(b, &other[..], &[], None) }.unwrap();
        assert!(append_parked(a, &mut words));
        assert!(append_parked(b, &mut words));
        assert_eq!(words, [11, 12, 13, 14, 21]);
        drop(token);
        assert!(!append_parked(a, &mut words));
        assert!(append_parked(b, &mut words));
        drop(second);
        assert!(!append_parked(b, &mut words));
    }

    #[test]
    fn a_word_on_the_stack_is_found() {
        turn_on();
        let token = std::hint::black_box(0x5eed_f00d_u64);
        let mut found = Vec::new();
        collect_words(0..0, None, &mut found);
        let seen = found.contains(&token);
        assert!(seen);
        std::hint::black_box(&token);
    }

    #[test]
    fn a_registered_buffer_is_scanned() {
        turn_on();
        let words = vec![1u64, 0xabcd_ef01];
        register_words(&words);
        let mut found = Vec::new();
        collect_words(0..0, None, &mut found);
        let seen = found.contains(&0xabcd_ef01);
        unregister_words(&words);
        assert!(seen);
    }
}
