//! Stops in a program running as native code: the debugger's half of
//! [`coil_native::stops`].
//!
//! The program runs on a thread of its own and calls [`hook`] before each op
//! of its bodies. At a stop that thread waits in the call, with its stacks as
//! they are, and the debugger reads them from the session's thread: each
//! frame's record (its op and its locals' words), the heap, and the runtime's
//! tasks through the functions of [`common::RUNTIME_DEBUG_ENTRIES`].
//!
//! Which frames are live is worked out from the addresses of their records:
//! a stack grows down, so a frame that runs has ended every one of its
//! stack's that is below it. A task and a generator have stacks of their own.
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use coil_native::CoilJit;
use coil_native::stops::{EVENT_LEAVE, EVENT_OP, NOT_BOUND};
use common::{DEBUG_KINDS, DEBUG_OBJECT_WORDS, DEBUG_TASK_WORDS, MemoryStrategy, Value, memory_layout as layout};
use common::rt_layout::layout_value;

use crate::control::{DebugController, StopReason};

/// A heap object. Its words have no types of their own.
#[derive(Clone)]
#[cfg_attr(debug_assertions, derive(Debug))]
pub enum DebugObject {
    Str(String),
    /// Class instance: its fields in declaration order.
    Instance { fields: Vec<Value> },
    Array(Vec<Value>),
    /// An array whose elements are rows of words: tuples of numbers.
    Rows(Vec<Vec<Value>>),
    Tuple(Vec<Value>),
    Enum { tag: u32, payload: Vec<Value> },
    /// Some other object kind (stream, thread, …).
    Other(&'static str),
}

/// A task of the scheduler (DAP lists them as threads).
#[derive(Clone, Debug)]
pub struct DebugTask {
    pub id: u64,
    /// `main` for the root task, else `task N`.
    pub name: String,
    /// `running`, `ready`, `blocked (join)`, …
    pub state: String,
    pub frames: DebugTaskFrames,
}

/// Where a task's call chain is.
#[derive(Clone, Debug)]
pub enum DebugTaskFrames {
    /// The running task's, by frame index, bottom first.
    Live(std::ops::Range<usize>),
    /// A suspended task's: the ops its frames stand at, bottom first.
    Saved(Vec<usize>),
}

/// The heap at a stop, as `info memory` shows it: the program's strategy,
/// its live objects by kind and by who frees them, and what its collector
/// and regions did.
#[derive(Clone, Debug, Default)]
pub struct DebugMemory {
    /// The strategy's name on `fn main` (`Counting`, `Arena`, …).
    pub strategy: &'static str,
    /// Its `--memory` name (`rc`, `arena`, …).
    pub flag: &'static str,
    pub objects: usize,
    pub bytes: usize,
    /// Objects a count frees (every one under `Counting`; resource objects
    /// under the others).
    pub counted: usize,
    /// Objects the tracing collector frees (`MarkSweep`).
    pub traced: usize,
    /// Objects no count change touches and no collector frees: constants,
    /// and under the arena every object but a resource.
    pub immortal: usize,
    /// Live objects and their bytes by kind, the most bytes first.
    pub by_kind: Vec<(&'static str, usize, usize)>,
    /// Collections run on this heap (the cycle collector's or the tracing
    /// collector's).
    pub collections: u64,
    /// Regions open at the stop.
    pub regions: usize,
}

/// What the debugger knows of the program, and every run shares.
pub struct Ops {
    /// `(file, line)` of each op.
    pub lines: Vec<Option<(u32, u32)>>,
    /// Each body's first op, in order, with the locals of its frames' records
    /// and whether it is a generator's.
    pub bodies: Vec<BodyOps>,
    pub memory: MemoryStrategy,
}

pub struct BodyOps {
    pub first: u32,
    pub locals: Vec<u32>,
    pub generator: bool,
}

impl Ops {
    fn body(&self, op: usize) -> Option<&BodyOps> {
        let after = self.bodies.partition_point(|b| b.first as usize <= op);
        self.bodies.get(after.checked_sub(1)?)
    }
}

/// The runtime's functions for a debugger ([`common::RUNTIME_DEBUG_ENTRIES`]).
#[derive(Clone, Copy)]
struct Runtime {
    place: unsafe extern "C" fn(u64, u64) -> u64,
    resumer: unsafe extern "C" fn(u64) -> u64,
    tasks: unsafe extern "C" fn(u64, u64, u64) -> u64,
    object: unsafe extern "C" fn(u64, u64) -> u64,
    message: unsafe extern "C" fn(u64) -> u64,
    objects: unsafe extern "C" fn(u64, u64, u64) -> u64,
}

impl Runtime {
    fn of(jit: &CoilJit) -> Result<Self, String> {
        let at = |name: &str| jit.symbol(name).ok_or_else(|| format!("the runtime written in Coil has no `{name}`"));
        // SAFETY: each has the C signature `RUNTIME_DEBUG_ENTRIES` names:
        // that many words, and one back.
        unsafe {
            Ok(Self {
                place: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64, u64) -> u64>(at("coil_debug_place")?),
                resumer: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64) -> u64>(at("coil_debug_resumer")?),
                tasks: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64, u64, u64) -> u64>(at("coil_debug_tasks")?),
                object: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64, u64) -> u64>(at("coil_debug_object")?),
                message: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64) -> u64>(at("coil_debug_message")?),
                objects: std::mem::transmute::<*const u8, unsafe extern "C" fn(u64, u64, u64) -> u64>(at("coil_debug_objects")?),
            })
        }
    }

    /// The stack `ctx` runs on now.
    fn stack(&self, ctx: u64) -> Stack {
        let mut out = [0u64; 3];
        // SAFETY: `ctx` is the running program's; it writes three words.
        unsafe { (self.place)(ctx, out.as_mut_ptr() as u64) };
        match out {
            [_, _, generator] if generator != 0 => Stack::Generator(generator),
            [task, ..] => Stack::Task(task),
        }
    }

    /// Each task not finished: `DEBUG_TASK_WORDS` words, by id.
    fn task_rows(&self, ctx: u64) -> Vec<[u64; DEBUG_TASK_WORDS]> {
        let mut rows = vec![[0u64; DEBUG_TASK_WORDS]; 64];
        loop {
            // SAFETY: the stopped program's context; it writes no more rows
            // than there are.
            let n = unsafe { (self.tasks)(ctx, rows.as_mut_ptr() as u64, rows.len() as u64) } as usize;
            if n <= rows.len() {
                rows.truncate(n);
                rows.sort_unstable();
                return rows;
            }
            rows.resize(n, [0; DEBUG_TASK_WORDS]);
        }
    }
}

/// A stack the program runs on: a task's own (the root task is 0), or a
/// generator's, by its record in the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Stack {
    Task(u64),
    Generator(u64),
}

/// The live frames, as addresses of their records.
#[derive(Default)]
struct Stacks {
    /// Each stack's, outermost first.
    frames: HashMap<Stack, Vec<usize>>,
    /// The stack that runs, and the frames of those it was resumed from.
    current: Option<Stack>,
    below: usize,
    /// The frame of the last op.
    last: usize,
}

impl Stacks {
    /// The stacks `top` runs above, outermost first, and `top`.
    fn chain(rt: &Runtime, task: u64, top: u64) -> Vec<Stack> {
        let mut chain = Vec::new();
        let mut generator = top;
        while generator != 0 {
            chain.push(Stack::Generator(generator));
            // SAFETY: a running generator's record.
            generator = unsafe { (rt.resumer)(generator) };
        }
        chain.push(Stack::Task(task));
        chain.reverse();
        chain
    }

    fn count(&self, stack: Stack) -> usize {
        self.frames.get(&stack).map_or(0, Vec::len)
    }

    /// `frame` of `body` runs an op: the depth it runs at.
    fn run(&mut self, rt: &Runtime, ctx: u64, frame: usize, body: Option<&BodyOps>) -> usize {
        if frame != self.last {
            let stack = rt.stack(ctx);
            if self.current != Some(stack) {
                let mut out = [0u64; 3];
                // SAFETY: as in `Runtime::stack`.
                unsafe { (rt.place)(ctx, out.as_mut_ptr() as u64) };
                let chain = Self::chain(rt, out[0], out[2]);
                self.below = chain[..chain.len() - 1].iter().map(|&s| self.count(s)).sum();
                self.current = Some(stack);
            }
            let frames = self.frames.entry(stack).or_default();
            if body.is_some_and(|b| b.generator) {
                // The first of its stack, which another generator had.
                frames.retain(|&f| f == frame);
            }
            while frames.last().is_some_and(|&f| f < frame) {
                frames.pop();
            }
            if frames.last() != Some(&frame) {
                frames.push(frame);
            }
            self.last = frame;
        }
        self.below + self.current.map_or(0, |s| self.count(s))
    }

    /// `frame`, on the stack that runs, ends.
    fn leave(&mut self, frame: usize) {
        if let Some(frames) = self.current.and_then(|s| self.frames.get_mut(&s)) {
            frames.retain(|&f| f != frame);
        }
        self.last = 0;
    }
}

thread_local! {
    /// The run this thread is: null but on a debugged program's thread.
    static RUN: Cell<*const Run> = const { Cell::new(std::ptr::null()) };
}

/// What the program calls at each stop ([`coil_native::stops::DebugHook`]).
/// Other threads the program starts run on.
unsafe extern "C" fn hook(ctx: *mut u8, frame: *const u64, event: u64) {
    let run = RUN.get();
    if run.is_null() {
        return;
    }
    // SAFETY: the thread's `Arc` keeps it while the program runs; the record
    // is the calling frame's.
    let (run, op) = unsafe { (&*run, *frame as usize) };
    if event == EVENT_LEAVE {
        return lock(&run.stacks).leave(frame as usize);
    }
    let ops = &run.shared.ops;
    let depth = lock(&run.stacks).run(&run.rt, ctx as u64, frame as usize, ops.body(op));
    if event != EVENT_OP {
        return run.panicking(ctx as u64, event - 1);
    }
    let stop = lock(&run.shared.controller).check_stop(op, depth, ops.lines[op]);
    if let Some(reason) = stop {
        run.stop(reason, ctx as u64);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

enum Phase {
    Running,
    Stopped(StopReason),
    /// The thread ended; whether the program panicked.
    Done(bool),
}

/// One run of the program.
struct Run {
    shared: Arc<Shared>,
    rt: Runtime,
    phase: Mutex<Phase>,
    wake: Condvar,
    stacks: Mutex<Stacks>,
    /// The context of the stop.
    ctx: Mutex<u64>,
    panic: Mutex<Option<String>>,
}

impl Run {
    /// Publish a stop and wait for the debugger to go on.
    fn stop(&self, reason: StopReason, ctx: u64) {
        *lock(&self.ctx) = ctx;
        let mut phase = lock(&self.phase);
        *phase = Phase::Stopped(reason);
        self.wake.notify_all();
        while matches!(*phase, Phase::Stopped(_)) {
            phase = self.wake.wait(phase).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// A panic with trap `code` is about to unwind the frame: stop with the
    /// frames as they are. The program goes no further: only a new run
    /// follows. The end of a cancelled task or a dropped generator unwinds
    /// too, and is no panic.
    fn panicking(&self, ctx: u64, code: u64) {
        use common::rt_layout::TRAP_CLOSE;
        if code == TRAP_CLOSE {
            return;
        }
        let code = match code == layout_value(layout::TRAP_HELPER) as u64 {
            // SAFETY: the running program's context.
            true => unsafe { read::<u64>(ctx, layout::CTX_TRAP) },
            false => code,
        };
        if code == TRAP_CLOSE {
            return;
        }
        let message = common::rt_layout::trap_message(code).map(str::to_string).unwrap_or_else(|| {
            // SAFETY: as above; its message is a string object or 0.
            match unsafe { (self.rt.message)(ctx) } {
                0 => String::new(),
                s => unsafe { string(s) },
            }
        });
        *lock(&self.panic) = Some(message);
        self.stop(StopReason::Panic, ctx);
    }
}

/// The field at layout entry `which` of the object at `o`.
///
/// # Safety
/// `o` is a live object of the kind the entry describes.
unsafe fn read<T: Copy>(o: u64, which: i64) -> T {
    // SAFETY: as this function's.
    unsafe { ((o as i64 + layout_value(which)) as *const T).read_unaligned() }
}

/// `n` words at `at`.
///
/// # Safety
/// They are readable.
unsafe fn words(at: u64, n: usize) -> Vec<Value> {
    // SAFETY: as this function's.
    (0..n).map(|i| Value::from(unsafe { (at as *const u64).add(i).read() })).collect()
}

/// The text of string object `s`.
///
/// # Safety
/// `s` is one, live.
unsafe fn string(s: u64) -> String {
    // SAFETY: as this function's, by the tag of its storage.
    let bytes = unsafe {
        let tag = i64::from(read::<u8>(s, layout::STRING_TAG_AT));
        let (at, len) = if tag == layout_value(layout::STRING_INLINE_TAG) {
            (s + layout_value(layout::STRING_INLINE_BYTES_AT) as u64, read::<u8>(s, layout::STRING_INLINE_LEN_AT) as usize)
        } else if tag == layout_value(layout::STRING_OWNED_TAG) {
            (read(s, layout::STRING_OWNED_PTR_AT), read::<u64>(s, layout::STRING_OWNED_LEN_AT) as usize)
        } else {
            let start: u64 = read(s, layout::STRING_SHARED_START_AT);
            let at = read::<u64>(s, layout::STRING_BUF_AT) + layout_value(layout::STRING_SHARED_BYTES_AT) as u64 + start;
            (at, read::<u32>(s, layout::STRING_SHARED_LEN_AT) as usize)
        };
        match len {
            0 => &[],
            _ => std::slice::from_raw_parts(at as *const u8, len),
        }
    };
    String::from_utf8_lossy(bytes).into_owned()
}

/// The words of a product object: an instance's fields, an enum's payload.
///
/// # Safety
/// `o` is one, live.
unsafe fn store(o: u64) -> Vec<Value> {
    // SAFETY: as this function's, by the tag of its store.
    unsafe {
        if i64::from(read::<u8>(o, layout::STORE_TAG_AT)) == layout_value(layout::STORE_INLINE_TAG) {
            words(o + layout_value(layout::STORE_SLOTS_AT) as u64, read::<u8>(o, layout::STORE_LEN_AT) as usize)
        } else {
            words(read(o, layout::STORE_SPILL_PTR_AT), read::<u64>(o, layout::STORE_SPILL_LEN_AT) as usize)
        }
    }
}

/// An array object's elements.
///
/// # Safety
/// `o` is one, live.
unsafe fn array(o: u64) -> DebugObject {
    // SAFETY: as this function's, by the tag of its storage.
    unsafe {
        let tag = i64::from(read::<u8>(o, layout::ARRAY_DATA_AT));
        if tag == layout_value(layout::ARRAY_WORDS_TAG) {
            return DebugObject::Array(words(read(o, layout::ARRAY_PTR_AT), read::<u64>(o, layout::ARRAY_LEN_AT) as usize));
        }
        if tag == layout_value(layout::ARRAY_BYTES_TAG) {
            let (at, n) = (read::<u64>(o, layout::ARRAY_BYTES_PTR_AT), read::<u64>(o, layout::ARRAY_BYTES_LEN_AT));
            return DebugObject::Array((0..n).map(|i| Value::from(u64::from(((at + i) as *const u8).read()))).collect());
        }
        if tag == layout_value(layout::ARRAY_SINGLES_TAG) {
            let (at, n) = (read::<u64>(o, layout::ARRAY_SINGLES_PTR_AT), read::<u64>(o, layout::ARRAY_SINGLES_LEN_AT));
            return DebugObject::Array((0..n).map(|i| Value::from(f64::from(((at + 4 * i) as *const f32).read()).to_bits())).collect());
        }
        let k = usize::from(read::<u8>(o, layout::ARRAY_STRIDE_AT)).max(1);
        let all = words(read(o, layout::ARRAY_LANES_PTR_AT), read::<u64>(o, layout::ARRAY_LANES_LEN_AT) as usize);
        DebugObject::Rows(all.chunks(k).map(<[Value]>::to_vec).collect())
    }
}

/// An object header's kind, as `info memory` and `print` name it.
fn kind_name(kind: usize) -> &'static str {
    match kind {
        1 => "string",
        2 => "instance",
        3 => "enum",
        4 => "library",
        6 => "array",
        7 => "coroutine",
        9 => "root",
        10 => "weak",
        12 => "fn",
        13 => "stream",
        14 => "thread",
        15 => "sender",
        16 => "receiver",
        17 => "mutex",
        18 => "rwlock",
        _ => "object",
    }
}

/// What the debugger and every run share.
struct Shared {
    controller: Mutex<DebugController>,
    ops: Ops,
}

/// The debugger's side.
pub struct Debugger {
    shared: Arc<Shared>,
    run: Option<Arc<Run>>,
}

impl Debugger {
    pub fn new(ops: Ops) -> Self {
        Self { shared: Arc::new(Shared { controller: Mutex::new(DebugController::new()), ops }), run: None }
    }

    /// The breakpoints and step mode, between stops.
    pub fn with_controller<R>(&self, f: impl FnOnce(&mut DebugController) -> R) -> R {
        f(&mut lock(&self.shared.controller))
    }

    /// Start `program`, a module nothing ran yet, with `args` on a thread of
    /// its own, until its first stop. A run still stopped is left there: it
    /// cannot be unwound with its frames as they are, and the process ends
    /// with the session.
    pub fn start(&mut self, program: CoilJit, args: Vec<String>) -> Result<StopReason, String> {
        let rt = Runtime::of(&program)?;
        if !program.stop_with(hook) {
            return Err("the program was compiled without stops".into());
        }
        let run = Arc::new(Run {
            shared: Arc::clone(&self.shared),
            rt,
            phase: Mutex::new(Phase::Running),
            wake: Condvar::new(),
            stacks: Mutex::default(),
            ctx: Mutex::new(0),
            panic: Mutex::new(None),
        });
        self.run = Some(Arc::clone(&run));
        std::thread::Builder::new()
            .name("coil-debuggee".to_string())
            .stack_size(64 << 20)
            .spawn(move || {
                RUN.set(Arc::as_ptr(&run));
                // SAFETY: the one run of this module.
                let status = unsafe { program.run_main(&args) };
                RUN.set(std::ptr::null());
                // A thread the program left may still run its code.
                program.leak();
                *lock(&run.phase) = Phase::Done(!matches!(status, Ok(0)));
                run.wake.notify_all();
            })
            .map_err(|e| format!("cannot start the program's thread: {e}"))?;
        Ok(self.wait())
    }

    /// Go on from a stop, until the next one.
    pub fn resume(&mut self) -> StopReason {
        if let Some(run) = &self.run {
            let mut phase = lock(&run.phase);
            if matches!(*phase, Phase::Stopped(_)) {
                *phase = Phase::Running;
                run.wake.notify_all();
            }
        }
        self.wait()
    }

    fn wait(&self) -> StopReason {
        let Some(run) = &self.run else { return StopReason::Halt };
        let mut phase = lock(&run.phase);
        loop {
            match &*phase {
                Phase::Running => phase = run.wake.wait(phase).unwrap_or_else(|e| e.into_inner()),
                Phase::Stopped(reason) => return reason.clone(),
                Phase::Done(true) => return StopReason::Panic,
                Phase::Done(false) => return StopReason::Halt,
            }
        }
    }

    /// The message of the panic the run stopped at.
    pub fn panic_message(&self) -> Option<String> {
        lock(&self.run.as_ref()?.panic).clone()
    }

    /// The run at a stop, and its context.
    fn stopped(&self) -> Option<(&Run, u64)> {
        let run = self.run.as_ref()?;
        matches!(*lock(&run.phase), Phase::Stopped(_)).then(|| (&**run, *lock(&run.ctx)))
    }

    /// The running task's frames at a stop, outermost first.
    fn frames(&self) -> Vec<usize> {
        let Some((run, ctx)) = self.stopped() else { return Vec::new() };
        let mut out = [0u64; 3];
        // SAFETY: the stopped program's context.
        unsafe { (run.rt.place)(ctx, out.as_mut_ptr() as u64) };
        Self::chain_frames(run, out[0], out[2])
    }

    /// The frames of `task`, which runs or waits in `generator`.
    fn chain_frames(run: &Run, task: u64, generator: u64) -> Vec<usize> {
        let stacks = lock(&run.stacks);
        let chain = Stacks::chain(&run.rt, task, generator);
        chain.iter().flat_map(|s| stacks.frames.get(s).into_iter().flatten().copied()).collect()
    }

    /// Frames at a stop.
    pub fn depth(&self) -> usize {
        self.frames().len()
    }

    /// The op the frame with record `at` stands at.
    fn op_of(at: usize) -> usize {
        // SAFETY: a live frame's record: at a stop the stacks stand still.
        unsafe { *(at as *const u64) as usize }
    }

    /// The op frame `i` stands at (below the top frame, its call).
    pub fn frame_op(&self, i: usize) -> Option<usize> {
        self.frames().get(i).copied().map(Self::op_of)
    }

    /// Where frame `i`'s record is.
    pub fn frame_base(&self, i: usize) -> Option<usize> {
        self.frames().get(i).copied()
    }

    /// The word of local `local` in frame `i`, once something bound it.
    pub fn local(&self, i: usize, local: u32) -> Option<Value> {
        let at = *self.frames().get(i)?;
        let body = self.shared.ops.body(Self::op_of(at))?;
        let k = body.locals.binary_search(&local).ok()?;
        // SAFETY: as in `op_of`: a word per local follows the op.
        let word = unsafe { (at as *const u64).add(1 + k).read() };
        (word != NOT_BOUND).then(|| Value::from(word))
    }

    /// The program's memory, at a stop (`info memory`).
    pub fn memory(&self) -> Option<DebugMemory> {
        let (run, ctx) = self.stopped()?;
        let mut out = [0u64; DEBUG_OBJECT_WORDS];
        // SAFETY: the stopped program's context, and room for what it fills.
        let objects = unsafe { (run.rt.objects)(ctx, out.as_mut_ptr() as u64, DEBUG_KINDS as u64) };
        let strategy = self.shared.ops.memory;
        let mut by_kind: Vec<_> = out[5..]
            .chunks(2)
            .enumerate()
            .filter(|(_, row)| row[0] != 0)
            .map(|(kind, row)| (kind_name(kind), row[0] as usize, row[1] as usize))
            .collect();
        by_kind.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
        Some(DebugMemory {
            strategy: strategy.type_name(),
            flag: strategy.name(),
            objects: objects as usize,
            bytes: by_kind.iter().map(|k| k.2).sum(),
            counted: out[0] as usize,
            traced: out[1] as usize,
            immortal: out[2] as usize,
            by_kind,
            collections: out[3],
            regions: out[4] as usize,
        })
    }

    /// The heap object at `v` (a bare or `| 1`-tagged address), at a stop.
    pub fn object(&self, v: Value) -> Option<DebugObject> {
        let (run, ctx) = self.stopped()?;
        // SAFETY: the stopped program's context; it checks that the word is
        // the address of a live object of its heap.
        let mut o = unsafe { (run.rt.object)(ctx, v.bits() & !1) };
        if o == 0 {
            // The program's strings are its data's, not the heap's.
            // SAFETY: the context's table of them.
            let table = unsafe { words(read(ctx, layout::CTX_STRING_CACHE), read::<u64>(ctx, layout::CTX_STRINGS_LEN) as usize) };
            o = table.iter().map(|s| s.bits()).find(|&s| s != 0 && s == v.bits() & !1)?;
        }
        // SAFETY: a live object, read as its kind.
        unsafe {
            Some(match (o as *const u8).read() {
                1 => DebugObject::Str(string(o)),
                2 => DebugObject::Instance { fields: store(o) },
                3 => {
                    let tag: u32 = read(o, layout::ENUM_TAG_AT);
                    match i64::from(tag) == layout_value(layout::PRODUCT_TAG) {
                        true => DebugObject::Tuple(store(o)),
                        false => DebugObject::Enum { tag, payload: store(o) },
                    }
                }
                6 => array(o),
                kind => DebugObject::Other(kind_name(usize::from(kind))),
            })
        }
    }

    /// `v` as `print` shows a word of no known type: a string's text, else an
    /// `int`.
    pub fn format(&self, v: Value) -> String {
        match self.object(v) {
            Some(DebugObject::Str(s)) => s,
            _ => v.as_int().to_string(),
        }
    }

    /// The tasks at a stop; none without child tasks. The running one's
    /// frames are live, the others' are their ops.
    pub fn tasks(&self) -> Vec<DebugTask> {
        let Some((run, ctx)) = self.stopped() else { return Vec::new() };
        let rows = run.rt.task_rows(ctx);
        if rows.len() < 2 {
            return Vec::new();
        }
        let mut out = [0u64; 3];
        // SAFETY: the stopped program's context.
        unsafe { (run.rt.place)(ctx, out.as_mut_ptr() as u64) };
        rows.into_iter()
            .map(|[id, state, block, arg, generator]| {
                let frames = Self::chain_frames(run, id, generator);
                DebugTask {
                    id,
                    name: if id == 0 { "main".to_string() } else { format!("task {id}") },
                    state: task_state(state, block, arg),
                    frames: match id == out[0] {
                        true => DebugTaskFrames::Live(0..frames.len()),
                        false => DebugTaskFrames::Saved(frames.into_iter().map(Self::op_of).collect()),
                    },
                }
            })
            .collect()
    }
}

/// A task's state, from its words in the runtime (`TS_*`, `TB_*`).
fn task_state(state: u64, block: u64, arg: u64) -> String {
    match (state, block) {
        (0, _) => "ready".into(),
        (1, _) => "running".into(),
        (6, _) => "ending".into(),
        (_, 1) => "blocked (IO)".into(),
        (_, 2) => format!("blocked (join task {arg})"),
        (_, 3) => "blocked (end of scope)".into(),
        (_, 4) => "blocked (sleep)".into(),
        (_, 5) => "blocked (cancelling)".into(),
        (_, 6) => "blocked (channel)".into(),
        (_, 7) => "blocked (thread)".into(),
        _ => "blocked".into(),
    }
}
