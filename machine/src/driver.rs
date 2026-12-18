//! A program run by its native code alone, without the interpreter
//! (`docs/internals/native.md`, "The native driver"). The driver owns the
//! [`Runtime`], walks the prologue's startup (`RestoreSnapshot`, the
//! static initializers and `__module_setup`, which are native calls) and
//! calls `main` or a test case natively. Native code reaches the driver
//! through its [`NativeHost`]: calls of other bodies and of function
//! values run natively, host natives on the Runtime, the cycle collector
//! over the roots the driver and the Runtime hold ([`GcHost`]).
//!
//! Child tasks run on fibers of their own. The root task (the program's
//! own call) never leaves its stack: where it waits, the driver runs the
//! scheduler there until the root is ready again; a child that waits
//! suspends its fiber back to that loop.

use std::ffi::c_void;
use std::sync::Arc;

use common::{ProgramDebug, Value};

use crate::collect::{GcHost, HostRoot};
use crate::native::{
    Invoked, NativeCode, NativeCtx, NativeEnv, NativeHost, NativeOutcome, NativePanic,
};
use crate::runtime::{HostEnv, Runtime};

/// `gen_close`, the generator close native code calls when a loop leaves
/// a generator early: its offset from `TASK_SCOPE_OPEN_ID`.
const GEN_CLOSE_OP: usize = 45;

#[cfg(not(target_family = "wasm"))]
thread_local! {
    /// The running child task's yielder (null while the root runs). Per
    /// thread, as [`crate::native::GEN_YIELDER`]: the fiber body sets it, out
    /// of sight of the code that resumed the fiber.
    static TASK_YIELDER: std::cell::Cell<*const ()> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// The task scheduler's entry points. The task natives' groups link it
/// ([`link_tasks`], when their natives are pushed), so an AOT executable
/// whose program names no task native leaves the scheduler out.
#[derive(Clone, Copy)]
struct TaskLink {
    /// A scheduler native (`HostOp::Task`).
    op: for<'a, 'b> fn(&'b mut Driver<'a>, *mut NativeCtx, usize, &[Value]) -> Invoked,
    /// [`HostEnv::park`].
    park: for<'a, 'b> fn(
        &'b mut Driver<'a>,
        *mut NativeCtx,
        Option<crate::task::Block>,
        bool,
    ) -> Option<Value>,
}

static TASKS: std::sync::OnceLock<TaskLink> = std::sync::OnceLock::new();

/// Link the task scheduler ([`TaskLink`]).
pub(crate) fn link_tasks() {
    let _ = TASKS.set(TaskLink {
        op: |d, ctx, fn_id, args| d.scheduler_op(ctx, fn_id, args),
        park: |d, ctx, block, result_slot| d.suspend(ctx, block, result_slot),
    });
}

/// `startup_restore`'s snapshot restore. Its group links it
/// ([`link_restore`]): only a program whose start restores a snapshot has it.
static RESTORE: std::sync::OnceLock<for<'a, 'b> fn(&'b mut Driver<'a>, usize)> =
    std::sync::OnceLock::new();

/// Link the snapshot restore ([`RESTORE`]).
pub(crate) fn link_restore() {
    let _ = RESTORE.set(|d, at| d.restore_snapshot(at));
}

/// Non-owning evidence from the actual resume operand. No frame words
/// or permission to trace. The child identity expires when withdraw()
/// takes the continuation, before close or resume can execute any code.
#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
pub(crate) struct Below {
    task: crate::task::TaskId,
    parent: u64,
    generation: u64,
    handle: u64,
    child: (u64, usize),
    key: i64,
}

type MirPair = (crate::task::MirWait, [(usize, std::num::NonZeroUsize); 2]);

/// A child task parked at a wait ([`crate::native::parks`]).
struct ParkedTask {
    // Bind the immutable activation to the actual scheduler operation,
    // even if a condition and a task happen to have the same number.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    wait: Option<crate::task::Block>,
    call: crate::native::ParkedCall,
    /// Its op runs again on the wake, instead of taking it as its result.
    retry: bool,
}

/// What a task is resumed with: its wait's wake, or a cancel.
enum TaskResume {
    Wake(Value),
    Cancel,
}

#[cfg(not(target_family = "wasm"))]
type TaskCoro = corosensei::Coroutine<TaskResume, u64, (), crate::stacks::FiberStack>;

/// A child task's fiber.
#[cfg(not(target_family = "wasm"))]
struct TaskFiber {
    /// Taken when the body returned (its stack is reused).
    coro: Option<TaskCoro>,
    /// Its stack's base (highest address), for the tracing collector's
    /// scan ([`crate::conservative`]).
    stack_base: usize,
    /// Borrowed from the stopped JIT call. Only readable while the
    /// scheduler grants permission. Never used for generator close.
    wait: Option<WaitHomes>,
    /// The lowest address native code on it may use.
    stack_limit: usize,
    /// Its yielder, once it started.
    yielder: *const (),
    /// The roots of the side not running: the task's native calls,
    /// argument roots and call depth while it is parked, the root task's
    /// while it runs ([`Driver::swap_roots`]).
    native_roots: Vec<(*mut NativeCtx, usize)>,
    arg_roots: Vec<Value>,
    depth: usize,
    gen_running: Vec<Value>,
}

#[cfg(not(target_family = "wasm"))]
struct WaitHomes {
    record_depth: std::num::NonZeroUsize,
    stopped: FrameHomes,
    caller: Option<FrameHomes>,
}

#[cfg(not(target_family = "wasm"))]
struct FrameHomes {
    base: std::ptr::NonNull<u64>,
    mask: u64,
}

#[cfg(not(target_family = "wasm"))]
impl TaskFiber {
    /// Read only the linked record yielded by this task, after switching
    /// away from its stack. A nested generator has a different stack.
    ///
    /// # Safety
    /// A nonzero record must be the live NativeCtx::calls head of the
    /// suspended host invocation. Its stack remains owned by this fiber.
    unsafe fn wait_homes<T>(
        &self,
        record: u64,
        code: &NativeCode,
        task: impl FnOnce() -> Option<(T, usize)>,
    ) -> Option<(WaitHomes, T)> {
        let fits = |base: u64, bytes: usize| {
            let Ok(base) = usize::try_from(base) else {
                return false;
            };
            base.is_multiple_of(8)
                && base >= self.stack_limit
                && base
                    .checked_add(bytes)
                    .is_some_and(|end| end <= self.stack_base)
        };
        if !fits(record, 16)
            || self.depth != 0
            || !self.gen_running.is_empty()
            || !self.arg_roots.is_empty()
            || !matches!(self.native_roots.as_slice(), [(_, 0)])
        {
            return None;
        }
        let p = record as *const u64;
        // SAFETY: all call records contain these two words.
        let (prev, site) = unsafe { (*p, *p.add(1)) };
        const HIGH: u64 = !(u32::MAX as u64);
        let read = |p: *const u64| {
            // SAFETY: called only on a bounded, tagged live record with
            // two extra words for the stable stack slot and checked mask.
            let (base, mask) = unsafe { (*p.add(2), *p.add(3)) };
            let words = (u64::BITS - mask.leading_zeros()) as usize;
            if words == 0 || !fits(base, words * 8) {
                return None;
            }
            Some(FrameHomes {
                base: std::ptr::NonNull::new(base as *mut u64)?,
                mask,
            })
        };
        // A helper must be immediately inside the certified task entry.
        // Never accept a prefix of a longer chain or an untagged caller.
        let (entry, caller) = match site & HIGH {
            crate::native::WAIT_SITE_TAG if prev == 0 && fits(record, 32) => (site, None),
            crate::native::WAIT_HELPER_TAG if prev != 0 && fits(record, 32) && fits(prev, 40) => {
                let outer = prev as *const u64;
                // SAFETY: the live link has a two-word header. Inspect
                // the extra words only after confirming its distinct tag.
                let (next, call) = unsafe { (*outer, *outer.add(1)) };
                if next != 0 || call & HIGH != crate::native::WAIT_CALLER_TAG {
                    return None;
                }
                let helper = code.site(site as u32)?.body_id;
                // SAFETY: only a bounded five-word direct caller gets this tag.
                if unsafe { *outer.add(4) } != u64::from(helper) {
                    return None;
                }
                (call, Some(read(outer)?))
            }
            _ => return None,
        };
        // Defer scheduler lookup until a complete tagged chain exists.
        let (rec, pc) = task()?;
        if code.site(entry as u32)?.body_id as usize != pc {
            return None;
        }
        let record_depth =
            std::num::NonZeroUsize::new(self.stack_base.checked_sub(record as usize)?)?;
        Some((
            WaitHomes {
                record_depth,
                stopped: read(p)?,
                caller,
            },
            rec,
        ))
    }

    fn visit_wait(&self, visit: impl FnMut(u64)) {
        if let Some(wait) = &self.wait {
            Self::visit_homes(wait, visit);
        }
    }

    fn visit_homes(wait: &WaitHomes, mut visit: impl FnMut(u64)) {
        for frame in std::iter::once(&wait.stopped).chain(&wait.caller) {
            let mut mask = frame.mask;
            while mask != 0 {
                let i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                // SAFETY: the JIT checked each live home, wait_homes checked
                // its range and the fiber cannot resume during a root walk.
                visit(unsafe { *frame.base.as_ptr().add(i) });
            }
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn direct_wait_record_preserves_the_site_and_bounds_the_borrow() {
    let code = NativeCode::new(
        Vec::new(),
        vec![crate::native::NativeSite {
            body_id: 12,
            loc: common::DebugLoc::unknown(),
        }],
    );
    let mut ctx = NativeCtx::new(0);
    // One live call record followed by three homes. Only the outer
    // two homes belong to the stopped operation.
    let mut stack = [0u64, crate::native::WAIT_SITE_TAG, 0, 5, 11, 22, 33];
    stack[2] = stack[4..].as_ptr() as u64;
    let start = stack.as_ptr() as usize;
    ctx.calls = start as u64;
    assert_eq!(ctx.call_sites(), [0]);
    let mut fiber = TaskFiber {
        coro: None,
        wait: None,
        stack_base: start + std::mem::size_of_val(&stack),
        stack_limit: start,
        yielder: std::ptr::null(),
        native_roots: vec![(&raw mut ctx, 0)],
        arg_roots: vec![],
        depth: 0,
        gen_running: vec![],
    };
    // SAFETY: the call record and homes above remain live throughout.
    let read = |f: &TaskFiber, ctx: &NativeCtx, pc| {
        unsafe { f.wait_homes(ctx.calls, &code, || Some(((), pc))) }.map(|(homes, ())| homes)
    };
    fiber.wait = read(&fiber, &ctx, 12);
    let mut words = Vec::new();
    fiber.visit_wait(|w| words.push(w));
    assert_eq!(words, [11, 33]);
    fiber.wait = None;
    assert!(read(&fiber, &ctx, 13).is_none());
    fiber.stack_base -= 8;
    assert!(read(&fiber, &ctx, 12).is_none());
    // A normal two-word call has the same backtrace but grants no view.
    let legacy = [0u64, 0];
    ctx.calls = legacy.as_ptr() as u64;
    fiber.stack_limit = ctx.calls as usize;
    fiber.stack_base = fiber.stack_limit + 16;
    assert_eq!(ctx.call_sites(), [0]);
    // SAFETY: the legacy record is still live and spans the whole range.
    let view = unsafe {
        fiber.wait_homes::<()>(ctx.calls, &code, || {
            panic!("legacy call looked up its task")
        })
    };
    assert!(view.is_none());
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn helper_wait_requires_the_exact_direct_caller_and_visits_both_sets() {
    use crate::native::{NativeSite, WAIT_CALLER_TAG, WAIT_HELPER_TAG};
    let site = |body_id| NativeSite {
        body_id,
        loc: common::DebugLoc::unknown(),
    };
    let code = NativeCode::new(Vec::new(), vec![site(12), site(23)]);
    // A direct task call, two caller homes, a helper stop and one home.
    let mut stack = [
        0u64,
        WAIT_CALLER_TAG,
        0,
        3,
        23,
        11,
        22,
        0,
        WAIT_HELPER_TAG | 1,
        0,
        1,
        33,
    ];
    let start = stack.as_ptr() as usize;
    stack[2] = stack[5..].as_ptr() as u64;
    stack[7] = start as u64;
    stack[9] = stack[11..].as_ptr() as u64;
    let mut ctx = NativeCtx::new(0);
    ctx.calls = stack[7..].as_ptr() as u64;
    assert_eq!(ctx.call_sites(), [1, 0]);
    let mut fiber = TaskFiber {
        coro: None,
        wait: None,
        stack_base: start + std::mem::size_of_val(&stack),
        stack_limit: start,
        yielder: std::ptr::null(),
        native_roots: vec![(&raw mut ctx, 0)],
        arg_roots: vec![],
        depth: 0,
        gen_running: vec![],
    };
    // SAFETY: both records and all three homes belong to the live array.
    let read = |f: &TaskFiber, code: &NativeCode, pc| unsafe {
        f.wait_homes(ctx.calls, code, || Some(((), pc)))
    };
    fiber.wait = Some(read(&fiber, &code, 12).unwrap().0);
    let mut words = Vec::new();
    fiber.visit_wait(|word| words.push(word));
    assert_eq!(words, [33, 11, 22]);
    fiber.wait = None;
    assert!(read(&fiber, &code, 23).is_none());
    let other = NativeCode::new(Vec::new(), vec![site(12), site(24)]);
    assert!(read(&fiber, &other, 12).is_none());
    // The call site alone cannot be used as the stopped host operation.
    // SAFETY: this is the live outer call record from the same array.
    assert!(unsafe { fiber.wait_homes(start as u64, &code, || Some(((), 12))) }.is_none());
}

#[cfg(not(target_family = "wasm"))]
impl Drop for TaskFiber {
    fn drop(&mut self) {
        if let Some(coro) = &mut self.coro
            && coro.started()
            && !coro.done()
        {
            // A task that never resumes (the root task panicked): its
            // native frames cannot unwind, so the stack is reclaimed as
            // it is. Only terminally transferred counts can be recovered.
            // SAFETY: nothing runs on the fiber's stack again.
            unsafe { coro.force_reset() };
            crate::conservative::forget(self.stack_base);
        }
    }
}

/// The program a driver runs: its code (for the prologue and the
/// snapshot pool), the native code for it and its debug tables.
#[derive(Clone)]
pub(crate) struct DriverProgram {
    pub(crate) startup: Arc<Vec<common::StartupOp>>,
    pub(crate) main: Option<u32>,
    pub(crate) constants: Arc<Vec<u64>>,
    pub(crate) native: Arc<NativeCode>,
    /// Shared, so a driver per call ([`crate::Isolate::call`]) does not
    /// copy the program's tables.
    pub(crate) debug: Arc<ProgramDebug>,
    /// What a thread it spawns runs (`None`: it spawns none).
    pub(crate) thread_program: Option<Arc<crate::thread::ThreadProgram>>,
    /// Where spawned threads print (the test harness's capture).
    pub(crate) shared_print: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
}

/// Runs a program's native code with no interpreter.
pub(crate) struct Driver<'a> {
    pub(crate) rt: &'a mut Runtime,
    program: DriverProgram,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) standalone: bool,
    /// A panic was reported: the run stops.
    panicked: bool,
    /// Panics stop the run and are not printed: a speculative job's
    /// ([`crate::reactor::Job::speculative`]).
    quiet: bool,
    /// A `drop` the collector ran panicked: no later finalizer runs.
    finalizer_aborted: bool,
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    sync_batch: bool,
    /// Native calls in progress (what a [`Runtime::native_roots`] entry
    /// records).
    depth: usize,
    /// Deep calls reuse a stack owned by this program.
    #[cfg(not(target_family = "wasm"))]
    deep_stack: crate::stacks::DeepStack,
    /// Stacks of finished generator fibers, for the next ones.
    #[cfg(not(target_family = "wasm"))]
    gen_stacks: Vec<crate::stacks::FiberStack>,
    /// Generators whose body runs now, innermost last (roots meanwhile).
    gen_running: Vec<Value>,
    /// Child tasks' parked calls, by task id ([`crate::native::parks`]).
    parked_tasks: std::collections::HashMap<crate::task::TaskId, ParkedTask>,
    /// A parking wait of the running task: whether its op runs again.
    park_retry: bool,
    /// The wake of a wait inside a generator, on its way down to it.
    pending_wake: Option<(u64, u64)>,
    /// The generator just resumed parked for its task's wait.
    gen_waiting: bool,
    /// Cleanup pads running: a task unwinding has no frames left to park, so
    /// a wait in one runs the other tasks from here.
    pads_running: usize,
    /// `depth` where the running task's body runs, parked tasks' way:
    /// anything above it has host frames the task cannot leave behind.
    /// Generators do not count: a generator parks with what resumed it.
    task_base: usize,
    /// Child tasks' fibers, by task id.
    #[cfg(not(target_family = "wasm"))]
    tasks: std::collections::HashMap<crate::task::TaskId, Box<TaskFiber>>,
    /// Stacks of finished task fibers, for the next ones.
    #[cfg(not(target_family = "wasm"))]
    task_stacks: Vec<crate::stacks::FiberStack>,
    /// A child task's panic message: its scope reports it.
    task_panic: Option<String>,
    /// The next panic reported prints no location (a contract failure
    /// names its call site in the message).
    panic_without_location: bool,
    /// The last panic's message.
    panic_message: String,
}

/// The FFI hook ([`crate::NativeStart::ffi`]): `FfiLoad`, `DeclareFFI`
/// and `FfiInvoke` on the runtime, through the native engine's call stubs.
pub const FFI_HOOK: crate::native::MachineHostFn = Driver::run_ffi;

/// The FFI hook of an AOT executable that links every library its program
/// loads and calls each function directly: loads and declares from the
/// executable's table of linked functions, with no `dload` or gate.
pub const FFI_LINKED_HOOK: crate::native::MachineHostFn = Driver::run_ffi_linked;

impl<'a> Driver<'a> {
    const HOST: NativeHost = NativeHost {
        print: Driver::host_print,
        tasks: Driver::host_tasks,
        apply: Driver::host_apply,
        call_value: Driver::host_call_value,
        claim: Driver::host_claim,
        resume: Driver::host_resume,
        collect: Driver::host_collect,
        gc: Driver::host_gc,
        free: Driver::host_free,
        ffi: Driver::host_ffi,
        ffi_struct: Driver::host_ffi_struct,
        callback: Driver::host_callback,
        invoke: Driver::host_invoke,
    };

    pub(crate) fn buffer_binding(&self) -> crate::memory::rawbuf::Binding {
        crate::memory::rawbuf::Binding::new(&self.program.native)
    }

    pub(crate) fn new(rt: &'a mut Runtime, program: DriverProgram) -> Self {
        Self {
            rt,
            program,
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            standalone: false,
            panicked: false,
            quiet: false,
            finalizer_aborted: false,
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            sync_batch: false,
            depth: 0,
            #[cfg(not(target_family = "wasm"))]
            deep_stack: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            gen_stacks: Vec::new(),
            gen_running: Vec::new(),
            parked_tasks: std::collections::HashMap::new(),
            park_retry: false,
            pending_wake: None,
            gen_waiting: false,
            pads_running: 0,
            task_base: 0,
            #[cfg(not(target_family = "wasm"))]
            tasks: std::collections::HashMap::new(),
            #[cfg(not(target_family = "wasm"))]
            task_stacks: Vec::new(),
            task_panic: None,
            panic_without_location: false,
            panic_message: String::new(),
        }
    }

    /// Whether this run keeps its panics to itself: a speculative job does.
    pub(crate) fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    /// [`NativeHost::apply`].
    unsafe fn host_apply(
        raw: *mut c_void,
        callee: u64,
        args: &[Value],
        dicts: usize,
    ) -> crate::native::Applied {
        use crate::native::Applied;
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let code_len = d.program.native.code_len();
        match crate::apply::apply(&mut d.rt.heap, Value::from(callee), args, dicts, code_len) {
            crate::apply::Apply::Value(v) => Applied::Value(v.bits()),
            crate::apply::Apply::Call { pc, args, extras } if extras.is_empty() => {
                Applied::Call { pc, args }
            }
            _ => Applied::Other,
        }
    }

    /// [`NativeHost::tasks`].
    unsafe fn host_tasks(raw: *mut c_void) -> crate::native::DebugTasks {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        d.rt.sched
            .as_ref()
            .map_or((crate::task::ROOT, Vec::new()), |s| {
                (s.current, s.debug_states())
            })
    }

    /// The last panic's message (a thread job's join reports it).
    pub(crate) fn take_panic_message(&mut self) -> String {
        std::mem::take(&mut self.panic_message)
    }

    pub(crate) fn panicked(&self) -> bool {
        self.panicked
    }

    /// What a thread the program spawns runs with.
    pub(crate) fn thread_spawn_context(&self) -> Option<crate::thread::ThreadSpawnContext> {
        self.rt.thread_spawn_context(
            self.program.thread_program.clone()?,
            self.program.shared_print.clone(),
        )
    }

    /// Whether `native` covers `program`: its startup and its `main`.
    pub(crate) fn covers(
        startup: &[common::StartupOp],
        main: Option<u32>,
        native: &NativeCode,
    ) -> bool {
        use common::StartupOp as Op;
        native.is_complete()
            && main.is_none_or(|m| native.lookup(m as usize).is_some())
            && startup.iter().all(|op| match *op {
                Op::Call { entry } | Op::Init { entry, .. } => {
                    native.lookup(entry as usize).is_some()
                }
                Op::Restore { .. } => true,
            })
    }

    /// What runs before `main`. A panic stops it.
    pub(crate) fn run_startup(&mut self) {
        use common::StartupOp as Op;
        let ops = Arc::clone(&self.program.startup);
        for op in ops.iter() {
            if self.panicked {
                return;
            }
            match *op {
                Op::Call { entry } => {
                    let _ = self.call(entry as usize, &[]);
                }
                Op::Init { entry, slot } => {
                    let word = self
                        .call(entry as usize, &[])
                        .map_or_else(Value::default, |(lo, _)| Value::from(lo));
                    if let Some(s) = self.rt.statics.get_mut(slot as usize) {
                        *s = word;
                    }
                }
                Op::Restore { at } => self.restore_linked(at as usize),
            }
        }
    }

    /// The whole program: its startup, then `main`.
    pub(crate) fn run_program(&mut self) {
        self.run_startup();
        if let Some(main) = self.program.main.filter(|_| !self.panicked) {
            let _ = self.call(main as usize, &[]);
        }
    }

    /// [`Self::restore_snapshot`], when this executable links it.
    fn restore_linked(&mut self, at: usize) {
        match RESTORE.get() {
            Some(restore) => restore(self, at),
            None => self.report(
                "this executable was linked without `startup_restore`",
                None,
                Vec::new(),
                false,
            ),
        }
    }

    /// `RestoreSnapshot` of the snapshot at pool index `at`.
    fn restore_snapshot(&mut self, at: usize) {
        let snapshot = self
            .program
            .constants
            .get(at..)
            .ok_or(common::SnapshotDecodeError::Truncated)
            .and_then(common::HeapSnapshot::decode);
        let snapshot = match snapshot {
            Ok(s)
                if s.statics
                    .iter()
                    .all(|(slot, _)| (*slot as usize) < self.rt.statics.len()) =>
            {
                s
            }
            Ok(_) => {
                return self.report(
                    "RestoreSnapshot: static slot out of range",
                    None,
                    Vec::new(),
                    false,
                );
            }
            Err(e) => {
                return self.report(&format!("RestoreSnapshot: {e}"), None, Vec::new(), false);
            }
        };
        for (slot, value) in self.rt.heap.restore_snapshot(&snapshot) {
            self.rt.statics[slot as usize] = value;
        }
    }

    /// The driver as native code reaches it.
    fn env(&mut self) -> NativeEnv {
        let strings_len = self
            .rt
            .program_strings
            .len()
            .min(self.rt.program_string_cache.len());
        NativeEnv {
            heap: std::ptr::from_mut::<crate::memory::Heap>(&mut self.rt.heap),
            strings: self.rt.program_strings.as_ptr(),
            string_cache: self.rt.program_string_cache.as_mut_ptr(),
            strings_len,
            has_finalizers: !self.rt.finalizer_by_type.is_empty(),
            statics: self.rt.statics.as_mut_ptr(),
            statics_len: self.rt.statics.len(),
            machine: std::ptr::from_mut(self).cast(),
            host: Self::HOST,
            fuel: &raw mut self.rt.fuel,
            natives: &raw const self.rt.natives,
            probes: &raw mut self.rt.probes,
            code: Arc::as_ptr(&self.program.native),
        }
    }

    /// Call the body at `pc` on `args` natively: its result words, or
    /// `None` when it panicked (reported, its pads run).
    pub(crate) fn call(&mut self, pc: usize, args: &[Value]) -> Option<(u64, Option<u64>)> {
        let Some(entry) = self.program.native.lookup(pc) else {
            let name = self
                .locator()
                .fn_symbol_at(pc)
                .unwrap_or("<unknown>")
                .to_string();
            self.report(
                &format!("native driver: `{name}` has no native code"),
                None,
                Vec::new(),
                false,
            );
            return None;
        };
        let params = entry.arity as usize;
        if args.len() < entry.reads as usize {
            self.report(
                "native driver: a call with too few words",
                None,
                Vec::new(),
                false,
            );
            return None;
        }
        let mut few = [0u64; 16];
        let mut many = Vec::new();
        let words: &mut [u64] = if params <= few.len() {
            &mut few[..params]
        } else {
            many.resize(params, 0);
            &mut many
        };
        for (w, a) in words.iter_mut().zip(args.iter().take(params)) {
            *w = a.bits();
        }
        if let Some(t) = self.rt.native.as_mut() {
            t.hits += 1;
        }
        let env = self.env();
        self.depth += 1;
        #[cfg(not(target_family = "wasm"))]
        let out = {
            // A nested call can re-enter this driver. Hold no borrow of
            // its cache across the switch.
            let mut cache = std::mem::take(&mut self.deep_stack);
            let out = crate::stacks::on_deep_stack(&mut cache, &self.program.native, || {
                crate::native::call(&entry, words, &env)
            });
            self.deep_stack = cache;
            out
        };
        #[cfg(target_family = "wasm")]
        let out = crate::native::call(&entry, words, &env);
        self.depth -= 1;
        match out {
            NativeOutcome::Done(r) => {
                if r.allocated {
                    // The result is the caller's word: rooted meanwhile.
                    let n = self.rt.ffi_arg_roots.len();
                    self.rt.ffi_arg_roots.push(Value::from(r.lo));
                    self.rt.ffi_arg_roots.extend(r.hi.map(Value::from));
                    // A pad that runs while a panic unwinds starts with
                    // `panicked` set: only a panic of the safepoint's own
                    // fails the call.
                    let ((), fresh) = crate::conservative::from_here(|| {
                        self.fresh_panic(crate::collect::safepoint)
                    });
                    self.rt.ffi_arg_roots.truncate(n);
                    if fresh {
                        return None;
                    }
                }
                Some((r.lo, r.hi))
            }
            NativeOutcome::Panicked(p) => {
                self.native_panic(p);
                None
            }
            // Only a task body or a generator parks, and neither comes here.
            NativeOutcome::Parked(..) => {
                self.report(
                    "native driver: a call parked with native frames under it",
                    None,
                    Vec::new(),
                    false,
                );
                None
            }
        }
    }

    /// Call function word `callee` on `args`, the last `dicts` of them
    /// instance dictionaries, as `CallIndirect` does.
    pub(crate) fn call_value(
        &mut self,
        callee: Value,
        args: &[Value],
        dicts: usize,
    ) -> Option<Value> {
        let (mut callee, mut args, mut dicts) = (callee, args.to_vec(), dicts);
        // An over-application's function in between: the result of the
        // call before, owned here until the next step is done with it.
        let mut between: Option<Value> = None;
        loop {
            let code_len = self.program.native.code_len();
            let applied = crate::apply::apply(&mut self.rt.heap, callee, &args, dicts, code_len);
            let out = match applied {
                crate::apply::Apply::Value(v) => Some(Some(v)),
                crate::apply::Apply::Bad(msg) => {
                    self.report(&msg, None, Vec::new(), false);
                    Some(None)
                }
                crate::apply::Apply::Call {
                    pc,
                    args: call,
                    extras,
                } => {
                    // The extras wait rooted for the result.
                    let n = self.rt.ffi_arg_roots.len();
                    self.rt.ffi_arg_roots.extend_from_slice(&extras);
                    let out = self.call(pc, &call);
                    self.rt.ffi_arg_roots.truncate(n);
                    match out {
                        Some((lo, _)) if !extras.is_empty() => {
                            if let Some(f) = between.replace(Value::from(lo)) {
                                self.rt.heap.rc_drop(f);
                            }
                            (callee, args, dicts) = (Value::from(lo), extras, 0);
                            None
                        }
                        out => Some(out.map(|(lo, _)| Value::from(lo))),
                    }
                }
            };
            if let Some(out) = out {
                if let Some(f) = between {
                    self.rt.heap.rc_drop(f);
                }
                return out;
            }
        }
    }

    /// Resume generator `handle` with `send`: the word it yields or
    /// returns, `None` when it panicked.
    fn resume(&mut self, handle: Value, send: Option<u64>) -> Option<Value> {
        let Some(crate::memory::Object::Coroutine(gc)) =
            self.rt.heap.find_object_by_addr(handle.bits())
        else {
            self.report("resumed invalid coroutine handle", None, Vec::new(), false);
            return None;
        };
        match crate::gen_fiber::step(self, gc, send) {
            Some(
                crate::gen_fiber::GenStep::Yielded(v) | crate::gen_fiber::GenStep::Returned(v),
            ) => Some(v),
            Some(crate::gen_fiber::GenStep::Panicked(p)) => {
                self.native_panic(p);
                None
            }
            Some(crate::gen_fiber::GenStep::Waiting) => {
                self.gen_waiting = true;
                None
            }
            None => {
                // A body with no `yield` compiles as a plain function: the
                // first resume runs it to its return.
                let c = gc.as_ref();
                let plain = !c.started && c.state == crate::memory::CoroState::Suspended;
                if plain
                    && self
                        .program
                        .native
                        .lookup(c.resume_ip)
                        .is_some_and(|e| !e.generator)
                {
                    let (pc, args) = (c.resume_ip, c.saved_stack.clone());
                    gc.payload_mut().started = true;
                    let out = self.call(pc, &args);
                    crate::gen_fiber::finish(gc);
                    return out.map(|(lo, _)| Value::from(lo));
                }
                self.report(
                    "native driver: a generator without native code",
                    None,
                    Vec::new(),
                    false,
                );
                None
            }
        }
    }

    /// `coro_close` of `handle` (a loop left a generator early): its body
    /// unwinds from its yield, running its armed `defer`s. `false` when one
    /// panicked (reported).
    fn close_now(&mut self, handle: Value) -> bool {
        let Some(crate::memory::Object::Coroutine(gc)) =
            self.rt.heap.find_object_by_addr(handle.bits())
        else {
            return true;
        };
        let pads = crate::gen_fiber::close(self, gc);
        crate::gen_fiber::finish(gc);
        if let Some(pads) = pads {
            self.run_pads(pads);
        }
        !self.panicked
    }

    /// Close generator `val` nothing reaches any more: its armed `defer`s
    /// run; a panic in one ends the program, as one in a `drop` does.
    fn close_generator(&mut self, val: Value) {
        if self.finalizer_aborted {
            return;
        }
        let Some(crate::memory::Object::Coroutine(gc)) =
            self.rt.heap.find_object_by_addr(val.bits())
        else {
            return;
        };
        if let Some(pads) = crate::gen_fiber::close(self, gc) {
            let was = std::mem::replace(&mut self.panicked, false);
            self.run_pads(pads);
            if self.panicked {
                self.abort_after_finalizer_panic();
                return;
            }
            self.panicked = was;
        }
    }

    /// A native panic, unless it is one a nested call already reported
    /// ([`crate::native::TRAP_PANICKED`]); then its frames' pads run.
    fn native_panic(&mut self, p: NativePanic) {
        // A stop request poisons the stack limit: the unwind is the
        // program stopping, not an overflow to report.
        let stopped = p.code == crate::native::TRAP_STACK && crate::thread::stop_requested();
        if p.code != crate::native::TRAP_PANICKED && !stopped {
            let code = Arc::clone(&self.program.native);
            let locator = self.locator();
            // A stack overflow traps in the prologue of a frame that never
            // started: the panic is at the call that made it.
            let skip = usize::from(p.code == crate::native::TRAP_STACK);
            let mut sites: Vec<u32> = p.trace.iter().skip(skip).copied().collect();
            let loc = sites
                .first()
                .and_then(|&s| locator.native_site_location(code.site(s)?));
            // The native calls under this one, innermost first.
            for &(ctx, _) in self.rt.native_roots.iter().rev() {
                // SAFETY: a native call in progress keeps its context alive.
                sites.extend(unsafe { &*ctx }.call_sites());
            }
            let frames = locator.backtrace(&code, sites);
            let explicit = p.code == crate::native::TRAP_EXPLICIT;
            let message = if p.code == crate::native::TRAP_BUDGET {
                self.budget_panic()
            } else {
                Some(p.message())
            };
            if let Some(message) = message {
                self.report(message, loc, frames, explicit);
            }
        }
        self.panicked = true;
        self.run_pads(p.pads);
    }

    /// Fuel reached zero: the panic to report, `None` when it was reported
    /// already. Leaves one unit, so any later charge stops again.
    fn budget_panic(&mut self) -> Option<&'static str> {
        self.rt.fuel = 1;
        if self.rt.heap_cap_hit {
            return (!self.panicked).then_some(crate::runtime::HEAP_CAP_EXCEEDED);
        }
        if std::mem::replace(&mut self.rt.step_budget_hit, true) {
            return None;
        }
        Some(crate::runtime::STEP_BUDGET_EXHAUSTED)
    }

    /// A panic the driver raises for the host call native code makes
    /// through `ctx`: at that call, with its native callers' backtrace.
    fn report_at(&mut self, ctx: *mut NativeCtx, message: &str) {
        let code = Arc::clone(&self.program.native);
        let locator = self.locator();
        // SAFETY: the calling native code's live context.
        let mut sites = unsafe { &*ctx }.call_sites();
        let loc = sites
            .first()
            .and_then(|&s| locator.native_site_location(code.site(s)?));
        for &(c, _) in self.rt.native_roots.iter().rev() {
            // SAFETY: a native call in progress keeps its context alive.
            sites.extend(unsafe { &*c }.call_sites());
        }
        let frames = locator.backtrace(&code, sites);
        self.report(message, loc, frames, false);
    }

    /// Run the cleanup pads a panic unwound; a panic in one is reported and
    /// the rest still run.
    fn run_pads(&mut self, pads: Vec<crate::native::NativePad>) {
        if pads.is_empty() {
            return;
        }
        let env = self.env();
        let mut raised = Vec::new();
        self.pads_running += 1;
        crate::native::run_pads(pads, &env, &mut |p| raised.push(p));
        self.pads_running -= 1;
        for p in raised {
            self.native_panic(p);
        }
    }

    /// A panic of this run: printed ([`Self::print_panic`]), then the
    /// fork-join jobs it left out are joined.
    fn report(&mut self, message: &str, loc: Option<String>, frames: Vec<String>, explicit: bool) {
        self.print_panic(message, loc, frames, explicit);
        self.settle_speculative();
    }

    /// Cancel and join the fork-join jobs this run has out. A panic
    /// unwinds a fork-join past its joins (a recursive fork-join runs
    /// arms on its own thread), and its jobs would run on while what they
    /// read is used or dropped under them.
    fn settle_speculative(&mut self) {
        let out = std::mem::take(
            &mut *self
                .rt
                .speculative_out
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        // Nothing will use what they compute: stop them first (#2442).
        for job in &out {
            job.cancel();
        }
        for job in out {
            crate::thread::join_abandoned(self, &job);
        }
    }

    /// Print a panic as the runtime does: `panic: message at loc`, then the
    /// backtrace (an explicit `panic` only under `COIL_BACKTRACE`).
    fn print_panic(
        &mut self,
        message: &str,
        loc: Option<String>,
        frames: Vec<String>,
        explicit: bool,
    ) {
        use std::io::Write;
        self.panicked = true;
        self.panic_message = message.to_string();
        let without_location = std::mem::take(&mut self.panic_without_location);
        if self
            .rt
            .sched
            .as_ref()
            .is_some_and(|s| s.current != crate::task::ROOT)
        {
            // A child task's panic fails its scope, which reports it.
            self.task_panic = Some(message.to_string());
            return;
        }
        if self.quiet {
            return;
        }
        let loc = loc.filter(|_| !without_location);
        let loc_suffix = loc.map(|l| format!(" at {l}")).unwrap_or_default();
        let show =
            !explicit || std::env::var("COIL_BACKTRACE").is_ok_and(|v| !v.is_empty() && v != "0");
        let mut lines: Vec<String> = Vec::new();
        let mut repeats = 0usize;
        for line in frames.into_iter().filter(|_| show) {
            if lines.last() == Some(&line) {
                repeats += 1;
                continue;
            }
            if repeats > 0 {
                lines.push(format!("  ... repeated {repeats} more times"));
                repeats = 0;
            }
            lines.push(line);
        }
        if repeats > 0 {
            lines.push(format!("  ... repeated {repeats} more times"));
        }
        let mut text = format!("panic: {message}{loc_suffix}");
        if !lines.is_empty() {
            text.push('\n');
            text.push_str(&lines.join("\n"));
        }
        if let Some(out) = self.rt.output.as_mut() {
            let _ = write!(out, "{text}");
            let _ = out.flush();
            self.rt.mirror_stderr(&text);
        } else {
            eprintln!("{text}");
            let _ = std::io::stderr().flush();
        }
    }

    fn locator(&self) -> crate::locate::Locator<'_> {
        crate::locate::Locator {
            debug: &self.program.debug,
        }
    }

    /// `--cow-report`: the copies copy-on-write made, by source line, most
    /// first, on stderr.
    pub(crate) fn print_cow_report(&mut self) {
        let Some(sites) = self.rt.heap.get_mut().take_cow_sites() else {
            return;
        };
        let code = Arc::clone(&self.program.native);
        let locator = self.locator();
        let mut by_line: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for (s, n) in sites {
            let at = code
                .site(s)
                .and_then(|site| locator.native_site_location(site))
                .unwrap_or_else(|| format!("site {s}"));
            // The report is by line.
            let at = at
                .rsplit_once(':')
                .filter(|(line, _)| line.contains(':'))
                .map_or(at.clone(), |(line, _)| line.to_string());
            *by_line.entry(at).or_insert(0) += n;
        }
        let mut rows: Vec<(String, u64)> = by_line.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total: u64 = rows.iter().map(|r| r.1).sum();
        let heap = self.rt.heap.get();
        eprintln!(
            "cow-report: {total} copies for {} shares ({} objects copied; each share is a copy a copy-on-assign design makes)",
            heap.cow_shares(),
            heap.cow_copies()
        );
        // A line that copies over and over (a write in a loop to a value
        // something else shares) is worth a borrow or a `Ref<T>`.
        const HOT: u64 = 100;
        for (at, n) in &rows {
            let hint = if *n >= HOT {
                "  <- copied repeatedly: borrow with `let x = mut …` or share through a `Ref<T>`"
            } else {
                ""
            };
            eprintln!("  {n:>10}  {at}{hint}");
        }
    }

    /// `FreeEarly` of `v`: the `drop`s it owes run first. `false` when one
    /// panicked.
    fn free_early(&mut self, v: Value, deep: bool) -> bool {
        if self.rt.heap.rc_counting() {
            // Counts free what dies: the scope's end only runs the `drop`s
            // its owner's last decrement will owe (plan step 7).
            let drops = self.rt.heap.rc_scope_drops(v);
            if !self.run_drops(v, &drops) {
                return false;
            }
            if !self.rt.heap.counting.due.is_empty() {
                GcHost::run_due_drops(self);
            }
            return true;
        }
        let mode = crate::memory::early_free_mode();
        // A strategy that frees nothing still runs the `drop`s a scope's
        // end owes, and gives no memory back.
        let frees = crate::memory::capabilities(self.rt.heap.memory()).frees;
        if !self.rt.finalizer_by_type.is_empty()
            && (mode == crate::memory::EarlyFreeMode::Free || !frees)
        {
            let Some(drops) = self.rt.heap.early_drops(v, deep, &|_| false) else {
                return true;
            };
            if !self.run_drops(v, &drops) {
                return false;
            }
        }
        if frees && mode != crate::memory::EarlyFreeMode::Off {
            self.rt.heap.free_early(
                v,
                deep,
                mode == crate::memory::EarlyFreeMode::Check,
                &|_| false,
            );
        }
        true
    }

    /// Run the `drop`s of `drops` (a free of `v` gives them back), parents
    /// first. `false` when one panicked.
    fn run_drops(&mut self, v: Value, drops: &[crate::memory::Object]) -> bool {
        if drops.is_empty() {
            return true;
        }
        use crate::collect::CleanupStep::*;
        let n = self.rt.ffi_arg_roots.len();
        let mut ok = true;
        for op in crate::collect::cleanup_steps(self.rt, drops.len(), drops.len()) {
            match op {
                Retain(i) => self.rt.heap.rc_retain(Value::from(drops[i].addr())),
                Enter => {
                    self.rt.ffi_arg_roots.push(v);
                    self.rt
                        .ffi_arg_roots
                        .extend(drops.iter().map(|o| Value::from(o.addr())));
                }
                Invoke(i) => {
                    // A panic stops calls but still unwinds all temporary owners.
                    if !ok || self.finalizer_aborted {
                        continue;
                    }
                    let obj = drops[i];
                    let Some(pc) = self.rt.pending_finalizer(obj) else {
                        continue;
                    };
                    let val = Value::from(obj.addr());
                    if self.rt.claim_finalizer(val) {
                        ok = self.call(pc as usize, &[val]).is_some();
                    }
                }
                Leave => self.rt.ffi_arg_roots.truncate(n),
                Release(i) => {
                    self.rt.heap.rc_drop(Value::from(drops[i].addr()));
                }
            }
        }
        ok
    }

    /// Run the `drop`s still owed, as a program's end does.
    pub(crate) fn run_remaining_finalizers(&mut self) {
        if self.rt.finalizer_by_type.is_empty() && !self.rt.closeables {
            return;
        }
        // Plan the entire shutdown batch before invoking anything: a
        // callback can mutate the heap or run another pending callback.
        for (val, pc) in self.shutdown_cleanup_plan() {
            GcHost::run_pending(self, val, pc);
        }
    }

    // The heap walk finishes before callbacks, collection or reclamation.
    // Copy only header and registry facts for the trusted shutdown pass.
    // Its output uses batch indices, never borrowed object pointers.
    fn shutdown_facts(&self, obj: crate::memory::Object) -> [u64; 2] {
        use crate::memory::{CoroState, Object};
        let ty = match obj {
            Object::Instance(gc) => gc.as_ref().type_id,
            Object::Enum(gc) => gc.as_ref().type_id,
            Object::Coroutine(gc) => {
                let c = gc.as_ref();
                let flags = (u64::from(c.closeable) << 33)
                    | (u64::from(c.state == CoroState::Suspended) << 34);
                return [flags, u64::MAX];
            }
            _ => unreachable!("only instances, enums and generators have shutdown records"),
        };
        let pc = self
            .rt
            .finalizer_by_type
            .get(&ty)
            .copied()
            .map_or(u64::MAX, u64::from);
        [u64::from(ty) | (u64::from(obj.is_finalized()) << 32), pc]
    }

    fn shutdown_cleanup_plan(&self) -> Vec<(Value, Option<u32>)> {
        const BATCH: usize = 64;
        let mut queue = Vec::new();
        let mut addresses = [0; BATCH];
        let mut actions = [[0; 2]; BATCH];
        let mut used = 0;
        let mut append = |addresses: &[u64], actions: &mut [[u64; 2]]| {
            if actions.is_empty() {
                return;
            }
            // Pass -1 selects pending shutdown actions for every strategy.
            let frame = [u64::MAX, actions.as_mut_ptr() as u64];
            // SAFETY: the bootstrap reads two frame words and compacts
            // at most actions.len() rows within this exclusive slice.
            let len = unsafe {
                crate::native::bootstrap::cycle_drops(
                    std::ptr::null(),
                    frame.as_ptr() as u64,
                    actions.len() as u64,
                )
            } as usize;
            for &[index, action] in &actions[..len] {
                queue.push((
                    Value::from(addresses[index as usize]),
                    action.checked_sub(2).map(|pc| pc as u32),
                ));
            }
        };
        for obj in self.rt.heap.objects() {
            use crate::memory::Object;
            if !matches!(
                obj,
                Object::Instance(_) | Object::Enum(_) | Object::Coroutine(_)
            ) {
                continue;
            }
            addresses[used] = obj.addr();
            actions[used] = self.shutdown_facts(obj);
            used += 1;
            if used == BATCH {
                append(&addresses, &mut actions);
                used = 0;
            }
        }
        append(&addresses[..used], &mut actions[..used]);
        queue
    }

    /// A `drop` the collector or the program's end ran panicked: the
    /// program ends (under the test harness, only the job stops).
    fn abort_after_finalizer_panic(&mut self) {
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        if self.sync_batch {
            self.finalizer_aborted = true;
            return;
        }
        if !crate::env::exit_trapped() {
            use std::io::Write;
            if let Some(out) = self.rt.output.as_mut() {
                let _ = out.flush();
            }
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
        self.finalizer_aborted = true;
    }

    /// Run `f` with `ctx`'s words rooted.
    fn rooted<R>(&mut self, ctx: *mut NativeCtx, f: impl FnOnce(&mut Self) -> R) -> R {
        self.rt.native_roots.push((ctx, self.depth));
        let out = f(self);
        self.rt.native_roots.pop();
        out
    }

    /// The driver native code passes back.
    ///
    /// # Safety
    /// `raw` is the driver [`Self::env`] gave the call.
    unsafe fn from_raw<'b>(raw: *mut c_void) -> &'b mut Self {
        // SAFETY: as the caller promises.
        unsafe { &mut *raw.cast::<Self>() }
    }

    unsafe fn host_print(raw: *mut c_void, s: &str) {
        // SAFETY: native code passes back the driver it was given.
        unsafe { Self::from_raw(raw) }.rt.print(s);
    }

    unsafe fn host_call_value(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        callee: u64,
        args: &[Value],
        dicts: u32,
        panicked: &mut bool,
    ) -> u64 {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let out = d.rooted(ctx, |d| {
            d.call_value(Value::from(callee), args, dicts as usize)
        });
        *panicked = out.is_none();
        out.unwrap_or_default().bits()
    }

    unsafe fn host_claim(raw: *mut c_void, pc: u32, word: u64) -> u64 {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        if !d.rt.finalizer_pcs.contains(&pc) {
            return 1;
        }
        if d.rt.claim_finalizer(Value::from(word)) {
            2
        } else {
            0
        }
    }

    unsafe fn host_resume(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        handle: u64,
        send: Option<u64>,
        panicked: &mut bool,
    ) -> u64 {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        if let Some(crate::memory::Object::Coroutine(gc)) = d.rt.heap.find_object_by_addr(handle)
            && gc.as_ref().state == crate::memory::CoroState::Done
        {
            d.report_at(ctx, "resumed after completion");
            *panicked = true;
            return 0;
        }
        let out = d.rooted(ctx, |d| d.resume(Value::from(handle), send));
        if std::mem::take(&mut d.gen_waiting) {
            // SAFETY: the running call's context.
            unsafe { (*ctx).park = crate::native::PARK_BELOW };
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            if d.rt.heap.memory() == common::MemoryStrategy::MarkSweep
                && d.gen_running.is_empty()
                && let Some(s) = d.rt.sched.as_ref()
                && s.current != crate::task::ROOT
                && let Some(rec) = s.tasks.get(&s.current)
                && let Some(parent) = rec.coro
                && let Some(crate::task::Block::Cond(key)) = rec.block
                && let Some(generation) = crate::conservative::wasi::caller_generation(ctx)
                && let Some(child) = d.waiting_child(handle)
            {
                let edge = Below {
                    task: s.current,
                    parent: parent.as_ptr() as u64,
                    generation,
                    handle,
                    child,
                    key,
                };
                if let Some(rec) =
                    d.rt.sched
                        .as_mut()
                        .and_then(|s| s.tasks.get_mut(&edge.task))
                {
                    rec.below = Some(Box::new(edge));
                }
            }
        }
        *panicked = out.is_none();
        out.unwrap_or_default().bits()
    }

    /// Run `f`, telling whether it panicked itself: a host call from a
    /// `defer` pad that runs while a panic unwinds starts with `panicked`
    /// already set, and that panic is not the call's (#2312).
    fn fresh_panic<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> (R, bool) {
        let was = std::mem::replace(&mut self.panicked, false);
        let out = f(self);
        let fresh = self.panicked;
        self.panicked |= was;
        (out, fresh)
    }

    unsafe fn host_collect(raw: *mut c_void, ctx: *mut NativeCtx) {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        // A task release or pending drop can reenter before tracing.
        // Discard the publication first. An extra compiled poll must
        // leave that work armed for the existing ordinary safepoint.
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        if (d.rt.sched.is_some() || !d.parked_tasks.is_empty())
            && (d.rt.task_coros_released()
                || d.rt.heap.drops_due()
                || d.rt.heap.get().slab_remote_frees_due()
                || crate::memory::orphans_due())
        {
            let poll = crate::conservative::wasi::withdraw_pressure(ctx);
            use crate::conservative::wasi::Pressure;
            if matches!(poll, Some(Pressure::Compiled | Pressure::CompiledApply)) {
                // SAFETY: this is the live context supplied to host_collect.
                unsafe { (*ctx).gc_due = 1 };
                return;
            }
        }
        crate::conservative::from_here(|| d.rooted(ctx, crate::collect::safepoint));
        // Native code charges no fuel, so a heap over its cap stops it here.
        if d.rt.heap_cap_hit {
            // SAFETY: the running call's context.
            let c = unsafe { &mut *ctx };
            c.trap = crate::native::TRAP_BUDGET;
            c.bail = 1;
        }
    }

    unsafe fn host_gc(raw: *mut c_void, ctx: *mut NativeCtx, panicked: &mut bool) -> u64 {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        if d.rt.heap.drops_due() || d.rt.task_coros_released() || d.rt.gc_in_progress {
            crate::conservative::wasi::withdraw_chain(!d.rt.finalizer_by_type.is_empty());
        }
        let before = d.rt.heap.size();
        let ((), fresh) = crate::conservative::from_here(|| {
            d.fresh_panic(|d| d.rooted(ctx, crate::collect::collect))
        });
        *panicked = fresh;
        before.saturating_sub(d.rt.heap.size()) as u64
    }

    unsafe fn host_free(raw: *mut c_void, ctx: *mut NativeCtx, word: u64, deep: bool) -> bool {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let (freed, fresh) =
            d.fresh_panic(|d| d.rooted(ctx, |d| d.free_early(Value::from(word), deep)));
        freed && !fresh
    }

    /// [`NativeHost::ffi`]: the FFI hook this executable links
    /// ([`crate::start::linked_ffi`]). An AOT executable whose program has
    /// no FFI links none, which leaves out `dload` and its gate.
    unsafe fn host_ffi(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        op: u64,
        operand: u64,
        args: &[Value],
        panicked: &mut bool,
    ) -> Option<u64> {
        match crate::start::linked_ffi() {
            // SAFETY: the caller's.
            Some(hook) => unsafe { hook(raw, ctx, op, operand, args, panicked) },
            // `coil package` links the hook whenever the program has an FFI op.
            None => {
                let _ = (raw, ctx, op, operand, args, panicked);
                eprintln!(
                    "coil: this executable was linked without FFI, but its program made an FFI call"
                );
                std::process::exit(1)
            }
        }
    }

    /// The FFI op itself ([`FFI_HOOK`]).
    unsafe fn run_ffi(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        op: u64,
        operand: u64,
        args: &[Value],
        panicked: &mut bool,
    ) -> Option<u64> {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let arg = |i: usize| args.get(i).copied().unwrap_or_default();
        let was = std::mem::replace(&mut d.panicked, false);
        let out = match op as u8 {
            common::FFI_OP_LOAD => d.rt.ffi_load(arg(0)),
            common::FFI_OP_DECLARE => {
                d.rt.ffi_declare(operand as u32, arg(0), arg(1), arg(2), arg(3))
            }
            common::FFI_OP_ADDR => d.rt.ffi_addr(arg(0), arg(1)),
            common::FFI_OP_CALL => {
                let n = (operand & 0xFFFF) as usize;
                // A call through a C function pointer (#3272): its address,
                // the arguments, then the signature's tags.
                let at = operand & common::FFI_CALL_AT != 0;
                let (lib, func) = (arg(0).bits(), arg(1).as_int() as usize);
                let call_args = args.get(2..2 + n).unwrap_or_default();
                let tags = (operand & (1 << 16) != 0 && !at).then(|| {
                    args.get(2 + n..)
                        .unwrap_or_default()
                        .iter()
                        .map(|v| crate::runtime_ffi::ffi_type_from_value(v, &d.rt.heap))
                        .collect::<Vec<_>>()
                });
                crate::foreign::register(d);
                let out = d.rooted(ctx, |d| {
                    let me = std::ptr::from_mut(d).cast::<c_void>();
                    let mut callback = |offset: u32, aux: u32| {
                        crate::ffi::make_callback(me, offset, aux, Driver::ffi_callback)
                    };
                    if at {
                        let sig: Vec<u32> = args
                            .get(2 + n..)
                            .unwrap_or_default()
                            .iter()
                            .map(|v| v.bits() as u32)
                            .collect();
                        return d.rt.ffi_call_at(arg(1).bits(), call_args, &sig);
                    }
                    d.rt.ffi_call(lib, func, call_args, tags.as_deref(), &mut callback)
                });
                *panicked = d.panicked;
                d.panicked |= was;
                return match out {
                    Ok(v) => Some(v.bits()),
                    Err((_, message)) => {
                        // SAFETY: native code passes its live context.
                        let c = unsafe { &mut *ctx };
                        c.trap = crate::native::TRAP_MESSAGE;
                        // SAFETY: the call set `message` for it.
                        unsafe { *c.message = message };
                        None
                    }
                };
            }
            _ => {
                let call = crate::runtime_ffi::FfiCall::from_words(&d.rt.heap, args);
                crate::foreign::register(d);
                d.rooted(ctx, |d| {
                    // A callback the C function makes runs that body natively.
                    let me = std::ptr::from_mut(d).cast::<c_void>();
                    let mut callback = |offset: u32, aux: u32| {
                        crate::ffi::make_callback(me, offset, aux, Driver::ffi_callback)
                    };
                    d.rt.ffi_invoke(
                        call.lib_addr,
                        call.function_id,
                        &call.args,
                        call.arg_types.as_deref(),
                        &mut callback,
                    )
                })
            }
        };
        *panicked = d.panicked;
        d.panicked |= was;
        Some(out.bits())
    }

    /// [`FFI_LINKED_HOOK`]'s op. `coil package` links it only when the
    /// program makes no call through the runtime.
    unsafe fn run_ffi_linked(
        raw: *mut c_void,
        _ctx: *mut NativeCtx,
        op: u64,
        _operand: u64,
        args: &[Value],
        _panicked: &mut bool,
    ) -> Option<u64> {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let arg = |i: usize| args.get(i).copied().unwrap_or_default();
        let out = match op as u8 {
            common::FFI_OP_LOAD => d.rt.ffi_load_linked(arg(0)),
            common::FFI_OP_DECLARE => d.rt.ffi_declare_linked(arg(0), arg(1)),
            common::FFI_OP_ADDR => d.rt.ffi_addr_linked(arg(0), arg(1)),
            _ => {
                eprintln!(
                    "coil: this executable was linked for direct extern calls only, but its program made a call through the runtime"
                );
                std::process::exit(1)
            }
        };
        Some(out.bits())
    }

    /// [`NativeHost::ffi_struct`]: pack the record `word` into struct `id`'s
    /// bytes at `buf`, make a record of them, or write them into `word`'s
    /// fields, by `mode`.
    unsafe fn host_ffi_struct(
        raw: *mut c_void,
        id: u32,
        word: u64,
        buf: *mut u8,
        mode: u8,
    ) -> Option<u64> {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let rt = &mut *d.rt;
        let layouts = &rt.ffi.struct_layouts;
        let size = layouts.get(id as usize)?.size;
        // SAFETY: native code passes a buffer of the struct's size.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf, size) };
        let heap = rt.heap.get_mut();
        match mode {
            // Numbers and bools without a detour; `string` and `ptr` fields
            // as the runtime's call makes them.
            crate::native::FFI_STRUCT_NEW => {
                crate::ffi::unpack_struct_from(heap, id, layouts, bytes)
                    .or_else(|| crate::ffi::unpack_struct_any(heap, id, layouts, bytes).ok())
                    .map(|v| v.bits())
            }
            crate::native::FFI_STRUCT_INTO => Some(u64::from(crate::ffi::unpack_struct_into(
                heap,
                Value::from(word),
                id,
                layouts,
                bytes,
            ))),
            _ => {
                let word = Value::from(word);
                // Lending fields' data lives until the call's
                // `coil_native_ffi_done`.
                let packed = crate::ffi::pack_struct_into(heap, word, id, layouts, bytes)
                    || crate::native::with_ffi_copies(|c| {
                        c.pack_struct(heap, word, id, layouts, bytes)
                    })
                    .is_ok();
                Some(u64::from(packed))
            }
        }
    }

    /// [`NativeHost::callback`]: a direct extern call's start and end, and a
    /// C callback in it, which runs rooted at the call's context.
    unsafe fn host_callback(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        op: u8,
        a: u64,
        b: u64,
        words: *const u64,
        n: usize,
    ) -> u64 {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        match op {
            crate::native::CB_ENTER => {
                // C may keep a callback and call it on a thread of its own.
                crate::foreign::register(d);
                u64::from(std::mem::replace(&mut d.panicked, false))
            }
            crate::native::CB_LEAVE => {
                let panicked = d.panicked;
                d.panicked |= a != 0;
                u64::from(panicked)
            }
            crate::native::CB_EXPORT => {
                // SAFETY: the export's C entry stored its words.
                let words = unsafe { crate::native::export_words(words, n, b) };
                d.rooted(ctx, |d| d.export_call(a as u32, b, words))
            }
            _ => {
                // SAFETY: the thunk passes its `n` argument words.
                let words = unsafe { std::slice::from_raw_parts(words, n) };
                d.rooted(ctx, |d| d.callback(a as u32, b as u32, words))
            }
        }
    }

    /// An FFI callback into the body at `offset`, of callback signature
    /// `aux`, on the `len` C argument words at `args`
    /// ([`crate::ffi::ProgramCallFn`]): its C result word. A panic in it
    /// stays on the driver, which reports it when the C call returns.
    unsafe fn ffi_callback(
        raw: *mut c_void,
        offset: u32,
        aux: u32,
        args: *const u64,
        len: usize,
    ) -> u64 {
        // SAFETY: the trampoline passes the callback's argument words.
        let words = unsafe { std::slice::from_raw_parts(args, len) };
        if !crate::thread::driver_bound_here(raw.cast()) {
            // C called it on a thread of its own.
            return crate::foreign::callback(offset, aux, words);
        }
        // SAFETY: the driver made the callback and runs the C call, on this thread.
        let d = unsafe { Self::from_raw(raw) };
        d.callback(offset, aux, words)
    }

    /// [`Self::ffi_callback`]'s call: C's words made coil values (a C
    /// string a new string), the call, and its result as C's word.
    pub(crate) fn callback(&mut self, offset: u32, aux: u32, words: &[u64]) -> u64 {
        use common::tag;
        if self.panicked {
            // An earlier callback of this C call panicked: run no more coil.
            return 0;
        }
        let Some((params, ret)) = common::decode_callback_sig(aux) else {
            return 0;
        };
        // A closure callback: C passes back the closure the extern call
        // gave it as the userdata, and the other words are its arguments.
        let closure = params
            .iter()
            .zip(words)
            .find(|&(&t, _)| t == tag::USERDATA)
            .map(|(_, &w)| Value::from(w));
        let mut args = [Value::default(); common::CALLBACK_MAX_PARAMS + 1];
        let mut i = 0;
        for (&t, &w) in params.iter().zip(words) {
            if t == tag::USERDATA {
                continue;
            }
            args[i] = if t == tag::STRING {
                let s = if w == 0 {
                    std::borrow::Cow::Borrowed("")
                } else {
                    // SAFETY: C passes a NUL-terminated string for this parameter.
                    unsafe { std::ffi::CStr::from_ptr(w as *const std::ffi::c_char) }
                        .to_string_lossy()
                };
                let (obj, _) = self.rt.heap.get_mut().alloc(
                    crate::memory::ObjString::from(s.as_ref()),
                    crate::memory::Object::String,
                );
                Value::from(obj.addr())
            } else {
                Value::from(w as i64)
            };
            i += 1;
        }
        // `fn() -> T` takes the unit word.
        let n = i.max(1);
        let out = match closure {
            Some(f) => self.call_value(f, &args[..n], 0).map(|v| v.bits()),
            None => self.call(offset as usize, &args[..n]).map(|(lo, _)| lo),
        };
        let Some(lo) = out else {
            return 0;
        };
        match ret {
            tag::VOID => 0,
            tag::BOOL => u64::from(lo != 0),
            _ => lo,
        }
    }

    /// An `extern fn`'s call (docs/internals/embedding.md): the body at
    /// `offset` of signature `sig` (a [`common::ExportSig`] word) on C's
    /// argument `words`, and its result as C's word. A string argument is a
    /// new string, dropped after the call; a handle argument is the object
    /// the handle holds; a string result is a C string the thread keeps
    /// until the next; an object result is a new handle. `0` after a panic,
    /// or for a bad handle, which `coil_last_error` names.
    pub(crate) fn export_call(&mut self, offset: u32, sig: u64, words: &[u64]) -> u64 {
        use common::ExportType as E;
        if self.panicked {
            return 0;
        }
        let Some(sig) = common::ExportSig::decode(sig) else {
            return 0;
        };
        // The structs' layout ids follow the argument words.
        let (words, ids) = words.split_at(words.len() - sig.struct_count());
        let ids: Vec<u32> = ids.iter().map(|&w| w as u32).collect();
        let Some(sig) = sig.with_struct_ids(&ids) else {
            return 0;
        };
        let out_ptr = match sig.ret {
            E::Struct(_) => words.get(sig.params.len()).copied().unwrap_or(0),
            _ => 0,
        };
        self.release_handles();
        let mut args = Vec::with_capacity(sig.params.len().max(1));
        let mut fresh = Vec::new();
        for (&t, &w) in sig.params.iter().zip(words) {
            args.push(match t {
                E::String => {
                    let s = if w == 0 {
                        std::borrow::Cow::Borrowed("")
                    } else {
                        // SAFETY: C passes a NUL-terminated string for this parameter.
                        unsafe { std::ffi::CStr::from_ptr(w as *const std::ffi::c_char) }
                            .to_string_lossy()
                    };
                    let (obj, _) = self.rt.heap.get_mut().alloc(
                        crate::memory::ObjString::from(s.as_ref()),
                        crate::memory::Object::String,
                    );
                    // An allocation has no owner yet: the call's is this one.
                    let v = Value::from(obj.addr());
                    self.rt.heap.rc_retain(v);
                    fresh.push(v);
                    v
                }
                E::Handle => match crate::embed::handle_value(w) {
                    Some(v) => v,
                    None => {
                        crate::embed::set_last_error(&format!(
                            "coil_handle {w} is not a live handle"
                        ));
                        for v in fresh {
                            self.rt.heap.rc_drop(v);
                        }
                        return 0;
                    }
                },
                E::Struct(id) => match self.export_struct_in(id, w) {
                    Some(v) => {
                        fresh.push(v);
                        v
                    }
                    None => {
                        crate::embed::set_last_error(
                            "an extern struct argument was null, or not a struct of its fields",
                        );
                        for v in fresh {
                            self.rt.heap.rc_drop(v);
                        }
                        return 0;
                    }
                },
                E::Bool => Value::from(i64::from(w & 0xFF != 0)),
                _ => Value::from(w as i64),
            });
        }
        if args.is_empty() {
            // `fn() -> T` takes the unit word.
            args.push(Value::default());
        }
        let n = self.rt.ffi_arg_roots.len();
        self.rt.ffi_arg_roots.extend_from_slice(&fresh);
        let out = self.call(offset as usize, &args);
        self.rt.ffi_arg_roots.truncate(n);
        for v in fresh {
            self.rt.heap.rc_drop(v);
        }
        let Some((lo, _)) = out else {
            return 0;
        };
        match sig.ret {
            E::Void => 0,
            E::Bool => u64::from(lo != 0),
            E::String => {
                let text = match self.rt.heap.find_object_by_addr(lo) {
                    Some(crate::memory::Object::String(s)) => s.as_ref().data.as_str().to_string(),
                    _ => String::new(),
                };
                self.rt.heap.rc_drop(Value::from(lo));
                crate::embed::result_string(&text) as u64
            }
            // The call's owner of the object moves to the handle.
            E::Handle => match crate::embed::new_handle(Value::from(lo)) {
                0 => {
                    crate::embed::set_last_error("no handle could hold the result");
                    self.rt.heap.rc_drop(Value::from(lo));
                    0
                }
                h => h,
            },
            E::Struct(id) => {
                if !self.export_struct_out(id, Value::from(lo), out_ptr) {
                    crate::embed::set_last_error(
                        "an extern fn's struct result had a null `out`, or was not a struct of its fields",
                    );
                }
                self.rt.heap.rc_drop(Value::from(lo));
                0
            }
            _ => lo,
        }
    }

    /// A record of struct `id` made of the C bytes at `ptr`, owned here;
    /// `None` for a null pointer or a layout it cannot read.
    fn export_struct_in(&mut self, id: u32, ptr: u64) -> Option<Value> {
        if ptr == 0 {
            return None;
        }
        let rt = &mut *self.rt;
        let layouts = &rt.ffi.struct_layouts;
        let size = layouts.get(id as usize)?.size;
        // SAFETY: C passes a pointer to a struct of this layout.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
        let v = crate::ffi::unpack_struct_from(rt.heap.get_mut(), id, layouts, bytes)?;
        rt.heap.rc_retain(v);
        Some(v)
    }

    /// Write the record `v` as struct `id`'s C bytes at `ptr`; false for a
    /// null pointer or a record it cannot write.
    fn export_struct_out(&mut self, id: u32, v: Value, ptr: u64) -> bool {
        if ptr == 0 {
            return false;
        }
        let rt = &mut *self.rt;
        let layouts = &rt.ffi.struct_layouts;
        let Some(size) = layouts.get(id as usize).map(|l| l.size) else {
            return false;
        };
        // SAFETY: C passes `out`, room for a struct of this layout.
        let bytes = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, size) };
        crate::ffi::pack_struct_into(rt.heap.get_mut(), v, id, layouts, bytes)
    }

    /// Drop the objects of the handles the host released while Coil could
    /// not run their drops.
    pub(crate) fn release_handles(&mut self) {
        let released = crate::embed::take_released();
        if released.is_empty() {
            return;
        }
        for v in released {
            self.rt.heap.rc_drop(v);
        }
        self.run_due_drops();
    }

    unsafe fn host_invoke(
        raw: *mut c_void,
        ctx: *mut NativeCtx,
        id: u64,
        layout: u64,
        args: &[Value],
    ) -> Option<Invoked> {
        // SAFETY: native code passes back the driver it was given.
        let d = unsafe { Self::from_raw(raw) };
        let fn_id = id as usize;
        match d.rt.natives.get_by_id(fn_id)?.host_op() {
            crate::HostOp::Ordinary => crate::runtime::invoke_ordinary(d, ctx, fn_id, layout, args),
            crate::HostOp::RegisterFinalizer => {
                let word = |i: usize| args.get(i).map_or(0, |v| v.as_int() as u32);
                d.rt.register_finalizer(word(0), word(1));
                Some(Invoked::Value(0))
            }
            // `region` is gone; its frozen hooks do nothing.
            crate::HostOp::RegionEnter | crate::HostOp::RegionExit => Some(Invoked::Value(0)),
            crate::HostOp::Task => Some(match TASKS.get() {
                Some(tasks) => (tasks.op)(d, ctx, fn_id, args),
                // Pushing a task native links the scheduler.
                None => {
                    Invoked::Panic("this executable was linked without the task scheduler".into())
                }
            }),
            crate::HostOp::Restore => {
                let at = args.first().map_or(0, |v| v.as_int() as usize);
                d.rooted(ctx, |d| d.restore_linked(at));
                Some(if d.panicked {
                    Invoked::Unwound
                } else {
                    Invoked::Value(0)
                })
            }
            _ => Some(Invoked::Panic("native driver: unknown host op".into())),
        }
    }
}

/// Tasks: the scheduler natives, waits and the scheduler loop.
impl Driver<'_> {
    /// A scheduler with live tasks: a wait switches tasks (anywhere, a
    /// generator's body too: its fiber stays where it is, under the task's).
    fn tasks_can_switch(&self) -> bool {
        self.rt.sched.as_ref().is_some_and(|s| s.live > 0)
    }

    /// [`TaskLink::op`]: `gen_close` or a scheduler native.
    fn scheduler_op(&mut self, ctx: *mut NativeCtx, fn_id: usize, args: &[Value]) -> Invoked {
        if fn_id == common::TASK_SCOPE_OPEN_ID as usize + GEN_CLOSE_OP {
            let handle = args.first().copied().unwrap_or_default();
            return if self.rooted(ctx, |d| d.close_now(handle)) {
                Invoked::Value(0)
            } else {
                Invoked::Unwound
            };
        }
        self.task_op(ctx, fn_id, args)
    }

    /// Scheduler native `fn_id` (`HostOp::Task`) on `args`.
    fn task_op(&mut self, ctx: *mut NativeCtx, fn_id: usize, args: &[Value]) -> Invoked {
        use crate::task::{Block, STATUS_OK, Scheduler};
        let arg = |i: usize| args.get(i).map_or(0, |v| v.as_int());
        let unit = Invoked::Value(0);
        match fn_id.saturating_sub(common::TASK_SCOPE_OPEN_ID as usize) {
            0 => self.task_scope_open(),
            1 => self.task_scope_close(ctx, arg(0)),
            2 => {
                let msg = self
                    .rt
                    .sched
                    .as_mut()
                    .and_then(|s| s.remove_scope(arg(0)))
                    .and_then(|sc| sc.failed)
                    .unwrap_or_default();
                self.rt.task_drop_idle_scheduler();
                Invoked::Value(self.rt.task_string(msg).bits())
            }
            3 => {
                let coro = match self
                    .rt
                    .heap
                    .find_object_by_addr(args.get(1).copied().unwrap_or_default().bits())
                {
                    Some(crate::memory::Object::Coroutine(gc)) => gc,
                    _ => return Invoked::Panic("task spawn: not a coroutine".into()),
                };
                let Some(s) = self.rt.sched.as_mut() else {
                    return Invoked::Panic("spawn outside a task scope".into());
                };
                if !s.scopes.get(&arg(0)).is_some_and(|sc| !sc.closed) {
                    return Invoked::Panic("spawn on a task scope that has ended".into());
                }
                let id = s.add_task(coro, arg(0));
                // The task's record owns its coroutine until its scope goes
                // ([`crate::task::Scheduler::released`]).
                self.rt
                    .heap
                    .rc_retain(Value::from(crate::memory::Object::Coroutine(coro).addr()));
                Invoked::Value(Value::from(id as i64).bits())
            }
            4 => {
                let id = arg(0) as u64;
                let Some(s) = self.rt.sched.as_mut() else {
                    // Finished and forgotten with its scope.
                    return Invoked::Value(Value::from(STATUS_OK).bits());
                };
                let current = s.current;
                let Some(rec) = s.tasks.get_mut(&id) else {
                    return Invoked::Value(Value::from(STATUS_OK).bits());
                };
                if rec.state.finished() {
                    return Invoked::Value(Value::from(Scheduler::status_of(rec.state)).bits());
                }
                if id == current {
                    return Invoked::Panic("a task cannot join itself".into());
                }
                rec.joiners.push(current);
                if !self.tasks_can_switch() {
                    return Invoked::Panic(
                        "cannot wait for a task inside a native callback".into(),
                    );
                }
                self.wait(ctx, Some(Block::Join(id)))
            }
            5 => {
                let msg = self
                    .rt
                    .sched
                    .as_ref()
                    .and_then(|s| s.tasks.get(&(arg(0) as u64)))
                    .and_then(|r| r.panic.clone())
                    .unwrap_or_default();
                Invoked::Value(self.rt.task_string(msg).bits())
            }
            6 => {
                if !self.tasks_can_switch() {
                    crate::clock::sleep_ms(arg(0));
                    return unit;
                }
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(arg(0).max(0) as u64);
                let s = self.rt.sched.as_mut().expect("tasks_can_switch");
                let current = s.current;
                s.add_timer(current, deadline);
                self.wait(ctx, Some(Block::Sleep))
            }
            7 => {
                if self.tasks_can_switch()
                    && self
                        .rt
                        .sched
                        .as_ref()
                        .is_some_and(|s| !s.run_queue.is_empty())
                {
                    return self.wait(ctx, None);
                }
                unit
            }
            9 => {
                self.rt.task_request_cancel(arg(0) as u64);
                unit
            }
            10 => {
                if let Some(s) = self.rt.sched.as_mut()
                    && let Some(rec) = s.tasks.get_mut(&s.current)
                {
                    rec.shield += 1;
                }
                unit
            }
            11 => self.task_shield_exit(ctx),
            12 => Invoked::Value(Value::from(crate::task::new_cond()).bits()),
            13 => {
                if !self.tasks_can_switch() {
                    return Invoked::Value(Value::from(crate::task::STATUS_DEADLOCK).bits());
                }
                let s = self.rt.sched.as_mut().expect("tasks_can_switch");
                let current = s.current;
                s.cond_waits.entry(arg(0)).or_default().push(current);
                self.wait(ctx, Some(Block::Cond(arg(0))))
            }
            14 => {
                #[cfg(not(target_family = "wasm"))]
                let pair = self.blocked_pair(arg(0));
                if let Some(s) = self.rt.sched.as_mut() {
                    #[cfg(not(target_family = "wasm"))]
                    s.notify_cond(arg(0), |id| {
                        Some(self.tasks.get_mut(&id)?.wait.take()?.record_depth)
                    });
                    #[cfg(target_family = "wasm")]
                    s.notify_cond(arg(0), |_| None);
                }
                #[cfg(not(target_family = "wasm"))]
                if let Some(pair) = pair {
                    self.notify_pair(pair);
                }
                unit
            }
            15 => Invoked::Panic(
                self.contract_failure(ctx, args.first().copied().unwrap_or_default()),
            ),
            _ => Invoked::Panic(format!("HostInvoke: unknown task native id {fn_id}")),
        }
    }

    /// `contract_fail(msg)`: a failed `requires` blames the caller, so the
    /// message names the call site of the function that checks it, through
    /// a dictionary call as through a direct one.
    fn contract_failure(&mut self, ctx: *mut NativeCtx, msg: Value) -> String {
        let ptr = msg.as_ptr::<crate::memory::GcData<crate::memory::ObjString>>();
        // SAFETY: the clause's message is a live string.
        let mut text = unsafe { (*ptr).as_ref() }.to_string();
        let code = Arc::clone(&self.program.native);
        // SAFETY: the calling native code's live context.
        let sites = unsafe { &*ctx }.call_sites();
        // The caller is the first frame below with a source location: a
        // dictionary's adapter between the two is compiler-made and has
        // none (#2503).
        if let Some(loc) = sites
            .iter()
            .skip(1)
            .find_map(|&s| self.locator().native_site_location(code.site(s)?))
        {
            text.push_str(&format!(", called from {loc}"));
        }
        self.panic_without_location = true;
        text
    }

    fn task_scope_open(&mut self) -> Invoked {
        // Every task switches at one level: the driver runs no code nested.
        let s = self
            .rt
            .sched
            .get_or_insert_with(|| Box::new(crate::task::Scheduler::new()));
        Invoked::Value(Value::from(s.open_scope()).bits())
    }

    /// The scope body returned: wait for its children.
    fn task_scope_close(&mut self, ctx: *mut NativeCtx, id: i64) -> Invoked {
        let Some(s) = self.rt.sched.as_mut() else {
            return Invoked::Panic("task scope is not open".into());
        };
        let current = s.current;
        let Some(scope) = s.scopes.get_mut(&id) else {
            return Invoked::Panic("task scope is not open".into());
        };
        if scope.owner != current {
            return Invoked::Panic("a task scope must end in the task that opened it".into());
        }
        scope.closed = true;
        if s.children_finished(id) {
            if s.scopes.get(&id).is_some_and(|sc| sc.failed.is_some()) {
                // `task_scope_error` reads the message, then forgets the scope.
                return Invoked::Value(Value::from(crate::task::STATUS_PANICKED).bits());
            }
            s.remove_scope(id);
            self.rt.task_drop_idle_scheduler();
            return Invoked::Value(Value::from(crate::task::STATUS_OK).bits());
        }
        if !self.tasks_can_switch() {
            return Invoked::Panic("cannot wait for tasks inside a native callback".into());
        }
        self.wait(ctx, Some(crate::task::Block::Scope(id)))
    }

    /// Leaving the last `shield` delivers a cancel that waited for it.
    fn task_shield_exit(&mut self, ctx: *mut NativeCtx) -> Invoked {
        let Some(s) = self.rt.sched.as_mut() else {
            return Invoked::Value(0);
        };
        let current = s.current;
        let Some(rec) = s.tasks.get_mut(&current) else {
            return Invoked::Value(0);
        };
        rec.shield = rec.shield.saturating_sub(1);
        if current == crate::task::ROOT
            || rec.shield > 0
            || rec.cancel != crate::task::Cancel::Requested
            || !self.tasks_can_switch()
        {
            return Invoked::Value(0);
        }
        // The scheduler switches straight back and delivers the cancel.
        self.wait(ctx, None)
    }

    /// A scheduler native's wait: its wake is the native's result.
    fn wait(&mut self, ctx: *mut NativeCtx, block: Option<crate::task::Block>) -> Invoked {
        match self.suspend(ctx, block, true) {
            Some(v) => Invoked::Value(v.bits()),
            None => Invoked::Unwound,
        }
    }

    /// Suspend the current task on `block` (`None`: ready again at once)
    /// with `ctx`'s words rooted: the wake (`0` without `result_slot`, when
    /// the native runs again), or `None` when a cancel came instead.
    fn suspend(
        &mut self,
        ctx: *mut NativeCtx,
        block: Option<crate::task::Block>,
        result_slot: bool,
    ) -> Option<Value> {
        use crate::task::{Cancel, ROOT, TaskState, Wake};
        let parks = crate::native::parks() && self.pads_running == 0;
        let nested = crate::native::parks() && self.pads_running != 0;
        let s = self.rt.sched.as_mut().expect("scheduler");
        let current = s.current;
        if parks && current != ROOT && self.depth != self.task_base {
            self.report(
                "a task cannot wait inside a native callback here (no fibers)",
                None,
                Vec::new(),
                false,
            );
            return None;
        }
        let s = self.rt.sched.as_mut().expect("scheduler");
        let rec = s.tasks.get_mut(&current).expect("current task");
        let mut block = block;
        if rec.cancel == Cancel::Requested && rec.shield == 0 {
            // A cancel waits here: switch out and straight back in, which
            // delivers it.
            rec.timer_seq = None;
            s.drop_wait(current, block);
            block = None;
            s.run_queue.push_front(current);
        }
        let rec = s.tasks.get_mut(&current).expect("current task");
        rec.block = block;
        if block.is_some() {
            rec.state = TaskState::Blocked;
        } else {
            rec.ready();
            rec.wake = Some(if result_slot { Wake::Unit } else { Wake::Retry });
            if s.run_queue.front() != Some(&current) {
                s.run_queue.push_back(current);
            }
        }
        if parks && current != ROOT {
            // The call parks: the host op returns, and the interpreter
            // keeps its frames for the wake.
            // SAFETY: the calling native code's live context.
            unsafe {
                (*ctx).park = crate::native::PARK_WAIT;
                (*ctx).park_word = 0;
            }
            self.park_retry = !result_slot;
            return None;
        }
        self.rt.native_roots.push((ctx, self.depth));
        let out = if current == ROOT || nested {
            Some(self.run_tasks(current))
        } else {
            let direct = result_slot && matches!(block, Some(crate::task::Block::Cond(_)));
            self.fiber_wait(direct.then_some(ctx))
        };
        self.rt.native_roots.pop();
        out
    }

    /// Switch from the running task's fiber to the root's; its wake.
    #[cfg(target_family = "wasm")]
    fn fiber_wait(&mut self, _: Option<*mut NativeCtx>) -> Option<Value> {
        unreachable!("no fibers: a task parks")
    }

    /// Switch from the running task's fiber to the root's; its wake.
    #[cfg(not(target_family = "wasm"))]
    fn fiber_wait(&mut self, condition: Option<*mut NativeCtx>) -> Option<Value> {
        {
            // The wait may be inside a generator's fiber, which stays
            // where it is: the stack bounds and yielder it runs with come
            // back with it.
            let limit = crate::stacks::FIBER_STACK_LIMIT.get();
            let gen_yielder = crate::native::GEN_YIELDER.get();
            let closing = crate::native::GEN_CLOSING.get();
            let y = TASK_YIELDER
                .get()
                .cast::<corosensei::Yielder<TaskResume, u64>>();
            // SAFETY: suspend is inside this context's live host call.
            // Only a machine-code task entry can lend its own record.
            let record = if let Some(ctx) = condition
                && gen_yielder.is_null()
                && self.pads_running == 0
                && self.rt.heap.memory() == common::MemoryStrategy::Counting
                && let Some(c) = (unsafe { ctx.as_ref() })
                && c.entry_data == 0
                && std::ptr::eq(c.code, Arc::as_ptr(&self.program.native))
            {
                c.calls
            } else {
                0
            };
            crate::stacks::fiber_switch_fence(std::ptr::from_mut(self));
            let inner = crate::conservative::suspend_task();
            // SAFETY: set by the running task fiber's body.
            let resumed = unsafe { (*y).suspend(record) };
            crate::conservative::resume_task(inner);
            crate::stacks::FIBER_STACK_LIMIT.set(limit);
            crate::native::GEN_YIELDER.set(gen_yielder);
            crate::native::GEN_CLOSING.set(closing);
            match resumed {
                TaskResume::Wake(v) => Some(v),
                TaskResume::Cancel => None,
            }
        }
    }

    /// The word a suspension point returns for `wake`.
    fn wake_value(&mut self, wake: Option<crate::task::Wake>) -> Value {
        use crate::task::Wake;
        match wake {
            Some(Wake::Status(n)) => Value::from(n),
            Some(Wake::Io(r, layout)) => {
                let heap = &mut self.rt.heap;
                crate::host_enum::with_host_enum_layout(layout, || {
                    crate::io::as_result_unit(heap, r)
                })
            }
            Some(Wake::Unit | Wake::Retry) | None => Value::default(),
        }
    }

    /// Run task `id` until it waits (`Some(false)`) or its body is done
    /// (`Some(true)`). `None`: it has no body to run.
    fn run_task(
        &mut self,
        id: crate::task::TaskId,
        coro: crate::memory::RefCoroutine,
        input: TaskResume,
    ) -> Option<bool> {
        if crate::native::parks() {
            return self.run_parked_task(id, coro, input);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if !self.tasks.contains_key(&id) {
                let fiber = self.new_task_fiber(coro)?;
                self.tasks.insert(id, fiber);
            }
            Some(self.run_task_fiber(id, input))
        }
        #[cfg(target_family = "wasm")]
        unreachable!("no fibers: a task parks")
    }

    fn no_close_edges(&self) -> Option<()> {
        self.check_close_edges(|_, _| false)
    }

    fn check_close_edges(
        &self,
        certified: impl Fn(crate::memory::Object, crate::memory::Object) -> bool,
    ) -> Option<()> {
        let rt = &self.rt;
        // A sweep can decrement counted edges even when a conservative
        // word keeps their target marked. Never let that schedule a
        // generator close. Check the same ownership relation used by
        // reclaim_batch, including indirect paths through other owners.
        let mut children = Vec::new();
        for o in rt.heap.objects() {
            children.clear();
            rt.heap.rc_children(o, &mut children);
            if children.iter().any(|child| {
                matches!(child, crate::memory::Object::Coroutine(_)) && !certified(o, *child)
            }) {
                if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                    eprintln!("coil roots: retained coroutine edge");
                }
                return None;
            }
        }
        Some(())
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn waiting_child(&self, handle: u64) -> Option<(u64, usize)> {
        let crate::memory::Object::Coroutine(gc) = self.rt.heap.find_object_by_addr(handle)? else {
            return None;
        };
        let c = gc.as_ref();
        let entry = self.program.native.lookup(c.resume_ip)?;
        if !entry.generator
            || !c.started
            || c.state != crate::memory::CoroState::Suspended
            || !c.saved_stack.is_empty()
            || c.frame != (0, 0)
        {
            return None;
        }
        c.native
            .as_ref()?
            .call
            .as_ref()?
            .park_id(&entry, crate::native::PARK_WAIT)
    }

    // Check both ends afresh. This proves only which suspended task
    // resumed which waiting generator, not the contents of either stack.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn below_owner(&self, id: crate::task::TaskId) -> Option<(u64, u64)> {
        use crate::task::{Block, Cancel, TaskState};
        let s = self.rt.sched.as_ref()?;
        let rec = s.tasks.get(&id)?;
        let edge = rec.below.as_ref()?;
        let parent = rec.coro?;
        let p = parent.as_ref();
        let parked = self.parked_tasks.get(&id)?;
        let entry = self.program.native.lookup(p.resume_ip)?;
        let (generation, state) = parked.call.park_id(&entry, crate::native::PARK_BELOW)?;
        if id != edge.task
            || edge.parent != parent.as_ptr() as u64
            || edge.parent == edge.handle
            || generation != edge.generation
            || generation >= edge.child.0
            || state == edge.child.1
            || parked.retry
            || !p.started
            || p.state != crate::memory::CoroState::Suspended
            || p.native.is_some()
            || !rec.started
            || rec.state != TaskState::Blocked
            || rec.cancel != Cancel::None
            || rec.shield != 0
            || rec.wake.is_some()
            || rec.block != Some(Block::Cond(edge.key))
            || s.cond_waits
                .get(&edge.key)?
                .iter()
                .filter(|&&t| t == id)
                .count()
                != 1
            || self.waiting_child(edge.handle)? != edge.child
        {
            return None;
        }
        Some((generation, edge.child.0))
    }

    // The single condition waiter has exactly two suspended calls.
    // Validate the complete set before borrowing either inventory.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn wait_pair(
        &self,
        depth: usize,
        out: &mut Vec<u64>,
        attempt: Option<&crate::conservative::wasi::Attempt>,
    ) -> Result<(usize, usize), &'static str> {
        use crate::memory::{CoroState, Object};
        use crate::native::{PARK_BELOW, PARK_WAIT};
        use crate::task::{Block, Cancel, ROOT, TaskState};

        let rt = &self.rt;
        let s = rt.sched.as_ref().ok_or("scheduler")?;
        let root = s.tasks.get(&ROOT).ok_or("root")?;
        if s.current != ROOT
            || s.scopes.len() != 1
            || self.task_base != 0
            || self.pending_wake.is_some()
            || !self.gen_running.is_empty()
            || self.gen_waiting
            || self.park_retry
            || !s.released.is_empty()
            || s.stop_cancelled
            || !s.timers.is_empty()
            || !s.io_waits.is_empty()
            || !s.thread_waits.is_empty()
            || root.state != TaskState::Running
            || root.coro.is_some()
            || root.block.is_some()
            || root.wake.is_some()
            || root.below.is_some()
            || rt.heap.memory() != common::MemoryStrategy::MarkSweep
        {
            return Err("scheduler");
        }
        let (&scope_id, scope) = s.scopes.iter().next().ok_or("scope")?;
        let children = scope.children.as_slice();
        if children.len() > 1
            || s.tasks.len() != children.len() + 1
            || s.live != children.len()
            || scope.unfinished != children.len()
            || scope.owner != ROOT
            || scope.closed
            || scope.failed.is_some()
            || s.tasks.values().any(|r| {
                r.timer_seq.is_some()
                    || r.ending.is_some()
                    || !r.joiners.is_empty()
                    || !r.inner.is_empty()
                    || r.notified_wait.is_some()
                    || r.wait_published
                    || r.mir_wait.is_some()
                    || r.panic.is_some()
                    || r.cancel != Cancel::None
                    || r.shield != 0
            })
        {
            return Err("overlap");
        }
        let child = children.first().copied();
        let bound = match attempt {
            Some(a) => Some((a, a.bind(scope_id, child).ok_or("changed-scope")?)),
            None => None,
        };
        let mut started = 0;
        for &id in children {
            let rec = s.tasks.get(&id).ok_or("child")?;
            if id == ROOT || rec.scope != scope_id || rec.coro.is_none() {
                return Err("child");
            }
            if rec.started {
                let parked = self.parked_tasks.get(&id).ok_or("park")?;
                if parked.retry || parked.wait.is_some() || parked.call.kind != PARK_BELOW {
                    return Err("overlap");
                }
                started += 1;
            }
        }
        if self.parked_tasks.len() != started {
            return Err("park");
        }

        // A fully accounted runnable set (possibly empty) lends no
        // blocked roots. Keep only the caller identity and a generation
        // floor. A missing publication on a blocked child never qualifies.
        if s.run_queue.iter().eq(children) && s.cond_waits.is_empty() {
            if let Some((a, lease)) = bound
                && children.iter().all(|id| {
                    let r = &s.tasks[id];
                    r.state == TaskState::Ready
                        && r.block.is_none()
                        && r.below.is_none()
                        && match r.wake {
                            Some(crate::task::Wake::Status(crate::task::STATUS_OK)) => r.started,
                            None => !r.started,
                            _ => false,
                        }
                })
            {
                // No other suspended or closing owner can accompany
                // this retry. Do not recover words from a withdrawn edge.
                let mut task = child.and_then(|id| s.tasks[&id].coro);
                let mut generator = started != 0;
                for o in rt.heap.objects() {
                    let Object::Coroutine(gc) = o else { continue };
                    if o.is_finalized() {
                        return Err("claimed");
                    }
                    let addr = gc.as_ptr();
                    if task.is_some_and(|t| t.as_ptr() == addr) {
                        task = None;
                    } else if generator
                        && rt.heap.sole_close_registration(addr as u64)
                        && self.waiting_child(addr as u64).is_some()
                    {
                        generator = false;
                    } else {
                        return Err("foreign");
                    }
                }
                if task.is_none() && !generator {
                    a.require_fresh(lease);
                }
            }
            return Err("scheduler");
        }
        if !s.run_queue.is_empty() || started != 1 {
            return Err("scheduler");
        }
        let id = child.ok_or("child")?;
        let rec = &s.tasks[&id];
        let parked = &self.parked_tasks[&id];
        let edge = rec.below.as_ref().ok_or("withdrawn")?;
        if s.cond_waits.len() != 1
            || s.cond_waits.get(&edge.key).map(Vec::as_slice) != Some(&[id])
            || rec.block != Some(Block::Cond(edge.key))
        {
            return Err("queue");
        }

        // Match independently enumerated slots once each, before using
        // the edge. A done or unrelated coroutine is out of scope too.
        let mut parent = None;
        let mut child = None;
        for o in rt.heap.objects() {
            let Object::Coroutine(gc) = o else { continue };
            if o.is_finalized() {
                return Err("claimed");
            }
            let addr = gc.as_ptr() as u64;
            let slot = if addr == edge.parent {
                &mut parent
            } else if addr == edge.handle {
                &mut child
            } else {
                return Err("foreign");
            };
            if slot.replace(gc).is_some() {
                return Err("duplicate");
            }
        }
        let parent = parent.ok_or("missing-task")?;
        let child = child.ok_or("missing-generator")?;
        if rec.coro.map(|c| c.as_ptr()) != Some(parent.as_ptr()) {
            return Err("task");
        }
        let p = parent.as_ref();
        let c = child.as_ref();
        let entry = self
            .program
            .native
            .lookup(p.resume_ip)
            .ok_or("task-entry")?;
        let body = self
            .program
            .native
            .lookup(c.resume_ip)
            .ok_or("generator-entry")?;
        let fiber = c.native.as_ref().ok_or("generator-state")?;
        let call = fiber.call.as_ref().ok_or("generator-call")?;
        // ALLOC_CORO records address hits among the first 64 arguments.
        // Reconcile with actual live slots, never dereference a saved
        // word or interpret a hit as evidence of precise liveness.
        if p.saved_stack.len() != usize::from(entry.arity)
            || p.saved_stack.len() > u64::BITS as usize
        {
            return Err("arguments");
        }
        let mut hits = 0u64;
        for o in rt.heap.objects() {
            for (i, word) in p.saved_stack.iter().enumerate() {
                if word.heap_addr() == o.addr() {
                    hits |= 1u64 << i
                }
            }
        }
        if hits != p.saved_live_mask {
            return Err("saved-mask");
        }
        if p.closeable
            || p.frame != (0, 0)
            || c.saved_live_mask != 0
            || c.state != CoroState::Suspended
            || !rt.closeables
            || !c.closeable
            || !body.cleanup
            || !fiber.cleanup
            || !call.cleanup()
            || !rt.finalizer_by_type.is_empty()
            || !rt.heap.sole_close_registration(edge.handle)
        {
            return Err("registration");
        }
        let (generation, state) = parked.call.park_id(&entry, PARK_BELOW).ok_or("parent")?;
        if bound.is_some_and(|(_, lease)| generation <= lease.after)
            || generation != edge.generation
            || edge.child.1 == state
            || call.park_id(&body, PARK_WAIT) != Some(edge.child)
            || self.below_owner(id) != Some((generation, edge.child.0))
        {
            return Err("stale");
        }
        let (nf, task) = parked.call.inventory(edge.handle).ok_or("task-map")?;
        let (mf, generator) = call.inventory(edge.key as u64).ok_or("generator-map")?;
        if crate::roots::reporting() {
            eprintln!(
                "coil roots: parked pair {generation}/{} task={nf}/{} generator={mf}/{}",
                edge.child.0,
                task.len(),
                generator.len()
            );
        }
        let frames = nf.checked_add(mf).ok_or("depth")?;
        let words = task
            .len()
            .checked_add(generator.len())
            .filter(|&n| n <= crate::roots::limit())
            .ok_or("budget")?;
        // No counted edge may schedule a close as a side effect
        // of sweeping an unreachable owner. Never run cleanup here.
        self.no_close_edges().ok_or("close-edge")?;
        // The blocking ResumeCoro actually holds this suspended
        // handle. Do not rely on a matching scalar elsewhere.
        if !task.contains(&edge.handle)
            || depth == 0
            || depth.checked_add(frames).is_none()
            || out
                .len()
                .checked_add(words)
                .is_none_or(|n| n > crate::roots::limit())
        {
            return Err("coverage");
        }
        out.try_reserve_exact(words).map_err(|_| "reservation")?;
        out.extend_from_slice(task);
        out.extend_from_slice(generator);
        if let Some((a, lease)) = bound {
            a.reconciled(lease);
        }
        Ok((frames, words))
    }

    // The scheduler owns the task handle. The ordinary root snapshot
    // enumerates it separately. Match every blocked record against its
    // queue, parked activation and a complete heap coroutine census.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn wasi_blocked(&self, active: usize, words: &mut Vec<u64>) -> Option<()> {
        use crate::memory::{CoroState, Object};
        use crate::task::{Block, Cancel, ROOT, TaskState};
        let s = self.rt.sched.as_ref()?;
        let root = s.tasks.get(&ROOT)?;
        use crate::conservative::yields::{FRAMES, YieldSet};
        let n = self.parked_tasks.len();
        if n == 0
            || active == 0
            || active.checked_add(n)? > FRAMES
            || s.current != ROOT
            || s.tasks.len() != n + 1
            || s.live != n
            || s.scopes.len() != 1
            || !s.released.is_empty()
            || s.stop_cancelled
            || !s.run_queue.is_empty()
            || !s.timers.is_empty()
            || !s.io_waits.is_empty()
            || !s.thread_waits.is_empty()
            || root.state != TaskState::Running
            || root.block.is_some()
            || root.wake.is_some()
            || root.coro.is_some()
            || !root.joiners.is_empty()
            || !root.inner.is_empty()
            || root.cancel != Cancel::None
            || root.shield != 0
            || self.pending_wake.is_some()
            || self.task_base != 0
            || self.rt.closeables
            || self.rt.heap.memory() != common::MemoryStrategy::MarkSweep
        {
            return None;
        }
        let (&scope_id, scope) = s.scopes.iter().next()?;
        if scope.owner != ROOT
            || scope.closed
            || scope.failed.is_some()
            || scope.unfinished != n
            || scope.children.len() != n
            || s.cond_waits.len() > n
            || s.cond_waits.values().any(|q| q.is_empty())
        {
            return None;
        }
        // Each distinct child must occur on its own queue. Equal totals
        // exclude duplicate and foreign queue entries, even on shared keys.
        let mut expected = [None; FRAMES];
        let mut join = None;
        let mut listed = s.cond_waits.values().map(Vec::len).sum::<usize>();
        for (i, &id) in scope.children.iter().enumerate() {
            let parked = self.parked_tasks.get(&id)?;
            let rec = s.tasks.get(&id)?;
            if id == ROOT
                || scope.children[..i].contains(&id)
                || rec.scope != scope_id
                || parked.wait != rec.block
                || parked.retry
                || !rec.started
                || !rec.wait_published
                || rec.notified_wait.is_some()
                || rec.state != TaskState::Blocked
                || rec.wake.is_some()
                || rec.cancel != Cancel::None
                || rec.shield != 0
                || !rec.inner.is_empty()
                || rec.timer_seq.is_some()
            {
                return None;
            }
            listed = listed.checked_add(rec.joiners.len())?;
            let key = match rec.block? {
                Block::Cond(key) if s.cond_waits.get(&key)?.contains(&id) => key,
                // A cancelled join can leave a stale target list. Require
                // both directions and a separately certified, blocked peer.
                Block::Join(target) if n == 2 && id != target && target != ROOT => {
                    let peer = s.tasks.get(&target)?;
                    if peer.joiners.as_slice() != [id]
                        || !matches!(peer.block, Some(Block::Cond(_)))
                    {
                        return None;
                    }
                    join = Some((id, target));
                    i64::try_from(target).ok()?
                }
                _ => return None,
            };
            expected[i] = Some((rec.coro?.as_ptr(), key, parked));
        }
        if listed != n {
            return None;
        }
        // One heap walk regardless of waiter count. Consume identities
        // exactly once, borrowing only from independently enumerated slots.
        let mut set = YieldSet::default();
        for o in self.rt.heap.objects() {
            let Object::Coroutine(gc) = o else { continue };
            let slot = expected[..n]
                .iter_mut()
                .find(|e| e.is_some_and(|(ptr, _, _)| ptr == gc.as_ptr()))?;
            let (_, key, parked) = slot.take()?;
            let c = gc.as_ref();
            let entry = self.program.native.lookup(c.resume_ip)?;
            if !c.started
                || c.state != CoroState::Suspended
                || c.native.is_some()
                || c.closeable
                || c.frame != (0, 0)
                || c.saved_live_mask != 0
                || entry.arity != 1
                || c.saved_stack.len() != 1
                || c.saved_stack[0].as_int() != key
            {
                return None;
            }
            parked
                .call
                .append_park(&entry, (0, 0), Some(key), active, &mut set, words)?;
        }
        if set.len != n {
            return None;
        }
        if let Some((id, target)) = join
            && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report")
        {
            eprintln!("coil roots: wasi blocked join task={id} target={target}");
        }
        Some(())
    }

    /// [`Self::run_task`] where tasks park.
    fn run_parked_task(
        &mut self,
        id: crate::task::TaskId,
        coro: crate::memory::RefCoroutine,
        input: TaskResume,
    ) -> Option<bool> {
        use crate::native::{RESUME_CANCEL, RESUME_RETRY, RESUME_VALUE};
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        if crate::roots::reporting()
            && self
                .parked_tasks
                .get(&id)
                .is_some_and(|p| p.call.kind == crate::native::PARK_BELOW)
        {
            let cancel = matches!(input, TaskResume::Cancel);
            let held = self
                .rt
                .sched
                .as_ref()
                .and_then(|s| s.tasks.get(&id))
                .is_some_and(|r| r.below.is_some());
            eprintln!("coil roots: below resume task={id} cancel={cancel} held={held}");
        }
        let parked = self.parked_tasks.remove(&id);
        let start = if parked.is_some() {
            None
        } else {
            let c = coro.as_ref();
            let entry = self.program.native.lookup(c.resume_ip)?;
            if c.saved_stack.len() < entry.reads as usize {
                return None;
            }
            let mut words = vec![0u64; entry.arity as usize];
            for (w, v) in words.iter_mut().zip(c.saved_stack.iter()) {
                *w = v.bits();
            }
            coro.payload_mut().started = true;
            Some((entry, words))
        };
        let base = std::mem::replace(&mut self.task_base, self.depth);
        let env = self.env();
        let out = match parked {
            Some(t) => {
                let (word, how) = match input {
                    TaskResume::Cancel => (0, RESUME_CANCEL),
                    TaskResume::Wake(_) if t.retry => (0, RESUME_RETRY),
                    TaskResume::Wake(v) => (v.bits(), RESUME_VALUE),
                };
                if t.call.kind == crate::native::PARK_BELOW {
                    // The wait is in a generator: its resume runs again.
                    self.pending_wake = Some((word, how));
                    t.call.resume(0, RESUME_RETRY, &env)
                } else {
                    t.call.resume(word, how, &env)
                }
            }
            None => {
                let (entry, words) = start.expect("a new task's call");
                crate::native::call_task(&entry, &words, &env)
            }
        };
        if let NativeOutcome::Parked(call, _) = out {
            let certified = call.certifies_wait()
                && !self.park_retry
                && self.rt.heap.memory() == common::MemoryStrategy::Counting;
            #[cfg(not(all(target_arch = "wasm32", target_os = "wasi")))]
            if self.program.native.mir_parks
                && self.rt.heap.memory() == common::MemoryStrategy::MarkSweep
                && !self.park_retry
                && let Some(generation) = call
                    .wait_key()
                    .and_then(crate::conservative::parked_generation)
                && let Some(rec) = self.rt.sched.as_mut().and_then(|s| s.tasks.get_mut(&id))
                && rec.state == crate::task::TaskState::Blocked
                && rec.wake.is_none()
            {
                use crate::task::{Block, MirWait, WaitQueue};
                rec.mir_wait = match rec.block {
                    Some(Block::Cond(key)) => Some(WaitQueue::Condition(key)),
                    Some(Block::Join(target)) => Some(WaitQueue::Join(target)),
                    _ => None,
                }
                .map(|queue| MirWait {
                    task: id,
                    queue,
                    coroutine: coro.as_ptr() as u64,
                    generation,
                });
            }
            #[cfg(not(target_family = "wasm"))]
            if call.kind == crate::native::PARK_BELOW
                && !self.park_retry
                && self.program.native.mir_parks
                && self.rt.heap.memory() == common::MemoryStrategy::MarkSweep
                && self.rt.sched.as_ref().is_some_and(|s| s.current == id)
                && let Some((receipt, _)) = self.mir_pair(id, &call)
                && matches!(receipt.queue, crate::task::WaitQueue::Below(..))
                && let Some(rec) = self.rt.sched.as_mut().and_then(|s| s.tasks.get_mut(&id))
            {
                rec.mir_wait = Some(receipt);
            }
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            let wait =
                if !self.park_retry && self.rt.heap.memory() == common::MemoryStrategy::MarkSweep {
                    call.wait_arg().and_then(|arg| {
                        self.rt
                            .sched
                            .as_mut()?
                            .tasks
                            .get_mut(&id)?
                            .publish_traced_wait(arg)
                    })
                } else {
                    None
                };
            // A waiting generator alone cannot establish the relation.
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            let observe = call.kind == crate::native::PARK_BELOW && crate::roots::reporting();
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            if observe {
                eprintln!(
                    "coil roots: below before task={id} owner={:?}",
                    self.below_owner(id)
                );
            }
            self.parked_tasks.insert(
                id,
                ParkedTask {
                    call,
                    retry: self.park_retry,
                    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
                    wait,
                },
            );
            #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
            if observe {
                eprintln!(
                    "coil roots: below parked task={id} owner={:?}",
                    self.below_owner(id)
                );
            }
            if certified {
                let scheduler = self.rt.sched.as_mut().expect("scheduler");
                scheduler
                    .tasks
                    .get_mut(&id)
                    .expect("parked task")
                    .publish_wait(true);
            }
            self.task_base = base;
            return Some(false);
        }
        self.task_body_done(out);
        self.task_base = base;
        Some(true)
    }

    /// Task `until` waits on the stack, the root's or a `defer`'s: run the
    /// others until it is ready again; its wake. The root stands below a
    /// nested wait and cannot run under it.
    fn run_tasks(&mut self, until: crate::task::TaskId) -> Value {
        use crate::task::{Cancel, ROOT, TaskState};
        loop {
            let s = self.rt.sched.as_mut().expect("scheduler");
            let mut next = None;
            let mut root_ready = false;
            while let Some(id) = s.run_queue.pop_front() {
                if s.tasks
                    .get(&id)
                    .is_some_and(|r| r.state == TaskState::Ready)
                {
                    if id == ROOT && until != ROOT {
                        root_ready = true;
                        continue;
                    }
                    next = Some(id);
                    break;
                }
            }
            if root_ready {
                s.run_queue.push_back(ROOT);
            }
            let Some(id) = next else {
                if !self.rt.task_wait_events() {
                    self.rt.task_deadlock();
                }
                continue;
            };
            if id == until {
                s.current = until;
                let rec = s.tasks.get_mut(&until).expect("waiting task");
                rec.notified_wait = None;
                rec.state = TaskState::Running;
                let wake = rec.wake.take();
                return self.wake_value(wake);
            }
            if self.rt.task_cancel_waits_for_children(id) {
                continue;
            }
            let s = self.rt.sched.as_mut().expect("scheduler");
            s.current = id;
            let rec = s.tasks.get_mut(&id).expect("ready task");
            debug_assert!(!rec.wait_published);
            rec.notified_wait = None;
            rec.mir_wait = None;
            rec.wait_published = false;
            rec.state = TaskState::Running;
            rec.started = true;
            let wake = rec.wake.take();
            let coro = rec.coro.expect("child task");
            let input = if self.rt.task_take_cancel() {
                TaskResume::Cancel
            } else {
                TaskResume::Wake(self.wake_value(wake))
            };
            match self.run_task(id, coro, input) {
                Some(false) => continue,
                Some(true) => {}
                None => {
                    crate::gen_fiber::finish(coro);
                    self.rt.task_end(
                        id,
                        TaskState::Failed,
                        Some("native driver: a task body without native code".into()),
                    );
                    continue;
                }
            }
            // Its body returned, or unwound a panic or a cancel.
            crate::gen_fiber::finish(coro);
            let failed = std::mem::take(&mut self.panicked);
            let msg = self.task_panic.take();
            let cancelling = self
                .rt
                .sched
                .as_ref()
                .and_then(|s| s.tasks.get(&id))
                .is_some_and(|r| r.cancel == Cancel::Unwinding);
            match (failed, msg) {
                (false, _) => {
                    let waiters = self.join_receipts(id);
                    self.rt.task_end(id, TaskState::Done, None);
                    for (key, wait) in waiters.into_iter().flatten() {
                        self.publish_join(id, key, wait);
                    }
                }
                (true, None) if cancelling => self.rt.task_end(id, TaskState::Dropped, None),
                (true, msg) => {
                    self.rt
                        .task_end(id, TaskState::Failed, Some(msg.unwrap_or_default()))
                }
            }
        }
    }

    /// A fiber for task coroutine `coro`, whose body compiled.
    #[cfg(not(target_family = "wasm"))]
    fn new_task_fiber(&mut self, coro: crate::memory::RefCoroutine) -> Option<Box<TaskFiber>> {
        let c = coro.as_ref();
        let entry = self.program.native.lookup(c.resume_ip)?;
        if c.saved_stack.len() < entry.reads as usize {
            return None;
        }
        let mut words = vec![0u64; entry.arity as usize];
        for (w, v) in words.iter_mut().zip(c.saved_stack.iter()) {
            *w = v.bits();
        }
        coro.payload_mut().started = true;
        let stack = match self.task_stacks.pop() {
            Some(s) => s,
            None => crate::stacks::FiberStack::new(
                &self.program.native,
                crate::stacks::FIBER_STACK_BYTES,
            )?,
        };
        use corosensei::stack::Stack as _;
        let stack_limit = stack.limit().get() + 64 * 1024;
        let stack_base = stack.base().get();
        let me = std::ptr::from_mut(self).cast::<c_void>();
        let coro = TaskCoro::with_stack(stack, move |yielder, _first| {
            // SAFETY: the driver outlives its task fibers (it drops them).
            let d = unsafe { &mut *me.cast::<Driver<'static>>() };
            TASK_YIELDER.set(std::ptr::from_ref(yielder).cast());
            let env = d.env();
            let out = crate::native::call(&entry, &words, &env);
            d.task_body_done(out);
        });
        Some(Box::new(TaskFiber {
            coro: Some(coro),
            stack_limit,
            stack_base,
            wait: None,
            yielder: std::ptr::null(),
            native_roots: Vec::new(),
            arg_roots: Vec::new(),
            depth: 0,
            gen_running: Vec::new(),
        }))
    }

    /// A task body's outcome, on its fiber: what it frees, or its panic
    /// (which fails the task) and the `defer`s it unwound.
    fn task_body_done(&mut self, out: NativeOutcome) {
        match out {
            // The task handle owns the user result. The driver consumes
            // the generator step returned by the task body itself.
            NativeOutcome::Done(result) => {
                self.rt.heap.rc_drop(Value::from(result.lo));
            }
            NativeOutcome::Panicked(p) => self.native_panic(p),
            NativeOutcome::Parked(..) => self.report(
                "native driver: a task could not start",
                None,
                Vec::new(),
                false,
            ),
        }
    }

    /// Run task `id`'s fiber with `input` until it waits (`false`) or its
    /// body is done (`true`).
    #[cfg(not(target_family = "wasm"))]
    fn run_task_fiber(&mut self, id: crate::task::TaskId, input: TaskResume) -> bool {
        let f: *mut TaskFiber = &mut **self.tasks.get_mut(&id).expect("a task fiber");
        // SAFETY: the box stays in the map while it runs; only this loop
        // removes fibers.
        let f = unsafe { &mut *f };
        f.wait = None;
        self.swap_roots(f);
        let saved_limit = crate::stacks::FIBER_STACK_LIMIT.replace(f.stack_limit);
        let saved_gen = crate::native::GEN_YIELDER.get();
        let saved_yielder = TASK_YIELDER.replace(f.yielder);
        crate::stacks::fiber_switch_fence(std::ptr::from_mut(self));
        let base = f.stack_base;
        let outer = crate::conservative::enter_task(base);
        let out = f.coro.as_mut().expect("a parked task fiber").resume(input);
        crate::conservative::leave_task(outer);
        f.yielder = TASK_YIELDER.replace(saved_yielder);
        crate::native::GEN_YIELDER.set(saved_gen);
        crate::stacks::FIBER_STACK_LIMIT.set(saved_limit);
        self.swap_roots(f);
        match out {
            corosensei::CoroutineResult::Yield(record) => {
                let scheduler = self.rt.sched.as_mut();
                let task = move || {
                    let rec = scheduler?.tasks.get_mut(&id)?;
                    if !matches!(rec.block, Some(crate::task::Block::Cond(_))) {
                        return None;
                    }
                    let pc = rec.coro?.as_ref().resume_ip;
                    Some((rec, pc))
                };
                // SAFETY: fiber_wait yielded its linked head. The fiber
                // is suspended until the next resume or teardown.
                if record != 0
                    && let Some((homes, rec)) =
                        unsafe { f.wait_homes(record, &self.program.native, task) }
                {
                    f.wait = Some(homes);
                    let mut local = true;
                    f.visit_wait(|addr| local &= self.rt.heap.owns_slot(addr));
                    rec.publish_wait(local);
                    if !rec.wait_published {
                        f.wait = None;
                    }
                }
                false
            }
            corosensei::CoroutineResult::Return(()) => {
                crate::conservative::forget(base);
                let mut f = self.tasks.remove(&id).expect("a task fiber");
                if let Some(coro) = f.coro.take()
                    && self.task_stacks.len() < 8
                {
                    self.task_stacks.push(coro.into_stack());
                }
                true
            }
        }
    }

    /// Last step of main-program shutdown after the finalizer batch and
    /// host guard. No callback, scheduling or stack resumption from here.
    /// A loan alone never owes a decrement. Only consumption of the
    /// complete, unresumed activation replaces its skipped unwind.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn retire_stopped_main_child(&mut self) {
        use crate::memory::{CoroState, Object};
        use crate::task::{Block, Cancel, ROOT, TaskState};

        let heap = &self.rt.heap;
        if !self.panicked
            || self.finalizer_aborted
            || self.pads_running != 0
            || heap.memory() != common::MemoryStrategy::Counting
            || !heap.rc_frees()
            || heap.drops_due()
            || !heap.counting.pending.borrow().is_empty()
            || self.tasks.len() != 1
            || !self.parked_tasks.is_empty()
        {
            return;
        }
        let Some(s) = self.rt.sched.as_ref() else {
            return;
        };
        let Some((&id, fiber)) = self.tasks.iter().next() else {
            return;
        };
        let Some(rec) = s.tasks.get(&id) else { return };
        if s.current != ROOT
            || s.tasks.len() != 2
            || id == ROOT
            || !s.released.is_empty()
            || rec.cancel != Cancel::None
            || !rec.inner.is_empty()
            || !rec.started
            || rec.shield != 0
            || !fiber
                .coro
                .as_ref()
                .is_some_and(|f| f.started() && !f.done())
        {
            return;
        }
        // Restrict this terminal handoff to private, singly owned objects.
        // In particular a shutdown callback may have retained an owner.
        let private = |obj: Object| {
            heap.owns_slot(obj.addr())
                && !obj.is_xheap()
                && !obj.is_shared()
                && !obj.is_pinned()
                && !obj.is_weak_target()
                && obj.rc_count() == 1
        };
        let Some(gc) = rec.coro else { return };
        let task = Object::Coroutine(gc);
        if !private(task) {
            return;
        }
        let c = gc.as_ref();
        if !c.started
            || c.state != CoroState::Suspended
            || c.closeable
            || c.native.is_some()
            || c.frame != (0, 0)
            || c.saved_stack.len() != 1
        {
            return;
        }

        // The fresh wait proof covers every frame acquisition with a
        // distinct counted unwind home and excludes user cleanup pads.
        // Notification destroyed the borrowed map. Only its one-shot
        // receipt permits a fresh check against the live native call.
        let mut words = Vec::new();
        if rec.wait_published
            && rec.notified_wait.is_none()
            && rec.state == TaskState::Blocked
            && matches!(rec.block, Some(Block::Cond(_)))
            && rec.wake.is_none()
        {
            fiber.visit_wait(|addr| words.push(addr));
        } else if let Some(depth) = rec.notified_wait
            && !rec.wait_published
            && fiber.wait.is_none()
            && rec.state == TaskState::Ready
            && rec.block.is_none()
            && matches!(
                rec.wake,
                Some(crate::task::Wake::Status(crate::task::STATUS_OK))
            )
            && s.run_queue.iter().filter(|&&queued| queued == id).count() == 1
        {
            let [(ctx, 0)] = fiber.native_roots.as_slice() else {
                return;
            };
            // SAFETY: suspend installed this context on the live task
            // stack. Only run_tasks can resume this child, and it clears
            // the receipt before switching stacks. Neither record nor
            // fiber can be replaced while this driver holds both maps.
            let Some(ctx) = (unsafe { ctx.as_ref() }) else {
                return;
            };
            if ctx.entry_data != 0
                || !std::ptr::eq(ctx.code, Arc::as_ptr(&self.program.native))
                || fiber
                    .stack_base
                    .checked_sub(depth.get())
                    .map(|addr| addr as u64)
                    != Some(ctx.calls)
            {
                return;
            }
            // SAFETY: the same unresumed host invocation still owns
            // its linked head. Recheck both sites, bounds and masks.
            let current = unsafe {
                fiber.wait_homes(ctx.calls, &self.program.native, || Some(((), c.resume_ip)))
            };
            let Some((homes, ())) = current else { return };
            TaskFiber::visit_homes(&homes, |addr| words.push(addr));
        } else {
            return;
        }
        if words.is_empty()
            || words.iter().enumerate().any(|(i, &addr)| {
                let Some(obj @ Object::Instance(instance)) = heap.find_object_by_addr(addr) else {
                    return true;
                };
                words[..i].contains(&addr)
                    || !private(obj)
                    || !obj.is_finalized()
                    || !heap.class_leaf(instance.as_ref().type_id, instance.as_ref().slot_len())
            })
        {
            return;
        }

        // Counted aliases were excluded above. Also exclude external
        // runtime roots. The task record itself must be the sole root
        // for the coroutine. No host callback runs during this check.
        let mut task_roots = 0;
        let mut rooted = false;
        self.rt.for_each_root(&mut |addr, _| {
            task_roots += usize::from(addr == task.addr());
            rooted |= words.contains(&addr);
        });
        if task_roots != 1 || rooted {
            return;
        }

        // Consume the only continuation and its record. The local list
        // now owns the counts across stack reset. Finish disarms generator
        // close. Normal counted release handles the already-finalized leaves.
        let s = self.rt.sched.as_mut().expect("checked scheduler");
        let rec = s.tasks.get_mut(&id).expect("checked child");
        rec.notified_wait = None;
        rec.wait_published = false;
        rec.coro = None;
        let mut fiber = self.tasks.remove(&id).expect("checked sole task");
        fiber.wait = None;
        drop(fiber);
        crate::gen_fiber::finish(gc);
        for word in words {
            self.rt.heap.rc_drop(Value::from(word));
        }
        self.rt.heap.rc_drop(Value::from(task.addr()));
        self.rt.task_drop_scheduler();
    }

    /// Trade the running side's native calls, argument roots, call depth
    /// and running generators with `f`'s.
    #[cfg(not(target_family = "wasm"))]
    fn swap_roots(&mut self, f: &mut TaskFiber) {
        std::mem::swap(&mut self.rt.native_roots, &mut f.native_roots);
        std::mem::swap(&mut self.rt.ffi_arg_roots, &mut f.arg_roots);
        std::mem::swap(&mut self.depth, &mut f.depth);
        std::mem::swap(&mut self.gen_running, &mut f.gen_running);
    }
}

impl Driver<'_> {
    // A running heap-parked generator has withdrawn its parked box.
    // Its coroutine state alone cannot distinguish this from suspension.
    // Match the driver's handles in call order to the linked MIR contexts.
    #[cfg(not(target_family = "wasm"))]
    fn active_generators(&self, words: &mut Vec<u64>) -> Option<(usize, usize)> {
        use crate::memory::{CoroState, Object};
        let rt = &self.rt;
        if rt.sched.is_some()
            || !self.tasks.is_empty()
            || !self.parked_tasks.is_empty()
            || self.gen_waiting
            || self.park_retry
            || self.panicked
            || !rt.finalizer_by_type.is_empty()
            || !rt.closeables
            || !rt.ffi_arg_roots.is_empty()
            || self.depth != 1
        {
            return None;
        }
        let mut chain = Vec::new();
        chain.try_reserve_exact(self.gen_running.len()).ok()?;
        for v in &self.gen_running {
            let Object::Coroutine(gc) = rt.heap.find_object_by_addr(v.bits())? else {
                return None;
            };
            let c = gc.as_ref();
            let entry = self.program.native.lookup(c.resume_ip)?;
            if gc.as_ptr() as u64 != v.bits()
                || chain.iter().any(|&(h, _)| h == v.bits())
                || !entry.generator
                || !entry.cleanup
                || !c.closeable
                || !c.started
                || c.state != CoroState::Suspended
                || c.native.is_some()
                || c.frame != (0, 0)
                || !c.saved_stack.is_empty()
                || c.saved_live_mask != 0
            {
                return None;
            }
            chain.push((v.bits(), entry.data as u64));
        }
        let active = crate::conservative::generator_buffers(&rt.native_roots, &chain)?;
        let mut keys = Vec::new();
        let mut remaining = self.gen_running.len();
        // Every other coroutine must be an independently yielded generator.
        // No scheduler, task, native stack or pending transition can own it.
        for obj in rt.heap.objects() {
            let Object::Coroutine(gc) = obj else { continue };
            if obj.is_finalized() {
                return None;
            }
            if chain[..self.gen_running.len()]
                .iter()
                .any(|&(h, _)| h == obj.addr())
            {
                remaining = remaining.checked_sub(1)?;
                continue;
            }
            let c = gc.as_ref();
            let entry = self.program.native.lookup(c.resume_ip)?;
            let fiber = c.native.as_ref()?;
            let call = fiber.call.as_ref()?;
            if !entry.generator
                || !entry.cleanup
                || !c.closeable
                || !c.started
                || c.state != CoroState::Suspended
                || !fiber.cleanup
                || fiber.coro.is_some()
                || !c.saved_stack.is_empty()
                || c.saved_live_mask != 0
            {
                return None;
            }
            keys.try_reserve(1).ok()?;
            keys.push(call.yielded_mir(&entry, c.frame)?);
            chain.try_reserve(1).ok()?;
            chain.push((obj.addr(), entry.data as u64));
        }
        if remaining != 0 || !rt.heap.active_close_registrations(&chain) {
            return None;
        }
        self.no_close_edges()?;
        // Include each suspended handle as well as its immutable register,
        // scratch and send copy. A partial set must never reach the sweep.
        if !keys.is_empty() {
            let budget = crate::roots::limit()
                .checked_sub(active)?
                .checked_sub(keys.len())?;
            if !crate::conservative::append_publications(&mut keys, words, budget) {
                return None;
            }
            words.try_reserve(keys.len()).ok()?;
            words.extend(chain[self.gen_running.len()..].iter().map(|&(h, _)| h));
        }
        Some((active, keys.len()))
    }

    // The single waiter cannot resume while the driver signals this
    // condition. Capture identities only, never a borrowed frame view.
    #[cfg(not(target_family = "wasm"))]
    fn blocked_pair(&self, key: crate::task::CondId) -> Option<MirPair> {
        if self.parked_tasks.len() != 1 {
            return None;
        }
        let s = self.rt.sched.as_ref()?;
        if s.current != crate::task::ROOT || !s.run_queue.is_empty() || s.cond_waits.len() != 1 {
            return None;
        }
        let &[id] = s.cond_waits.get(&key)?.as_slice() else {
            return None;
        };
        let parked = self.parked_tasks.get(&id)?;
        if parked.retry || parked.call.kind != crate::native::PARK_BELOW {
            return None;
        }
        let pair = self.mir_pair(id, &parked.call)?;
        (s.tasks.get(&id)?.mir_wait == Some(pair.0)).then_some(pair)
    }

    // ready() withdrew the blocked receipt. A direct condition signal
    // neither dispatches nor writes to either continuation. Channel data
    // stays in the channel buffer and the only wake word is STATUS_OK.
    #[cfg(not(target_family = "wasm"))]
    fn notify_pair(&mut self, (wait, keys): MirPair) {
        use crate::task::{Cancel, MirWait, STATUS_OK, TaskState, WaitQueue, Wake};
        if let WaitQueue::Below(key, handle, _) = wait.queue
            && let Some(s) = self.rt.sched.as_mut()
            && s.cond_waits.is_empty()
            && s.run_queue.len() == 1
            && s.run_queue.front() == Some(&wait.task)
            && let Some(r) = s.tasks.get_mut(&wait.task)
            && r.state == TaskState::Ready
            && r.block.is_none()
            && r.cancel == Cancel::None
            && r.mir_wait.is_none()
            && matches!(r.wake, Some(Wake::Status(STATUS_OK)))
            && let Some((generation, first)) = crate::conservative::renew_pair(keys)
        {
            r.mir_wait = Some(MirWait {
                queue: WaitQueue::NotifiedBelow(key, handle, first),
                generation,
                ..wait
            });
        }
    }

    // A task blocked in ResumeCoro owns the outer call. The actual
    // resume operand must resolve to a separate waiting generator. Its
    // call was parked first. Neither activation can resume while borrowed.
    fn mir_pair(&self, id: u64, call: &crate::native::ParkedCall) -> Option<MirPair> {
        use crate::memory::{CoroState, Object};
        use crate::task::{Block, Cancel, MirWait, ROOT, TaskState, WaitQueue};
        let s = self.rt.sched.as_ref()?;
        let rec = s.tasks.get(&id)?;
        let notified = match (rec.state, rec.block, rec.wake) {
            (TaskState::Blocked, Some(Block::Cond(_)), None) => false,
            (TaskState::Ready, None, Some(crate::task::Wake::Status(crate::task::STATUS_OK)))
                if matches!(rec.mir_wait?.queue, WaitQueue::NotifiedBelow(..)) =>
            {
                true
            }
            _ => return None,
        };
        let parent = rec.coro?;
        let p = parent.as_ref();
        let entry = self.program.native.lookup(p.resume_ip)?;
        let (outer, generation, handle) = call.mir_stop(&entry, crate::native::PARK_BELOW)?;
        let Object::Coroutine(child) = self.rt.heap.find_object_by_addr(handle)? else {
            return None;
        };
        let c = child.as_ref();
        let body = self.program.native.lookup(c.resume_ip)?;
        let fiber = c.native.as_ref()?;
        let leaf = fiber.call.as_ref()?;
        let (inner, first, arg) = leaf.mir_stop(&body, crate::native::PARK_WAIT)?;
        if id == ROOT
            || !rec.started
            || rec.cancel != Cancel::None
            || rec.shield != 0
            || rec.timer_seq.is_some()
            || !p.started
            || p.state != CoroState::Suspended
            || p.native.is_some()
            || p.closeable
            || p.frame != (0, 0)
            || p.saved_stack.len() != usize::from(entry.arity)
            || outer == inner
            || first >= generation
            || (!notified && rec.block != Some(Block::Cond(arg as i64)))
            || handle != child.as_ptr() as u64
            || parent.as_ptr() == child.as_ptr()
            || !body.generator
            || !c.started
            || c.state != CoroState::Suspended
            || !c.saved_stack.is_empty()
            || c.saved_live_mask != 0
            || c.frame != (0, 0)
            || !c.closeable
            || !body.cleanup
            || !fiber.cleanup
            || !leaf.cleanup()
        {
            return None;
        }
        let receipt = MirWait {
            task: id,
            coroutine: parent.as_ptr() as u64,
            generation,
            queue: if notified {
                WaitQueue::NotifiedBelow(arg as i64, handle, first)
            } else {
                WaitQueue::Below(arg as i64, handle, first)
            },
        };
        Some((receipt, [(outer, generation), (inner, first)]))
    }

    // Deliberately separate from ordinary waits. There must be exactly
    // two coroutine slots, one condition or ready entry, and no additional owner.
    fn paired_words(&self, id: u64, parked: &ParkedTask, words: &mut Vec<u64>) -> Option<usize> {
        use crate::memory::Object;
        use crate::task::{Cancel, ROOT, TaskState, WaitQueue};
        let s = self.rt.sched.as_ref()?;
        let r = s.tasks.get(&ROOT)?;
        let rec = s.tasks.get(&id)?;
        let (receipt, mut keys) = self.mir_pair(id, &parked.call)?;
        let handle = match receipt.queue {
            WaitQueue::Below(key, handle, _)
                if s.run_queue.is_empty()
                    && s.cond_waits.len() == 1
                    && s.cond_waits.get(&key)?.as_slice() == [id] =>
            {
                handle
            }
            WaitQueue::NotifiedBelow(_, handle, _)
                if s.cond_waits.is_empty()
                    && s.run_queue.len() == 1
                    && s.run_queue.front() == Some(&id) =>
            {
                handle
            }
            _ => return None,
        };
        if self.gen_waiting
            || self.park_retry
            || parked.retry
            || rec.mir_wait != Some(receipt)
            || s.current != ROOT
            || s.live != 1
            || s.tasks.len() != 2
            || !s.released.is_empty()
            || r.wake.is_some()
            || r.state != TaskState::Running
            || r.coro.is_some()
            || r.mir_wait.is_some()
            || r.block.is_some()
            || s.tasks.values().any(|t| {
                t.cancel != Cancel::None
                    || t.shield != 0
                    || t.ending.is_some()
                    || !t.inner.is_empty()
                    || t.wait_published
                    || t.notified_wait.is_some()
                    || !t.joiners.is_empty()
                    || t.timer_seq.is_some()
            })
            || !self.rt.closeables
            || !self.rt.finalizer_by_type.is_empty()
            || !self.rt.heap.sole_close_registration(handle)
        {
            return None;
        }
        let mut slots = [Some(receipt.coroutine), Some(handle)];
        let parent = rec.coro?;
        let args = &parent.as_ref().saved_stack;
        if args.len() > u64::BITS as usize {
            return None;
        }
        let mut mask = 0u64;
        for o in self.rt.heap.objects() {
            for (i, word) in args.iter().enumerate() {
                if word.heap_addr() == o.addr() {
                    mask |= 1u64 << i
                }
            }
            if matches!(o, Object::Coroutine(_)) {
                if o.is_finalized() {
                    return None;
                }
                slots.iter_mut().find(|v| **v == Some(o.addr()))?.take();
            }
        }
        if slots.iter().any(Option::is_some) || mask != parent.as_ref().saved_live_mask {
            return None;
        }
        self.no_close_edges()?;
        // An incomplete buffer never escapes parked_words into the trace.
        (crate::conservative::append_waits(&mut keys, words)
            && words.len() <= crate::roots::limit())
        .then_some(2)
    }

    // Capture the complete set before task_end withdraws the blocked
    // receipts. A stale join list or a missing activation invalidates it.
    fn join_receipts(&self, target: u64) -> Option<Vec<(usize, crate::task::MirWait)>> {
        use crate::task::{Block, Cancel, TaskState, WaitQueue};
        let s = self.rt.sched.as_ref()?;
        let t = s.tasks.get(&target)?;
        if t.joiners.is_empty()
            || s.current != target
            || t.state != TaskState::Running
            || t.cancel != Cancel::None
        {
            return None;
        }
        let mut waits = Vec::new();
        waits.try_reserve_exact(t.joiners.len()).ok()?;
        for &id in &t.joiners {
            let r = s.tasks.get(&id)?;
            let wait = r.mir_wait?;
            let parked = self.parked_tasks.get(&id)?;
            if r.scope != t.scope
                || r.state != TaskState::Blocked
                || r.cancel != Cancel::None
                || r.block != Some(Block::Join(target))
                || r.wake.is_some()
                || parked.retry
                || wait.task != id
                || wait.queue != WaitQueue::Join(target)
                || wait.coroutine != r.coro?.as_ptr() as u64
            {
                return None;
            }
            waits.push((parked.call.wait_key()?, wait));
        }
        waits.sort_unstable_by_key(|(_, wait)| wait.task);
        if waits.windows(2).any(|w| w[0].1.task == w[1].1.task) {
            return None;
        }
        Some(waits)
    }

    // No dispatch occurs across task_end. The result lives in Task<R>.__value,
    // reached through ordinary roots. Only a scalar status crosses the wake.
    fn publish_join(&mut self, target: u64, key: usize, wait: crate::task::MirWait) {
        use crate::task::{Cancel, MirWait, STATUS_OK, TaskState, WaitQueue, Wake};
        if let Some(s) = self.rt.sched.as_mut()
            && s.tasks
                .get(&target)
                .is_some_and(|t| t.state == TaskState::Done)
            && let Some(r) = s.tasks.get_mut(&wait.task)
            && r.state == TaskState::Ready
            && r.block.is_none()
            && r.cancel == Cancel::None
            && r.mir_wait.is_none()
            && matches!(r.wake, Some(Wake::Status(STATUS_OK)))
            && let Some(generation) = crate::conservative::renew_wait(key, wait.generation)
        {
            r.mir_wait = Some(MirWait {
                queue: WaitQueue::Joined(target),
                generation,
                ..wait
            });
        }
    }

    /// The running root owns the driver exclusively. Every active child
    /// record must occur once across condition, join and ready queues, own a distinct
    /// coroutine and match the publication of its current parked call.
    fn waiting_mir_words(
        &self,
        words: &mut Vec<u64>,
    ) -> Result<std::collections::HashSet<u64>, &'static str> {
        use crate::task::{Block, Cancel, ROOT, STATUS_OK, TaskState, WaitQueue, Wake};
        use std::collections::HashSet;
        let missing = "parked-frames";
        let mut coros = HashSet::new();
        let Some(s) = &self.rt.sched else {
            return if self.parked_tasks.is_empty() {
                Ok(coros)
            } else {
                Err(missing)
            };
        };
        let root = s.tasks.get(&ROOT).ok_or(missing)?;
        let n = self.parked_tasks.len();
        if n == 0
            || s.current != ROOT
            || s.live != n
            || !s.released.is_empty()
            || root.wake.is_some()
            || root.state != TaskState::Running
            || root.coro.is_some()
            || root.block.is_some()
            || root.mir_wait.is_some()
            || s.tasks.values().any(|r| {
                !r.inner.is_empty()
                    || r.cancel != Cancel::None
                    || r.shield != 0
                    || r.ending.is_some()
                    || r.wait_published
                    || r.notified_wait.is_some()
            })
        {
            return Err(missing);
        }
        // One extra record is allowed only for the completed sibling
        // named by every ready joiner. The scheduler still roots its
        // inert coroutine until scope removal.
        let mut completed = None;
        let mut joined = 0;
        let mut ids = HashSet::new();
        let mut keys = Vec::new();
        ids.try_reserve(n).map_err(|_| missing)?;
        coros.try_reserve(n).map_err(|_| missing)?;
        keys.try_reserve_exact(n).map_err(|_| missing)?;
        let blocked = s.cond_waits.iter().flat_map(|(&condition, queue)| {
            queue
                .iter()
                .map(move |&id| (id, WaitQueue::Condition(condition)))
        });
        let notified = s.run_queue.iter().map(|&id| {
            let queue = match s.tasks.get(&id).and_then(|r| r.mir_wait).map(|w| w.queue) {
                Some(q @ WaitQueue::Joined(_)) => q,
                _ => WaitQueue::Notified,
            };
            (id, queue)
        });
        // The target holds only ids. A cancelled joiner can still occur
        // in its former target's list. Require the reverse edge too.
        let joining = s.tasks.iter().flat_map(|(&target, rec)| {
            rec.joiners
                .iter()
                .map(move |&id| (id, WaitQueue::Join(target)))
        });
        for (id, queue) in blocked.chain(notified).chain(joining) {
            if id == ROOT || ids.len() == n || !ids.insert(id) {
                return Err(missing);
            }
            let rec = s.tasks.get(&id).ok_or(missing)?;
            let task = self.parked_tasks.get(&id).ok_or(missing)?;
            let consistent = match queue {
                WaitQueue::Below(..) | WaitQueue::NotifiedBelow(..) => false,
                WaitQueue::Condition(key) => {
                    rec.state == TaskState::Blocked
                        && rec.block == Some(Block::Cond(key))
                        && rec.wake.is_none()
                }
                WaitQueue::Join(target) => {
                    target != ROOT && target != id
                    && rec.state == TaskState::Blocked && rec.block == Some(Block::Join(target))
                    && rec.wake.is_none()
                    // Admit only a direct join on a condition waiter.
                    // Its own queue and publication must also pass this census.
                    && s.tasks.get(&target).and_then(|t| t.mir_wait).is_some_and(|w|
                        matches!(w.queue, WaitQueue::Condition(_) | WaitQueue::Notified))
                }
                WaitQueue::Joined(target) => {
                    let t = s.tasks.get(&target).ok_or(missing)?;
                    let coro = t.coro.ok_or(missing)?;
                    let c = coro.as_ref();
                    joined += 1;
                    *completed.get_or_insert(target) == target
                        && target != ROOT
                        && target != id
                        && t.scope == rec.scope
                        && t.state == TaskState::Done
                        && t.started
                        && t.block.is_none()
                        && t.wake.is_none()
                        && t.mir_wait.is_none()
                        && t.joiners.is_empty()
                        && c.started
                        && c.state == crate::memory::CoroState::Done
                        && c.native.is_none()
                        && c.saved_stack.is_empty()
                        && rec.state == TaskState::Ready
                        && rec.block.is_none()
                        && matches!(rec.wake, Some(Wake::Status(STATUS_OK)))
                }
                WaitQueue::Notified => {
                    rec.state == TaskState::Ready
                        && rec.block.is_none()
                        && matches!(rec.wake, Some(Wake::Status(STATUS_OK)))
                }
            };
            if task.retry || !rec.started || !consistent {
                return Err(missing);
            }
            let addr = rec.coro.ok_or(missing)?.as_ptr() as u64;
            let receipt = rec.mir_wait.ok_or("parked-task")?;
            if receipt.task != id
                || receipt.queue != queue
                || receipt.coroutine != addr
                || !coros.insert(addr)
            {
                return Err("parked-task");
            }
            keys.push((task.call.wait_key().ok_or(missing)?, receipt.generation));
        }
        if (completed.is_some() && joined != n)
            || s.tasks.len() - 1 != n + usize::from(completed.is_some())
        {
            return Err(missing);
        }
        if ids.len() != n
            || keys.len() != n
            || coros.len() != n
            || !crate::conservative::append_waits(&mut keys, words)
        {
            return Err("parked-task");
        }
        Ok(coros)
    }
}

impl Drop for Driver<'_> {
    fn drop(&mut self) {
        // Revoke both kinds of borrowed view before releasing storage.
        if let Some(s) = self.rt.sched.as_mut() {
            let ids = self.parked_tasks.keys();
            #[cfg(not(target_family = "wasm"))]
            let ids = ids.chain(self.tasks.keys());
            for id in ids {
                if let Some(rec) = s.tasks.get_mut(id) {
                    rec.notified_wait = None;
                    rec.mir_wait = None;
                    rec.wait_published = false;
                }
            }
        }
        // Tasks still waiting (the root task panicked): forget them.
        #[cfg(not(target_family = "wasm"))]
        if !self.tasks.is_empty() {
            self.tasks.clear();
            self.rt.task_drop_scheduler();
        }
    }
}

impl GcHost for Driver<'_> {
    fn parked_words(&self, words: &mut Vec<u64>) -> Result<usize, &'static str> {
        use crate::memory::{CoroState, Object};
        // One active MIR entry on a known native stack. Scheduler
        // transitions, nested activations and foreign pads stay opaque.
        if !self.program.native.mir_parks || self.pending_wake.is_some() || self.pads_running != 0 {
            return Err("parked-frames");
        }
        #[cfg(not(target_family = "wasm"))]
        if !self.gen_running.is_empty() {
            let (total, parked) = self.active_generators(words).ok_or("active-generator")?;
            if crate::roots::reporting() {
                eprintln!(
                    "coil roots: active MIR generators={} contexts={} words={total}",
                    self.gen_running.len(),
                    self.rt.native_roots.len()
                );
            }
            // Registered active buffers are scanned separately.
            return Ok(parked);
        }
        if !self.gen_running.is_empty()
            || self.rt.native_roots.len() != 1
            || !crate::conservative::active_mir_buffers()
        {
            return Err("parked-frames");
        }
        if self.parked_tasks.len() == 1
            && let Some((&id, task)) = self.parked_tasks.iter().next()
            && task.call.kind == crate::native::PARK_BELOW
        {
            return self.paired_words(id, task, words).ok_or("parked-task");
        }
        let mut waiters = self.waiting_mir_words(words)?;
        let mut count = 0;
        for obj in self.rt.heap.objects() {
            let Object::Coroutine(gc) = obj else { continue };
            let c = gc.as_ref();
            if waiters.remove(&(gc.as_ptr() as u64)) {
                if !c.started || c.state != CoroState::Suspended || c.native.is_some() {
                    return Err("parked-task");
                }
                count += 1;
                continue;
            }
            if !c.started || c.state == CoroState::Done {
                if c.native.is_some() {
                    return Err("parked-generator");
                }
                continue;
            }
            let call = c
                .native
                .as_ref()
                .and_then(|f| f.call.as_ref())
                .ok_or("parked-generator")?;
            if !call.trace_words(words) {
                return Err("parked-generator");
            }
            count += 1;
        }
        if !waiters.is_empty() {
            return Err("parked-task");
        }
        Ok(count)
    }

    fn rt(&self) -> &Runtime {
        self.rt
    }

    fn rt_mut(&mut self) -> &mut Runtime {
        self.rt
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn wasi_words(&self, pressure: bool) -> Option<Vec<u64>> {
        // Only the main call of a fresh program has no embedding-owned
        // slots. Reject other contexts, unknown owners and any possible
        // callback work before trusting the engine's half of the proof.
        let [(ctx, 1)] = self.rt.native_roots.as_slice() else {
            return None;
        };
        let entry = self.program.native.lookup(self.program.main? as usize)?;
        let snapshot = crate::conservative::wasi::take(*ctx, entry.data, pressure)?;
        let mut words = snapshot.words;
        let frames = snapshot.census_frames;
        let rt = &self.rt;
        if !self.standalone
            || self.depth != 1
            || self.panicked
            || self.pads_running != 0
            || !self.gen_running.is_empty()
            || !rt.heap.counting.due.is_empty()
            || !rt.ffi_arg_roots.is_empty()
            || !rt.ffi.closures.is_empty()
            || !rt.ffi.adopted.is_empty()
        {
            return None;
        }
        // Registration alone cannot run code. Only admit a standalone
        // explicit trace here. The collector must also prove that its
        // actual garbage cannot trigger cleanup before freeing anything.
        if !rt.finalizer_by_type.is_empty()
            && (pressure
                || rt.heap.memory() != common::MemoryStrategy::MarkSweep
                || rt.gc_in_progress
                || rt.task_coros_released()
                || rt.closeables
                || snapshot.mixed_main
                || snapshot.apply_depth.is_some()
                || snapshot.attempt.is_some()
                || rt.sched.is_some()
                || !self.parked_tasks.is_empty()
                || rt.heap.slab_remote_frees_due()
                || crate::memory::orphans_due())
        {
            return None;
        }
        // Automatic tracing accepts only an ordinary threshold poll.
        // Never conflate this with cap enforcement.
        if pressure
            && (rt.heap.memory() != common::MemoryStrategy::MarkSweep
                || !rt.heap.auto_cycles()
                || !rt.heap.cycles_due()
                || rt.heap.over_byte_cap()
                || rt.gc_in_progress
                || rt.task_coros_released())
        {
            return None;
        }
        if rt.sched.is_some() || !self.parked_tasks.is_empty() {
            if let Some(depth) = snapshot.apply_depth {
                // A resolved mixed poll also needs the one-shot receipt.
                // Neither path may reuse parked words from a previous pass.
                use crate::conservative::wasi::Pressure;
                if pressure
                    && !matches!(
                        (
                            snapshot.trigger,
                            snapshot.attempt.is_some(),
                            snapshot.compiled_chain
                        ),
                        (Some(Pressure::Applied), false, false)
                            | (Some(Pressure::Resolved), true, true)
                    )
                {
                    return None;
                }
                if rt.gc_in_progress
                    || rt.heap.drops_due()
                    || rt.task_coros_released()
                    || rt.heap.get().slab_remote_frees_due()
                    || crate::memory::orphans_due()
                {
                    return None;
                }
                let pair = self.wait_pair(depth, &mut words, snapshot.attempt.as_ref());
                if crate::roots::reporting() {
                    eprintln!("coil roots: parked reconciliation {pair:?}");
                }
                let (parked, _) = pair.ok()?;
                if crate::roots::reporting() {
                    let kind = if pressure { " pressure" } else { "" };
                    eprintln!(
                        "coil roots: wasi applied wait{kind} active={depth} parked={parked} words={}",
                        words.len()
                    );
                }
                return Some(words);
            }
            let active = frames?;
            self.wasi_blocked(active, &mut words)?;
            if pressure {
                self.no_close_edges()?;
                if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                    eprintln!(
                        "coil roots: wasi blocked pressure frames={active} total={}",
                        words.len()
                    );
                }
            }
            return Some(words);
        }
        // Only after excluding all scheduler owners can the single
        // active entry supply depth for the heap generator census.
        let frames = if snapshot.mixed_main { Some(1) } else { frames };
        // Resolved pressure is certified only by the scheduler census.
        if snapshot.trigger == Some(crate::conservative::wasi::Pressure::Resolved) {
            return None;
        }
        // Never run a close to obtain a snapshot or treat a counted
        // mask as a tracing map.
        // Enumerate the heap independently of offers. Match delegated
        // children only after validating every park, in either heap order.
        use crate::conservative::yields::{FRAMES, Owner};
        let mut owners = [Owner::default(); FRAMES];
        let active_words = words.len();
        let mut set = crate::conservative::yields::YieldSet::default();
        for o in rt.heap.objects() {
            let crate::memory::Object::Coroutine(gc) = o else {
                continue;
            };
            let active = frames?;
            let c = gc.as_ref();
            let handle = gc.as_ptr() as u64;
            let witnessed = words[..active_words].contains(&handle);
            if !c.started
                || !c.saved_stack.is_empty()
                || (c.closeable && !rt.closeables)
                || (!witnessed
                    && (!snapshot.mixed_main || c.state != crate::memory::CoroState::Suspended))
            {
                return None;
            }
            match c.state {
                crate::memory::CoroState::Suspended => {
                    let fiber = c.native.as_ref()?;
                    let entry = self.program.native.lookup(c.resume_ip)?;
                    if !entry.generator || fiber.cleanup != c.closeable {
                        return None;
                    }
                    let call = fiber.call.as_ref()?;
                    if snapshot.mixed_main && !call.mixed_yield() {
                        return None;
                    }
                    let child = call.delegation();
                    if child.is_some() && !snapshot.mixed_main {
                        return None;
                    }
                    *owners.get_mut(set.len)? = Owner {
                        handle,
                        active: witnessed,
                        child,
                    };
                    call.append_park(&entry, c.frame, None, active, &mut set, &mut words)?;
                }
                crate::memory::CoroState::Done if c.native.is_none() && c.frame == (0, 0) => {}
                _ => return None,
            }
        }
        if !set.covers(&owners[..set.len]) {
            return None;
        }
        if rt.closeables && frames.is_none() {
            // The flag records past registrations, even after the last
            // coroutine was freed. Require an activation certified
            // for a complete census even after the last generator ran.
            return None;
        }
        // Like a pressure poll, a nested collection must never schedule
        // a close while borrowing parked owners from its caller chain.
        if pressure && rt.closeables && set.len == 0 {
            return None;
        }
        if set.len != 0 && (pressure || snapshot.compiled_chain) {
            self.check_close_edges(|parent, child| {
                if !parent.is_traced() {
                    // The counted delegator cannot be swept.
                    return owners[..set.len].iter().any(|owner| {
                        owner.handle == parent.addr()
                            && owner.child.is_some_and(|edge| edge.handle == child.addr())
                    });
                }
                // A local traced pointer vector whose exact address is in
                // the active snapshot is a direct mark seed. This sweep
                // cannot drop any of its edges, even repeated aliases.
                // Never use an element to certify a park: the heap walk
                // above must already have accepted the active handle and
                // its current suspension or frame-free completion.
                let crate::memory::Object::Array(array) = parent else {
                    return false;
                };
                let array = array.as_ref();
                snapshot.mixed_main
                    && !pressure
                    && !parent.is_xheap()
                    && !child.is_xheap()
                    && !parent.is_pinned()
                    && !child.is_pinned()
                    && !child.is_traced()
                    && rt.heap.owns_slot(child.addr())
                    && array.lanes() == 1
                    && array.gc_elem_kind() == common::WORD_POINTER
                    && words[..active_words].contains(&parent.addr())
                    && words[..active_words].contains(&child.addr())
            })?;
        }
        if set.len > 0 && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            eprintln!(
                "coil roots: wasi census parked={} total={}",
                set.len,
                words.len()
            );
        }
        if snapshot.trigger == Some(crate::conservative::wasi::Pressure::Applied)
            && let Some(n) = snapshot.apply_depth
            && crate::roots::reporting()
        {
            eprintln!(
                "coil roots: wasi interp apply pressure frames={n} words={}",
                words.len()
            );
        }
        if snapshot.trigger == Some(crate::conservative::wasi::Pressure::Interpreter)
            && let Some(n) = frames
            && n > 1
            && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report")
        {
            eprintln!(
                "coil roots: wasi interp pressure frames={n} words={}",
                words.len()
            );
        }
        Some(words)
    }

    /// The generators whose fibers run now; the Runtime's roots are the
    /// rest.
    fn host_roots(&self, visit: &mut dyn FnMut(HostRoot)) {
        use crate::memory::RootKind;
        for v in &self.gen_running {
            visit(HostRoot(v.heap_addr(), RootKind::Ambiguous));
        }
        // A task is a scheduler root, never a generator close candidate.
        // The single-threaded scheduler cannot run or wake it in this walk.
        if !self.parked_tasks.is_empty()
            && self.rt.heap.memory() == common::MemoryStrategy::Counting
            && let Some(s) = self.rt.sched.as_ref()
        {
            for (id, parked) in &self.parked_tasks {
                if s.tasks
                    .get(id)
                    .is_some_and(|r| r.wait_published && r.state == crate::task::TaskState::Blocked)
                {
                    parked
                        .call
                        .visit_wait_roots(|addr| visit(HostRoot(addr, RootKind::Pinned)));
                }
            }
        }
        // The task side not running: its argument roots. Frames, running
        // or parked, own counts for what they hold.
        #[cfg(not(target_family = "wasm"))]
        for (id, f) in &self.tasks {
            if f.wait.is_some()
                && self
                    .rt
                    .sched
                    .as_ref()
                    .and_then(|s| s.tasks.get(id))
                    .is_some_and(|r| r.wait_published && r.state == crate::task::TaskState::Blocked)
            {
                f.visit_wait(|addr| visit(HostRoot(addr, RootKind::Pinned)));
            }
            for v in f.arg_roots.iter().chain(&f.gen_running) {
                visit(HostRoot(v.heap_addr(), RootKind::Ambiguous));
            }
        }
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn accepts_sync(&self, ty: u32, fields: usize) -> bool {
        !self.sync_batch
            && !self.finalizer_aborted
            && !crate::env::exit_trapped()
            && !self.rt.gc_deferred
            && ty != 0
            && self.rt.finalizer_by_type.get(&ty).is_some_and(|&pc| {
                self.rt.finalizer_pcs.contains(&pc)
                    && self
                        .program
                        .native
                        .synchronous_drop(pc, self.rt.statics.len(), fields)
            })
    }
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn finish_sync(&mut self, due: &[u64]) {
        // Single-use publication was consumed in wasi_words. No second
        // sweep until the caller publishes again. Keep the whole batch
        // grounded through the last invocation, including a terminal error.
        assert_eq!(self.rt.heap.counting.due, due);
        self.rt.heap.counting.due.clear();
        crate::conservative::wasi::withdraw_chain(true);
        self.sync_batch = true;
        self.rt.gc_in_progress = true;
        crate::collect::run_cleanup(self, due, None);
        self.rt.gc_in_progress = false;
        self.sync_batch = false;
        crate::conservative::wasi::withdraw_chain(true);
        if self.finalizer_aborted {
            self.abort_after_finalizer_panic();
        }
        assert!(self.rt.heap.counting.due.is_empty());
    }

    fn run_due_drops(&mut self) {
        // Removed task records let go of their coroutines.
        if let Some(released) = self
            .rt
            .sched
            .as_mut()
            .map(|s| std::mem::take(&mut s.released))
            && !released.is_empty()
        {
            for coro in released {
                self.rt
                    .heap
                    .rc_drop(Value::from(crate::memory::Object::Coroutine(coro).addr()));
            }
        }
        // A `drop` may release more: until none is left.
        loop {
            let due = self.rt.heap.take_rc_due();
            if due.is_empty() {
                return;
            }
            crate::collect::run_cleanup(self, &due, None);
        }
    }

    fn run_pending(&mut self, val: Value, pc: Option<u32>) {
        let Some(pc) = pc else {
            return self.close_generator(val);
        };
        if self.finalizer_aborted || !self.rt.claim_finalizer(val) {
            return;
        }
        let was = std::mem::replace(&mut self.panicked, false);
        let n = self.rt.ffi_arg_roots.len();
        self.rt.ffi_arg_roots.push(val);
        let _ = self.call(pc as usize, &[val]);
        self.rt.ffi_arg_roots.truncate(n);
        if self.panicked {
            self.abort_after_finalizer_panic();
            return;
        }
        self.panicked = was;
    }
}

impl crate::gen_fiber::GenHost for Driver<'_> {
    fn rt(&mut self) -> &mut Runtime {
        self.rt
    }

    #[cfg(not(target_family = "wasm"))]
    fn gen_stacks(&mut self) -> &mut Vec<crate::stacks::FiberStack> {
        &mut self.gen_stacks
    }

    fn gen_running(&mut self) -> &mut Vec<Value> {
        &mut self.gen_running
    }

    fn pending_wake(&mut self) -> Option<&mut Option<(u64, u64)>> {
        Some(&mut self.pending_wake)
    }

    fn native_env(&mut self) -> NativeEnv {
        self.env()
    }

    fn switches_in_fibers(&self) -> bool {
        true
    }
}

impl HostEnv for Driver<'_> {
    fn rt(&mut self) -> &mut Runtime {
        self.rt
    }

    fn frame_depth(&self) -> usize {
        self.depth
    }

    fn can_switch(&self) -> bool {
        self.tasks_can_switch()
    }

    /// The root task waits where it is (the scheduler runs there); a
    /// child parks its fiber.
    fn on_fiber(&self) -> bool {
        true
    }

    fn park(
        &mut self,
        ctx: *mut NativeCtx,
        block: Option<crate::task::Block>,
        result_slot: bool,
    ) -> Option<Value> {
        // Only a live scheduler switches, and only a linked one is live.
        TASKS
            .get()
            .and_then(|tasks| (tasks.park)(self, ctx, block, result_slot))
    }

    fn collect(&mut self, ctx: *mut NativeCtx) -> bool {
        crate::conservative::from_here(|| self.rooted(ctx, crate::collect::collect));
        self.panicked
    }
}

#[test]
fn shutdown_selects_pending_actions_in_coil() {
    // (Type + header flags, registered PC or absent). Include PC zero,
    // an untagged value, an explicit drop and both generator conditions.
    let mut rows: [[u64; 2]; 9] = [
        [1, 0],
        [0, 7],
        [1 | (1 << 32), 8],
        [2, u64::MAX],
        [1 << 33, u64::MAX],
        [1 << 34, u64::MAX],
        [3 << 33, u64::MAX],
        [u32::MAX as u64, u32::MAX as u64],
        [3, 12],
    ];
    let frame = [u64::MAX, rows.as_mut_ptr() as u64];
    // SAFETY: exclusive two-word rows, compacted in place.
    let n = unsafe {
        crate::native::bootstrap::cycle_drops(
            std::ptr::null(),
            frame.as_ptr() as u64,
            rows.len() as u64,
        )
    };
    assert_eq!(n, 4);
    assert_eq!(
        &rows[..4],
        &[[0, 2], [6, 1], [7, u32::MAX as u64 + 2], [8, 14]]
    );

    // Ordinary collector passes still carry precomputed actions.
    let mut rows = [[42u64, 0], [55, 7]];
    for (pass, expected) in [(1, u64::MAX), (0, 1)] {
        let frame = [pass, rows.as_mut_ptr() as u64];
        // SAFETY: the same two-word contract as above.
        let n = unsafe {
            crate::native::bootstrap::cycle_drops(std::ptr::null(), frame.as_ptr() as u64, 2)
        };
        assert_eq!(n, expected);
    }
    assert_eq!(rows[0], [55, 7]);
}

#[test]
fn shutdown_snapshot_preserves_slab_order_and_claims_for_every_strategy() {
    use crate::memory::{ObjInstance, Object};
    use common::MemoryStrategy::{Arena, Counting, MarkSweep, NoFree};

    for memory in [Counting, Arena, MarkSweep, NoFree] {
        let mut rt = Runtime::new();
        rt.heap.set_memory(memory);
        rt.register_finalizer(7, 42);
        let mut pending = Vec::new();
        // Cross two full batches with unregistered and already claimed peers.
        for i in 0..141 {
            let ty = if i % 3 == 0 { 8 } else { 7 };
            let (obj, _) = rt.heap.alloc(
                ObjInstance::with_type_id_and_fields(ty, 1),
                Object::Instance,
            );
            let v = Value::from(obj.addr());
            rt.heap.rc_retain(v);
            if i % 3 == 1 {
                assert!(rt.claim_finalizer(v));
            } else if i % 3 == 2 {
                pending.push(obj.addr());
            }
        }
        let expected: Vec<_> = rt
            .heap
            .objects()
            .map(|obj| obj.addr())
            .filter(|a| pending.contains(a))
            .collect();
        assert_eq!(expected.len(), 47);
        let program = DriverProgram {
            startup: Arc::default(),
            main: None,
            constants: Arc::default(),
            native: Arc::new(NativeCode::new(vec![], vec![])),
            debug: Arc::default(),
            thread_program: None,
            shared_print: None,
        };
        let driver = Driver::new(&mut rt, program);
        for _ in 0..2 {
            // Planning alone must not claim any callback.
            let plan = driver.shutdown_cleanup_plan();
            assert!(plan.iter().all(|(_, pc)| *pc == Some(42)));
            assert_eq!(
                plan.iter().map(|(v, _)| v.bits()).collect::<Vec<_>>(),
                expected,
                "{memory:?}"
            );
        }
    }
}
