//! Host-backed OS threads, channels, and locks (a runtime of its own per thread).

use std::cell::{RefCell, UnsafeCell};
use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use parking_lot::lock_api::RawMutex as RawMutexOps;
use parking_lot::lock_api::RawMutexTimed as _;
use parking_lot::lock_api::{RawRwLock as RawRwLockOps, RawRwLockTimed};
use parking_lot::{RawMutex, RawRwLock};

use crate::AddrHashBuilder;
use crate::task::ThreadWaiters;

/// Per-root runtime registry of undetached spawns (shared with nested workers via
/// [`ThreadSpawnContext`]). Process-global storage was wrong: parallel tests /
/// multiple runtimes would steal each other's joins via `mem::take`.
pub type LiveThreadRegistry = Arc<Mutex<Vec<Arc<JoinState>>>>;

/// Per-root runtime bound on concurrent OS **pool** threads for the work-stealing
/// reactor (see [`crate::reactor::Reactor`]).
///
/// Caps host threads used for `spawn` / auto-par. Override with
/// `COIL_MAX_WORKER_THREADS` (clamped to 1..=512). Default is
/// `available_parallelism` (minimum 2). Cargo runs set it to 1
/// (`.cargo/config.toml`) so tests do not multiply reactor OS threads.
#[derive(Debug)]
pub struct WorkerCap {
    max: usize,
}

impl WorkerCap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            max: max_worker_threads(),
        })
    }

    /// Build a cap with an explicit pool size (reactor workers).
    pub fn from_count(n: usize) -> Arc<Self> {
        Arc::new(Self {
            max: n.clamp(1, 512),
        })
    }

    pub fn max(&self) -> usize {
        self.max
    }
}

static MAX_WORKERS: OnceLock<usize> = OnceLock::new();

/// Fix the worker count before any runtime reads it (the host's
/// [`crate::host_threads::set_worker_threads`]). False once it was read or set.
pub(crate) fn set_max_worker_threads(n: usize) -> bool {
    MAX_WORKERS.set(n.clamp(1, 512)).is_ok()
}

fn max_worker_threads() -> usize {
    *MAX_WORKERS.get_or_init(|| {
        if let Ok(raw) = std::env::var("COIL_MAX_WORKER_THREADS")
            && let Ok(n) = raw.parse::<usize>()
        {
            return n.clamp(1, 512);
        }
        thread::available_parallelism()
            .map(|n| n.get().max(2))
            .unwrap_or(8)
            .min(512)
    })
}

pub fn new_live_thread_registry() -> LiveThreadRegistry {
    Arc::new(Mutex::new(Vec::new()))
}

thread_local! {
    static PORTABLE_ENCODE_COUNT: AtomicU64 = const { AtomicU64::new(0) };
}

/// Graph copies a crossing made on this thread ([`encode_root`]); a word
/// that names no object is none. Tests use it to tell a copy from a share.
pub fn portable_encode_count() -> u64 {
    PORTABLE_ENCODE_COUNT.with(|c| c.load(Ordering::Relaxed))
}

pub fn reset_portable_encode_count() {
    PORTABLE_ENCODE_COUNT.with(|c| c.store(0, Ordering::Relaxed));
}

fn register_live_thread(registry: &LiveThreadRegistry, state: Arc<JoinState>) {
    // Match `join_undetached_threads`: recover from a poisoned mutex so the
    // spawn is still tracked (otherwise shutdown would not wait for it).
    let mut g = registry.lock().unwrap_or_else(|e| e.into_inner());
    g.push(state);
}

/// Block until every undetached, not-yet-joined spawn in `registry` has finished.
///
/// Called when a program's `main` returns (`start.rs`), for that
/// runtime's own registry. Explicit `join(t)` still returns the worker's value;
/// this path only keeps the process alive. `detach(t)` opts a thread out.
///
/// Loops until the registry drains: a worker may `spawn` nested threads onto
/// the same registry while we wait, and those must be joined too.
pub fn join_undetached_threads(registry: &LiveThreadRegistry) {
    loop {
        let threads = match registry.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        if threads.is_empty() {
            break;
        }
        for state in threads {
            if state.detached.load(Ordering::SeqCst) {
                continue;
            }
            if state.joined.swap(true, Ordering::SeqCst) {
                continue;
            }
            let _ = state.wait_result();
            if let Some(h) = state
                .join_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = h.join();
            }
        }
    }
}

use common::{ProgramDebug, Value};

use crate::ffi::Natives;
use crate::host_enum::{pack_result_or_panic, pack_result_unit_or_panic};
use crate::memory::{
    EnumPayload, Heap, ObjArray, ObjEnum, ObjFn, ObjInstance, ObjReceiver, ObjRwLock, ObjSender,
    ObjThread, ObjThreadMutex, Object,
};

/// Immutable program image shared across OS threads.
#[derive(Clone)]
pub struct ThreadProgram {
    /// What runs before `main`.
    pub startup: Arc<Vec<common::StartupOp>>,
    /// `main`'s body, when the program has one.
    pub main: Option<u32>,
    pub constants: Arc<Vec<u64>>,
    pub strings: Arc<Vec<String>>,
    pub static_slot_count: u32,
    pub debug: ProgramDebug,
    /// Per class `type_id`: field word kinds (see [`crate::class_kind_table`]).
    pub class_word_kinds: Arc<Vec<Box<[u8]>>>,
    /// Per static slot word kind (`common::WORD_*`); empty = all ambiguous.
    pub static_word_kinds: Arc<Vec<u8>>,
    /// The memory strategy the program's code was compiled for: the heaps
    /// keep and free what it asks ([`crate::memory::Heap::set_memory`]).
    pub memory: common::MemoryStrategy,
    pub memory_options: common::MemoryOptions,
}

/// Why a `thread` native failed, before it is reported as the module's
/// `ThreadError`, `ChannelError` or `LockError` (see [`ErrorSet`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ThreadErrorTag {
    /// The operation would wait: an empty channel, a held lock, or a task
    /// parked until it can go on (that value is never seen).
    WouldBlock,
    /// The channel is closed.
    Disconnected,
    /// The thread cannot be joined or detached.
    JoinFailed,
    /// The joined thread panicked; its message is in its [`JoinState`] and
    /// reaches `ThreadError::Panicked` through [`set_join_panic`].
    Panicked,
    /// A value cannot cross threads.
    NotSendable,
    /// A readers-writer lock was poisoned.
    Poisoned,
    /// `unlock` of a mutex this thread does not hold.
    NotHeld,
    /// `lock` while this thread already holds a mutex.
    AlreadyHeld,
    /// A handle of the wrong kind, a missing spawn context, or a malformed
    /// lock callback result; the typechecker rules these out.
    Other,
}

/// The `thread` error enum a native reports through.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ErrorSet {
    /// `ThreadError { JoinFailed, NotSendable, Panicked(string) }`: spawn,
    /// join, detach.
    Thread,
    /// `ChannelError { Closed, Empty, Full }`: channel operations.
    Channel,
    /// `LockError { WouldBlock, Poisoned, NotHeld, AlreadyHeld }`: locks.
    Lock,
}

impl ThreadErrorTag {
    /// The variant tag of this failure in `set`'s enum.
    ///
    /// A non-sendable value or a malformed callback in a channel or lock
    /// call has no variant there: the typechecker refuses non-sendable
    /// `send` / `mutex` values, so only a generic value of a non-sendable
    /// type, or a partially applied lock callback, gets this far. It is a
    /// program bug: the native raises a Coil panic (see [`take_pending_panic`])
    /// and the returned tag is never seen.
    pub fn tag_in(self, set: ErrorSet) -> u32 {
        use ThreadErrorTag as T;
        let unreported = |msg: String| {
            PENDING_PANIC.with(|p| *p.borrow_mut() = Some(msg));
            0
        };
        match (set, self) {
            (ErrorSet::Thread, T::NotSendable) => 1,
            (ErrorSet::Thread, T::Panicked) => common::BUILTIN_THREAD_ERROR_PANICKED_TAG,
            (ErrorSet::Thread, _) => 0,
            (ErrorSet::Channel, T::Disconnected) => 0,
            (ErrorSet::Channel, T::WouldBlock) => 1,
            (ErrorSet::Lock, T::WouldBlock) => 0,
            (ErrorSet::Lock, T::Poisoned) => 1,
            (ErrorSet::Lock, T::NotHeld | T::Other) => 2,
            (ErrorSet::Lock, T::AlreadyHeld) => 3,
            (ErrorSet::Channel | ErrorSet::Lock, T::NotSendable) => unreported(
                "value is not sendable across threads (a closure, stream, coroutine, gc handle, partially applied function or cycle)".to_string(),
            ),
            (set, tag) => unreported(format!("thread {set:?} call failed: {tag:?}")),
        }
    }
}

thread_local! {
    /// A failure a `thread` native reports as a Coil panic, set by
    /// [`ThreadErrorTag::tag_in`].
    static PENDING_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

thread_local! {
    /// The message of the thread the last `join` found panicked, for the
    /// `ThreadError::Panicked` [`alloc_thread_error`] builds.
    static JOIN_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Hand a joined thread's panic message to the next `Panicked` error built.
fn set_join_panic(message: String) {
    JOIN_PANIC.with(|p| *p.borrow_mut() = Some(message));
}

/// Take the panic message the last `thread` native left, if any.
pub fn take_pending_panic() -> Option<String> {
    PENDING_PANIC.with(|p| p.borrow_mut().take())
}

/// Host-side value graph for cross-thread copy (not a coil type).
///
/// Channel / lock handles are included so they can nest inside tuples,
/// arrays, and class instances passed to `spawn` or `send` (the typechecker
/// already treats `Sender` / `Receiver` / `Mutex` / `RwLock` as sendable).
#[derive(Clone)]
pub enum PortableValue {
    Immediate(u64),
    /// Both threads run the same program. Copy only the environment, never
    /// the sending heap's function object.
    Function {
        entry: u32,
        arity: u32,
        captures: Vec<PortableValue>,
        kinds: common::PackedKinds,
    },
    String(String),
    /// An array's elements and its element kind (`common::WORD_*`).
    Array(Vec<PortableValue>, u8),
    /// A packed byte array (`Vec<byte>` / `Vec<bool>`), kept packed.
    Bytes(Vec<u8>),
    /// An `f32` array (`Vec<float32>`), kept one single per element.
    Singles(Vec<f32>),
    /// A lane array (a `Vec` of a two-word or wider element, #302): its
    /// words, `k` per element, and its pointer tags (#3147).
    Lanes {
        words: Vec<PortableValue>,
        k: u8,
        tag_mask: u64,
    },
    /// A variant, or a tuple under [`common::PRODUCT_TAG`].
    Enum {
        tag: u32,
        payload: Vec<PortableValue>,
        /// `fn drop()` key, kept like [`Self::Instance`]'s `type_id`.
        type_id: u32,
        /// The payload's packed word kinds.
        kinds: common::PackedKinds,
    },
    /// A class instance: its slots in order, and its own packed kinds.
    Instance {
        type_id: u32,
        fields: Vec<PortableValue>,
        kinds: common::PackedKinds,
    },
    Sender(Arc<ChannelInner>),
    Receiver(Arc<ChannelInner>),
    MutexHandle(Arc<MutexInner>),
    RwLockHandle(Arc<RwLockInner>),
    /// A standard stream inside one of the spawner's statics, reopened in
    /// an isolate worker ([`value_to_static_arg`], #1684, #1708).
    StdStream(StdStreamCopy),
    /// A file or socket stream inside one of the spawner's statics: its
    /// handle stays with the spawner, and the worker gets a stream whose
    /// use panics (`StreamKind::Unsent`, #1684, #1708).
    UnsentStream,
    /// A value shared by pointer with the receiving thread (B2.3): its
    /// graph is marked [`crate::memory::FLAG_XHEAP`] and the word carries
    /// one owner of its own ([`SharedWord`]).
    Shared(SharedWord),
    /// A done job's result with the job's whole heap, which the receiving
    /// heap takes over ([`Heap::absorb`], #2927): the result's objects
    /// become its own where they are, unmarked.
    Adopted(Arc<Adoption>),
}

/// A done job's heap and its result's word, which holds one owner of the
/// result ([`PortableValue::Adopted`]). Taken once, by the heap that
/// decodes it; a result nobody takes goes with its heap.
pub struct Adoption {
    root: u64,
    heap: Mutex<Option<AdoptedHeap>>,
}

/// A heap no thread runs on, reached only through [`Adoption::heap`]'s
/// lock.
struct AdoptedHeap(Box<Heap>);

// SAFETY: the heap's job is done and nothing else holds a reference into
// it: no other heap names an object of it ([`Heap::adoptable`]), and only
// the lock's holder touches it.
unsafe impl Send for AdoptedHeap {}

impl Adoption {
    /// `heap`, whose job is done and which [`Heap::adoptable`] accepts,
    /// with its result `root`, of which the job's owner comes along.
    pub(crate) fn new(root: Value, heap: Heap) -> Arc<Self> {
        Arc::new(Self {
            root: root.bits(),
            heap: Mutex::new(Some(AdoptedHeap(Box::new(heap)))),
        })
    }
}

impl Drop for Adoption {
    fn drop(&mut self) {
        // Never decoded: the result and the rest of the job's heap go
        // together, as a done job's heap does.
        if let Some(AdoptedHeap(heap)) = self
            .heap
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            drop(heap);
        }
    }
}

/// A word of an object other threads' heaps may name, holding one owner of
/// it while it crosses (B2.3): a clone counts another, a drop gives its
/// owner up (the object's heap frees it when that was the last), and
/// [`decode_portable`] hands the owner to the receiving heap.
pub struct SharedWord(u64);

impl SharedWord {
    fn object(&self) -> Option<Object> {
        // SAFETY: the word holds an owner, so the object is alive.
        unsafe { Object::from_header(self.0) }
    }

    /// The word, its owner now the caller's.
    fn into_raw(self) -> u64 {
        let w = self.0;
        std::mem::forget(self);
        w
    }
}

impl Clone for SharedWord {
    fn clone(&self) -> Self {
        if let Some(o) = self.object() {
            o.rc_inc_atomic();
        }
        Self(self.0)
    }
}

impl Drop for SharedWord {
    fn drop(&mut self) {
        if let Some(o) = self.object()
            && o.rc_dec_atomic()
        {
            // Its heap frees it, at that heap's next safepoint.
            crate::memory::remote_free(self.0);
        }
    }
}

impl std::fmt::Debug for PortableValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Immediate(v) => write!(f, "Immediate({v})"),
            Self::Function {
                entry,
                arity,
                captures,
                ..
            } => write!(f, "Function({entry}, {arity}, {captures:?})"),
            Self::String(s) => write!(f, "String({s:?})"),
            Self::Array(a, k) => f.debug_tuple("Array").field(a).field(k).finish(),
            Self::Bytes(b) => f.debug_tuple("Bytes").field(b).finish(),
            Self::Singles(s) => f.debug_tuple("Singles").field(s).finish(),
            Self::Lanes { words, k, tag_mask } => f
                .debug_struct("Lanes")
                .field("words", words)
                .field("k", k)
                .field("tag_mask", tag_mask)
                .finish(),
            Self::Enum {
                tag,
                payload,
                type_id,
                kinds,
            } => f
                .debug_struct("Enum")
                .field("tag", tag)
                .field("payload", payload)
                .field("type_id", type_id)
                .field("kinds", kinds)
                .finish(),
            Self::Instance {
                type_id,
                fields,
                kinds,
            } => f
                .debug_struct("Instance")
                .field("type_id", type_id)
                .field("fields", fields)
                .field("kinds", kinds)
                .finish(),
            Self::Sender(_) => write!(f, "Sender(..)"),
            Self::Receiver(_) => write!(f, "Receiver(..)"),
            Self::MutexHandle(_) => write!(f, "MutexHandle(..)"),
            Self::RwLockHandle(_) => write!(f, "RwLockHandle(..)"),
            Self::StdStream(s) => write!(f, "StdStream({:?})", s.kind),
            Self::UnsentStream => write!(f, "UnsentStream"),
            Self::Shared(w) => write!(f, "Shared({:#x})", w.0),
            Self::Adopted(a) => write!(f, "Adopted({:#x})", a.root),
        }
    }
}

impl PartialEq for PortableValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Immediate(a), Self::Immediate(b)) => a == b,
            (
                Self::Function {
                    entry: a,
                    arity: n,
                    captures: x,
                    kinds: k,
                },
                Self::Function {
                    entry: b,
                    arity: m,
                    captures: y,
                    kinds: l,
                },
            ) => a == b && n == m && x == y && k == l,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Array(a, ka), Self::Array(b, kb)) => a == b && ka == kb,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::Singles(a), Self::Singles(b)) => a
                .iter()
                .map(|x| x.to_bits())
                .eq(b.iter().map(|x| x.to_bits())),
            (
                Self::Lanes {
                    words: a,
                    k: ka,
                    tag_mask: ma,
                },
                Self::Lanes {
                    words: b,
                    k: kb,
                    tag_mask: mb,
                },
            ) => a == b && ka == kb && ma == mb,
            (
                Self::Enum {
                    tag: t1,
                    payload: p1,
                    type_id: y1,
                    kinds: k1,
                },
                Self::Enum {
                    tag: t2,
                    payload: p2,
                    type_id: y2,
                    kinds: k2,
                },
            ) => t1 == t2 && p1 == p2 && y1 == y2 && k1 == k2,
            (
                Self::Instance {
                    type_id: t1,
                    fields: f1,
                    kinds: k1,
                },
                Self::Instance {
                    type_id: t2,
                    fields: f2,
                    kinds: k2,
                },
            ) => t1 == t2 && f1 == f2 && k1 == k2,
            (Self::Sender(a), Self::Sender(b)) => Arc::ptr_eq(a, b),
            (Self::Receiver(a), Self::Receiver(b)) => Arc::ptr_eq(a, b),
            (Self::MutexHandle(a), Self::MutexHandle(b)) => Arc::ptr_eq(a, b),
            (Self::RwLockHandle(a), Self::RwLockHandle(b)) => Arc::ptr_eq(a, b),
            (Self::StdStream(a), Self::StdStream(b)) => a == b,
            (Self::UnsentStream, Self::UnsentStream) => true,
            (Self::Shared(a), Self::Shared(b)) => a.0 == b.0,
            (Self::Adopted(a), Self::Adopted(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Spawn-time argument (sendable value or host handle re-wrap).
#[derive(Clone)]
pub enum SpawnArg {
    Value(PortableValue),
    /// An argument of a compiler-made fork, or a static handed to one
    /// (B2.4): taken as it crossed, with no copy of its top, as the fork's
    /// body only reads it (`Scan::shared_readable`).
    Read(PortableValue),
    Sender(Arc<ChannelInner>),
    Receiver(Arc<ChannelInner>),
    Mutex(Arc<MutexInner>),
    RwLock(Arc<RwLockInner>),
}

/// Join state for a spawned worker.
pub struct JoinState {
    inner: Mutex<JoinStateInner>,
    finished: Condvar,
    join_handle: Mutex<Option<thread::JoinHandle<()>>>,
    detached: AtomicBool,
    joined: AtomicBool,
    /// Set once the result was stored and never cleared, so a watcher can
    /// tell a finished job from one still running after the result was
    /// taken ([`Self::is_done`]).
    done: AtomicBool,
    /// Tasks waiting in `join` (woken when the result is stored).
    waiters: ThreadWaiters,
    /// How a speculative job is stopped ([`Self::cancel`]); `None` for
    /// any other, which nothing cancels.
    cancel: Option<Box<Cancel>>,
    /// The list of the run that spawned it, a speculative job
    /// ([`crate::runtime::Runtime::speculative_out`]).
    spawned_in: OnceLock<std::sync::Weak<Mutex<Vec<Arc<JoinState>>>>>,
    /// It failed and cancelled what came after it ([`Self::cancel_later`]):
    /// until it is joined, a job its spawner adds is cancelled too.
    failed: AtomicBool,
}

/// The speculative jobs a run has out, in the order it spawned them
/// ([`crate::runtime::Runtime::speculative_out`]). Shared, so a job that
/// fails can cancel the ones its spawner made after it
/// ([`JoinState::cancel_later`]).
pub(crate) type SpeculativeOut = Arc<Mutex<Vec<Arc<JoinState>>>>;

/// What stops a speculative job ([`crate::reactor::Job::speculative`])
/// whose result its spawner will not use (#2442). Nothing on the job's
/// fast paths reads it: native code traps at the next function entry on
/// a poisoned stack limit, and the interpreter looks at the flag only
/// when a slice of its fuel runs out ([`refuel`]).
pub(crate) struct Cancel {
    flag: AtomicBool,
    inner: Mutex<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    /// [`crate::native::NativeCtx::stack_limit`] of each native call the
    /// job is in.
    limits: Vec<StackLimit>,
    /// The speculative jobs the job spawned.
    children: Vec<std::sync::Weak<JoinState>>,
}

/// A running call's stack limit, written by the thread that cancels.
struct StackLimit(*mut u64);

// SAFETY: written only through `AtomicU64::from_ptr`, while the call it
// belongs to is registered ([`CallGuard`]).
unsafe impl Send for StackLimit {}

/// The stack limit of a cancelled job's native calls: below every stack
/// pointer, so the next function entry traps.
pub(crate) const CANCELLED_STACK_LIMIT: u64 = u64::MAX;

/// The fuel a speculative job runs on the interpreter between looks at
/// its cancel flag ([`refuel`]).
pub(crate) const FUEL_SLICE: u64 = 1 << 12;

thread_local! {
    /// The speculative job this thread runs, while it runs it.
    static CURRENT_JOB: RefCell<Option<Arc<JoinState>>> = const { RefCell::new(None) };
}

/// [`CURRENT_JOB`] for the length of a job's run on this thread
/// (`None` for a job nothing cancels); the one before it after.
pub(crate) struct JobScope(Option<Arc<JoinState>>);

impl JobScope {
    pub(crate) fn enter(job: Option<Arc<JoinState>>) -> Self {
        Self(CURRENT_JOB.with(|c| c.replace(job)))
    }
}

impl Drop for JobScope {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT_JOB.with(|c| *c.borrow_mut() = prev);
    }
}

/// A native call of the job this thread runs, listed so a cancel can
/// poison its stack limit ([`JoinState::cancel`]), and on this thread's
/// call list so a stop request can ([`stop_calls`]).
pub(crate) struct CallGuard {
    job: Option<(Arc<JoinState>, *mut u64)>,
    limit: *mut u64,
}

impl CallGuard {
    /// List the call whose context's stack limit is at `limit`, for as
    /// long as the guard lives; a job cancelled already, or a stop
    /// requested already, gets it poisoned now.
    pub(crate) fn enter(limit: *mut u64) -> Self {
        let job = CURRENT_JOB.with(|c| {
            let c = c.borrow();
            let job = c.as_ref().filter(|j| j.cancel.is_some())?;
            let cancel = job.cancel.as_deref().expect("filtered");
            let mut inner = cancel.inner.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.flag.load(Ordering::SeqCst) {
                // SAFETY: the caller's context, not running yet.
                unsafe { *limit = CANCELLED_STACK_LIMIT };
            }
            inner.limits.push(StackLimit(limit));
            Some((Arc::clone(job), limit))
        });
        THREAD_CALLS
            .with_borrow_mut(|calls| calls.enter(limit, STOP_ARMED.load(Ordering::Relaxed)));
        Self { job, limit }
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        let limit = self.limit;
        let _ = THREAD_CALLS.try_with(|calls| calls.borrow_mut().leave(limit));
        let Some((job, limit)) = self.job.take() else {
            return;
        };
        let Some(cancel) = job.cancel.as_deref() else {
            return;
        };
        let mut inner = cancel.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = inner.limits.iter().rposition(|l| l.0 == limit) {
            inner.limits.swap_remove(i);
        }
    }
}

/// Set by [`arm_stop`]: from then on every thread lists its native calls
/// where [`stop_calls`] can reach them. Until then a call costs a push and
/// a pop on a thread-local list.
static STOP_ARMED: AtomicBool = AtomicBool::new(false);
/// Set by [`stop_calls`] before it poisons any call: a call entered from
/// then on is poisoned as it starts.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Set by [`stop_calls`] once every listed call is poisoned: a wait that
/// returns early on it ([`stopping`]) returns into a poisoned call.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// The native calls in progress on one thread, as [`stop_calls`] sees
/// them.
struct SharedCalls {
    limits: Mutex<Vec<StackLimit>>,
    /// This thread was stopped once: the calls it makes while it unwinds
    /// (its `defer`s) run.
    stopped: AtomicBool,
}

impl SharedCalls {
    /// Poison every listed call, once per thread. A thread with no call
    /// in progress is stopped at its next one.
    fn stop(&self, limits: &[StackLimit]) {
        if limits.is_empty() || self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        for l in limits {
            // SAFETY: a listed call's context is alive (its guard removes
            // it under the same lock); code only reads the limit.
            unsafe { AtomicU64::from_ptr(l.0) }.store(CANCELLED_STACK_LIMIT, Ordering::Relaxed);
        }
    }
}

fn all_thread_calls() -> &'static Mutex<Vec<std::sync::Weak<SharedCalls>>> {
    static ALL: OnceLock<Mutex<Vec<std::sync::Weak<SharedCalls>>>> = OnceLock::new();
    ALL.get_or_init(|| Mutex::new(Vec::new()))
}

/// This thread's native calls in progress, innermost last.
#[derive(Default)]
struct ThreadCalls {
    local: Vec<*mut u64>,
    shared: Option<Arc<SharedCalls>>,
}

impl ThreadCalls {
    fn enter(&mut self, limit: *mut u64, armed: bool) {
        if armed {
            // share copies the earlier calls. Add this one only once so
            // leave removes it before its stack can be unmapped.
            self.share();
            let shared = self.shared.as_ref().expect("shared above");
            let mut limits = shared.limits.lock().unwrap_or_else(|e| e.into_inner());
            limits.push(StackLimit(limit));
            if STOPPING.load(Ordering::SeqCst) {
                shared.stop(&limits);
            }
        }
        self.local.push(limit);
    }

    fn leave(&mut self, limit: *mut u64) {
        if let Some(i) = self.local.iter().rposition(|&l| l == limit) {
            self.local.remove(i);
        }
        if let Some(shared) = &self.shared {
            let mut limits = shared.limits.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = limits.iter().rposition(|l| l.0 == limit) {
                limits.remove(i);
            }
        }
    }

    /// List this thread where [`stop_calls`] sees it, with the calls it
    /// has in progress.
    fn share(&mut self) {
        if self.shared.is_some() {
            return;
        }
        let shared = Arc::new(SharedCalls {
            limits: Mutex::new(self.local.iter().map(|&l| StackLimit(l)).collect()),
            stopped: AtomicBool::new(false),
        });
        let mut all = all_thread_calls().lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&shared));
        self.shared = Some(shared);
    }
}

thread_local! {
    static THREAD_CALLS: RefCell<ThreadCalls> = RefCell::new(ThreadCalls::default());
}

/// From now on, list native calls where [`stop_calls`] reaches them; the
/// calling thread's calls in progress are listed now. Another thread's
/// calls already running are listed at its next call.
pub(crate) fn arm_stop() {
    STOP_ARMED.store(true, Ordering::SeqCst);
    THREAD_CALLS.with_borrow_mut(|calls| calls.share());
}

/// Whether [`stop_calls`] ran: every Coil call is poisoned, and a wait
/// may return early.
pub(crate) fn stopping() -> bool {
    STOPPED.load(Ordering::SeqCst)
}

/// Whether [`stop_calls`] started: a stack trap from here on is the stop,
/// not an overflow.
pub(crate) fn stop_requested() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// Stop every listed native call: each traps at its next function entry
/// or polled loop header and unwinds, running its `defer`s. A call made
/// later on a thread not stopped yet is poisoned as it starts.
pub(crate) fn stop_calls() {
    STOPPING.store(true, Ordering::SeqCst);
    let all: Vec<_> = all_thread_calls()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|w| w.upgrade())
        .collect();
    for shared in all {
        let limits = shared.limits.lock().unwrap_or_else(|e| e.into_inner());
        shared.stop(&limits);
    }
    // Only now may waits return early: what they return into is poisoned.
    STOPPED.store(true, Ordering::SeqCst);
    #[cfg(windows)]
    cancel_blocked_reads();
    let (lock, wake) = stop_wake();
    let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
    wake.notify_all();
}

fn stop_wake() -> &'static (Mutex<()>, Condvar) {
    static WAKE: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(()), Condvar::new()))
}

/// Sleep for `d`, or until [`stop_calls`] runs: a sleeping call returns
/// early so the stop reaches it at its caller's next call or loop header.
pub(crate) fn sleep_unless_stopped(d: std::time::Duration) {
    if !STOP_ARMED.load(Ordering::SeqCst) {
        std::thread::sleep(d);
        return;
    }
    let deadline = std::time::Instant::now() + d;
    let (lock, wake) = stop_wake();
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !stopping() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        g = wake
            .wait_timeout(g, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// The interpreter's fuel ran out: whether it goes on. A speculative
/// job runs on slices of [`FUEL_SLICE`] and gets another unless it was
/// cancelled; any other run stops (a step budget, a heap cap).
pub(crate) fn refuel(fuel: *mut u64) -> bool {
    CURRENT_JOB.with(|c| {
        let c = c.borrow();
        let Some(cancel) = c.as_ref().and_then(|j| j.cancel.as_deref()) else {
            return false;
        };
        if cancel.flag.load(Ordering::SeqCst) {
            return false;
        }
        // SAFETY: the running call's fuel, on this thread.
        unsafe { *fuel = FUEL_SLICE };
        true
    })
}

/// Note `child`, a speculative job just spawned, under the job this
/// thread runs: cancelling that cancels `child` too.
fn note_child(child: &Arc<JoinState>) {
    let parent = CURRENT_JOB.with(|c| c.borrow().clone());
    let Some(parent) = parent else { return };
    let Some(cancel) = parent.cancel.as_deref() else {
        return;
    };
    let cancelled = {
        let mut inner = cancel.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Drop the finished ones now and then: a long job may spawn many.
        if inner.children.len() >= 64 && inner.children.len().is_power_of_two() {
            inner.children.retain(|w| w.strong_count() > 0);
        }
        inner.children.push(Arc::downgrade(child));
        cancel.flag.load(Ordering::SeqCst)
    };
    if cancelled {
        child.cancel();
    }
}

/// Join-state payload (result slot).
pub(crate) struct JoinStateInner {
    pub result: Option<Result<PortableValue, ThreadErrorTag>>,
    /// The worker's panic message when `result` is
    /// `Err(ThreadErrorTag::Panicked)`.
    pub panic_message: Option<String>,
}

impl JoinState {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(JoinStateInner {
                result: None,
                panic_message: None,
            }),
            finished: Condvar::new(),
            join_handle: Mutex::new(None),
            detached: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            done: AtomicBool::new(false),
            waiters: ThreadWaiters::default(),
            cancel: None,
            spawned_in: OnceLock::new(),
            failed: AtomicBool::new(false),
        }
    }

    /// A speculative job's state, which [`Self::cancel`] stops.
    pub(crate) fn speculative(mut self) -> Self {
        self.cancel = Some(Box::new(Cancel {
            flag: AtomicBool::new(false),
            inner: Mutex::new(CancelInner::default()),
        }));
        self
    }

    /// Stop the job, which is speculative and whose result nobody will
    /// use, as soon as it can: a job not started yet does not start, one
    /// running traps at its next function entry (native) or fuel slice
    /// (the interpreter) and unwinds quietly, and the jobs it spawned are
    /// cancelled too. A job nothing cancels (a thread the program
    /// spawned) is left alone.
    pub(crate) fn cancel(&self) {
        let Some(cancel) = self.cancel.as_deref() else {
            return;
        };
        if cancel.flag.swap(true, Ordering::SeqCst) {
            return;
        }
        let children = {
            let inner = cancel.inner.lock().unwrap_or_else(|e| e.into_inner());
            for limit in &inner.limits {
                // SAFETY: a registered call's context is alive; native
                // code and the interpreter only read the limit.
                unsafe { AtomicU64::from_ptr(limit.0) }
                    .store(CANCELLED_STACK_LIMIT, Ordering::Relaxed);
            }
            inner.children.clone()
        };
        for child in children {
            if let Some(child) = child.upgrade() {
                child.cancel();
            }
        }
    }

    /// The job failed, so its fork-join did: cancel the jobs its spawner
    /// made after it that are still out. Those are the later arms or
    /// chunks of the same fork-join and whatever the spawner forked since
    /// (the self-arms it runs itself), all of it work the sequential rerun
    /// replaces: a fork-join joins every job it spawns before it returns,
    /// so none after this one belongs to another. The ones ahead of it are
    /// an enclosing fork-join's, and run on.
    pub(crate) fn cancel_later(&self) {
        let Some(out) = self.spawned_in.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let later: Vec<Arc<JoinState>> = {
            let jobs = out.lock().unwrap_or_else(|e| e.into_inner());
            let Some(at) = jobs.iter().position(|s| std::ptr::eq(Arc::as_ptr(s), self)) else {
                return;
            };
            // The spawner may not be done spawning this fork-join's arms.
            self.failed.store(true, Ordering::SeqCst);
            jobs[at + 1..]
                .iter()
                .filter(|s| !s.joined.load(Ordering::SeqCst))
                .cloned()
                .collect()
        };
        for job in later {
            job.cancel();
        }
    }

    /// Whether [`Self::cancel`] stopped the job.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel
            .as_deref()
            .is_some_and(|c| c.flag.load(Ordering::SeqCst))
    }

    #[cfg(test)]
    pub(crate) fn store_result(&self, result: Result<PortableValue, ThreadErrorTag>) {
        self.store_result_with_panic(result, None);
    }

    /// Like [`Self::store_result`], keeping the worker's panic message for
    /// `join` to report as `ThreadError::Panicked`.
    pub(crate) fn store_result_with_panic(
        &self,
        result: Result<PortableValue, ThreadErrorTag>,
        panic_message: Option<String>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.result = Some(result);
        g.panic_message = panic_message;
        self.done.store(true, Ordering::SeqCst);
        self.finished.notify_all();
        drop(g);
        self.waiters.wake_all();
    }

    /// Under a task scheduler, park the running task until the result is
    /// stored. True when it parked.
    fn park_task_until_done(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.result.is_none() && self.waiters.park_current()
    }

    fn wait_result(&self) -> Result<PortableValue, ThreadErrorTag> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.result.is_none() {
            if crate::host_threads::no_threads() {
                // The job is queued, not running: run queued jobs until it is done.
                drop(g);
                if !help_run_queued_job() {
                    return Err(ThreadErrorTag::JoinFailed);
                }
                g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
            drop(g);
            help_while_blocked();
            g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.result.is_none() {
                g = self
                    .finished
                    .wait_timeout(g, HELP_SLICE)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        g.result.take().unwrap_or(Err(ThreadErrorTag::JoinFailed))
    }

    /// True once the job stored its result (taken since or not).
    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// Take the worker's panic message (set with its `Panicked` result).
    pub(crate) fn take_panic_message(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.panic_message.take()
    }

    /// Non-blocking take when the worker has finished.
    pub(crate) fn try_take_result(&self) -> Option<Result<PortableValue, ThreadErrorTag>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.result.take()
    }
}

/// Unbounded MPSC channel queue (host).
pub struct ChannelInner {
    queue: Mutex<VecDeque<PortableValue>>,
    closed: AtomicBool,
    not_empty: Condvar,
    /// Tasks waiting in `recv` (woken by a send or the close).
    waiters: ThreadWaiters,
}

impl ChannelInner {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
            not_empty: Condvar::new(),
            waiters: ThreadWaiters::default(),
        }
    }

    fn close(&self) {
        // Under the queue lock: a task registering in `recv` sees it or is woken.
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::SeqCst);
        self.not_empty.notify_all();
        drop(q);
        self.waiters.wake_all();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Host mutex cell (`with_lock` / bare `lock`). Guard-free RawMutex: panic
/// between lock and unlock cannot UAF a `MutexGuard`.
pub struct MutexInner {
    lock: RawMutex,
    value: UnsafeCell<PortableValue>,
    /// Tasks waiting to lock it (woken by every unlock).
    waiters: ThreadWaiters,
    /// The words of a `thread::Atomic` (one) or a `thread::SharedBuffer`,
    /// whose handle is a `Mutex<int>` ([`crate::atomics`]); empty for a
    /// lock. They never take the lock.
    cells: Box<[std::sync::atomic::AtomicU64]>,
}

unsafe impl Send for MutexInner {}
unsafe impl Sync for MutexInner {}

impl MutexInner {
    fn new(initial: PortableValue) -> Self {
        Self {
            lock: RawMutex::INIT,
            value: UnsafeCell::new(initial),
            waiters: ThreadWaiters::default(),
            cells: Box::default(),
        }
    }

    /// A lock that carries `words` zeroed words (`thread::Atomic`,
    /// `thread::SharedBuffer`); its guarded value is never used.
    pub(crate) fn with_cells(words: usize) -> Self {
        let mut inner = Self::new(PortableValue::Immediate(0));
        inner.cells = (0..words)
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect();
        inner
    }

    /// The words [`Self::with_cells`] made.
    pub(crate) fn cells(&self) -> &[std::sync::atomic::AtomicU64] {
        &self.cells
    }

    /// Lock it, or (under a task scheduler, when it is held) park the
    /// running task until an unlock. False when it parked.
    fn lock_or_park_task(&self) -> bool {
        if self.lock.try_lock() {
            return true;
        }
        match self.waiters.park_unless(|| self.lock.try_lock()) {
            Some(locked) => locked,
            None => {
                // The holder may be a queued job (see `help_while_blocked`).
                while !self.lock.try_lock_for(HELP_SLICE) {
                    help_while_blocked();
                }
                true
            }
        }
    }

    fn try_lock(&self) -> bool {
        self.lock.try_lock()
    }

    pub(crate) unsafe fn unlock(&self) {
        unsafe { self.lock.unlock() }
        self.waiters.wake_all();
    }

    /// Payload pointer while `lock` is held. Callers only have `&MutexInner`.
    fn value(&self) -> *mut PortableValue {
        self.value.get()
    }
}

struct RawUnlock<'a>(&'a MutexInner);

impl Drop for RawUnlock<'_> {
    fn drop(&mut self) {
        unsafe { self.0.unlock() }
    }
}

/// Host readers-writer lock cell: a raw lock over the value, so a held
/// lock outlives one native (`rw_acquire_*` / `rw_release_*`, the Coil
/// `with_read` / `with_write`) as a `Mutex`'s does.
pub struct RwLockInner {
    lock: RawRwLock,
    value: UnsafeCell<PortableValue>,
    /// Tasks waiting to lock it (woken by every release).
    waiters: ThreadWaiters,
}

unsafe impl Send for RwLockInner {}
unsafe impl Sync for RwLockInner {}

impl RwLockInner {
    fn new(initial: PortableValue) -> Self {
        Self {
            lock: RawRwLock::INIT,
            value: UnsafeCell::new(initial),
            waiters: ThreadWaiters::default(),
        }
    }

    /// Take it shared (`write` false) or exclusive, or (under a task
    /// scheduler, when it is held the other way) park the running task
    /// until a release. False when it parked.
    fn lock_or_park_task(&self, write: bool) -> bool {
        let try_lock = || {
            if write {
                self.lock.try_lock_exclusive()
            } else {
                self.lock.try_lock_shared()
            }
        };
        if try_lock() {
            return true;
        }
        match self.waiters.park_unless(try_lock) {
            Some(locked) => locked,
            None => {
                // The holder may be a queued job (see `help_while_blocked`).
                loop {
                    let locked = if write {
                        self.lock.try_lock_exclusive_for(HELP_SLICE)
                    } else {
                        self.lock.try_lock_shared_for(HELP_SLICE)
                    };
                    if locked {
                        return true;
                    }
                    help_while_blocked();
                }
            }
        }
    }

    fn try_lock(&self, write: bool) -> bool {
        if write {
            self.lock.try_lock_exclusive()
        } else {
            self.lock.try_lock_shared()
        }
    }

    /// Release a hold taken with `write` as given.
    ///
    /// # Safety
    /// The caller holds the lock that way.
    pub(crate) unsafe fn unlock(&self, write: bool) {
        unsafe {
            if write {
                self.lock.unlock_exclusive();
            } else {
                self.lock.unlock_shared();
            }
        }
        self.waiters.wake_all();
    }

    /// Payload pointer while `lock` is held (written only exclusive).
    fn value(&self) -> *mut PortableValue {
        self.value.get()
    }
}

/// Releases a [`RwLockInner`] hold on drop.
struct RwUnlock<'a>(&'a RwLockInner, bool);

impl Drop for RwUnlock<'_> {
    fn drop(&mut self) {
        unsafe { self.0.unlock(self.1) }
    }
}

thread_local! {
    static HELD_MUTEX: RefCell<Option<(u64, Arc<MutexInner>)>> = const { RefCell::new(None) };
}

/// Per-run host runtime binding.
pub(crate) struct MachineHostState {
    buffers: Option<crate::memory::rawbuf::Binding>,
    raw: *mut (),
    call_function: unsafe fn(*mut (), u32, &[Value]) -> Value,
    speculative_out: unsafe fn(*mut (), Arc<JoinState>),
    // Built on demand from `raw`: `execute` is re-entered after every FFI
    // call, so cloning these up front (the natives) cost more than the
    // call itself.
    spawn_context: unsafe fn(*mut ()) -> Option<ThreadSpawnContext>,
    io_reactor: Option<std::sync::Arc<crate::io_reactor::IoReactor>>,
    cpu_reactor: Option<std::sync::Arc<crate::reactor::Reactor>>,
}

thread_local! {
    static HOST_STATE: RefCell<Option<MachineHostState>> = const { RefCell::new(None) };
}

pub(crate) fn buffer_pool() -> Option<Arc<crate::memory::rawbuf::Pool>> {
    HOST_STATE
        .try_with(|state| state.try_borrow().ok()?.as_ref()?.buffers.as_ref()?.pool())
        .ok()
        .flatten()
}

pub(crate) struct HostStateGuard {
    prev: Option<MachineHostState>,
}

impl HostStateGuard {
    /// Bind only `io`, for a test of the IO natives.
    #[cfg(test)]
    pub(crate) fn enter_io(io: Arc<crate::io_reactor::IoReactor>) -> Self {
        unsafe fn no_call(_: *mut (), _: u32, _: &[Value]) -> Value {
            Value::default()
        }
        unsafe fn no_out(_: *mut (), _: Arc<JoinState>) {}
        unsafe fn no_context(_: *mut ()) -> Option<ThreadSpawnContext> {
            None
        }
        let prev = HOST_STATE.with(|c| c.borrow_mut().take());
        HOST_STATE.with(|c| {
            *c.borrow_mut() = Some(MachineHostState {
                buffers: None,
                raw: std::ptr::null_mut(),
                call_function: no_call,
                speculative_out: no_out,
                spawn_context: no_context,
                io_reactor: Some(io),
                cpu_reactor: None,
            });
        });
        Self { prev }
    }

    /// Bind the native driver `d`: host natives on this thread spawn,
    /// steal and call back through it.
    pub(crate) fn enter_driver(d: &mut crate::driver::Driver<'_>) -> Self {
        let prev = HOST_STATE.with(|c| c.borrow_mut().take());
        let io_reactor = Some(Arc::clone(&d.rt.io_reactor));
        let cpu_reactor = Some(Arc::clone(&d.rt.reactor));
        HOST_STATE.with(|c| {
            *c.borrow_mut() = Some(MachineHostState {
                buffers: Some(d.buffer_binding()),
                raw: std::ptr::from_mut(d).cast(),
                call_function: Self::driver_call,
                speculative_out: Self::driver_speculative_out,
                spawn_context: Self::driver_spawn_context,
                io_reactor,
                cpu_reactor,
            });
        });
        Self { prev }
    }

    /// # Safety
    /// `raw` is the driver [`Self::enter_driver`] bound, still alive.
    unsafe fn driver<'a>(raw: *mut ()) -> &'a mut crate::driver::Driver<'static> {
        unsafe { &mut *raw.cast::<crate::driver::Driver<'static>>() }
    }

    unsafe fn driver_call(raw: *mut (), offset: u32, args: &[Value]) -> Value {
        let d = unsafe { Self::driver(raw) };
        d.call(offset as usize, args)
            .map_or_else(Value::default, |(lo, _)| Value::from(lo))
    }

    unsafe fn driver_spawn_context(raw: *mut ()) -> Option<ThreadSpawnContext> {
        unsafe { Self::driver(raw) }.thread_spawn_context()
    }

    unsafe fn driver_speculative_out(raw: *mut (), state: Arc<JoinState>) {
        let out = &unsafe { Self::driver(raw) }.rt.speculative_out;
        let _ = state.spawned_in.set(Arc::downgrade(out));
        let mut jobs = out.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|s| !s.joined.load(Ordering::SeqCst));
        // A job ahead of it failed and is not joined yet: this one is part
        // of that failed fork-join's attempt ([`JoinState::cancel_later`]).
        let doomed = jobs.iter().any(|s| s.failed.load(Ordering::SeqCst));
        jobs.push(Arc::clone(&state));
        drop(jobs);
        if doomed {
            state.cancel();
        }
    }
}

impl Drop for HostStateGuard {
    fn drop(&mut self) {
        HOST_STATE.with(|c| *c.borrow_mut() = self.prev.take());
    }
}

fn host_call_function(entry: u32, args: &[Value]) -> Result<Value, ThreadErrorTag> {
    let (raw, call_fn) = HOST_STATE.with(|c| {
        let state = c.borrow();
        let Some(state) = state.as_ref() else {
            return Err(ThreadErrorTag::Other);
        };
        Ok((state.raw, state.call_function))
    })?;
    Ok(unsafe { (call_fn)(raw, entry, args) })
}

/// Whether the driver at `raw` is the one bound on this thread
/// ([`HostStateGuard::enter_driver`]): false on a thread C started.
pub(crate) fn driver_bound_here(raw: *mut ()) -> bool {
    HOST_STATE.with(|c| c.borrow().as_ref().is_some_and(|s| s.raw == raw))
}

fn host_spawn_context() -> Result<ThreadSpawnContext, ThreadErrorTag> {
    HOST_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| unsafe { (s.spawn_context)(s.raw) })
            .ok_or(ThreadErrorTag::Other)
    })
}

/// `thread_par_room()`: whether the pool this runtime submits to has a
/// worker free for another job ([`crate::reactor::Reactor::has_room`]).
/// No: auto-par's fork-join runs its work on this thread, as a job would
/// only wait in the queue behind the ones that fill the pool.
fn host_par_room(heap: &mut Heap, _args: &[Value]) -> Value {
    // A `#[realtime]` call never waits on the pool (`crate::realtime`).
    if heap.watching() {
        return Value::from(false);
    }
    let room = HOST_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.cpu_reactor.as_ref().map(|r| r.has_room()))
    });
    // A runtime bound to no pool (no driver yet) spawns through the shared
    // one, which has room unless this target has no threads.
    Value::from(room.unwrap_or(!crate::host_threads::no_threads()))
}

/// The host wiring of [`host_par_room`].
pub const PAR_ROOM_WIRING: &[(&str, usize, crate::HostValueFn)] =
    &[(common::THREAD_PAR_ROOM_NATIVE, 0, host_par_room)];

/// Note a shared-heap job the bound run has out, until it is joined.
fn host_speculative_out(job: &Arc<JoinState>) {
    HOST_STATE.with(|c| {
        if let Some(state) = c.borrow().as_ref() {
            unsafe { (state.speculative_out)(state.raw, Arc::clone(job)) }
        }
    });
}

/// Join a fork's job whose fork-join a panic unwound before its join. The
/// fork-join's own `join` of it, should it still run (another task's),
/// fails, and that fork reruns sequentially.
pub(crate) fn join_abandoned<H: crate::collect::GcHost + ?Sized>(h: &mut H, state: &JoinState) {
    if state.detached.load(Ordering::SeqCst) || state.joined.swap(true, Ordering::SeqCst) {
        return;
    }
    let reactor = Arc::clone(&h.rt().reactor);
    let _ = reactor.wait_join(state);
    if let Some(handle) = state
        .join_handle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = handle.join();
    }
}

/// Block on IO readiness using the bound runtime's reactors. Queued CPU jobs run on
/// a spare thread meanwhile, never nested under the wait (#869).
pub(crate) fn host_io_wait(
    handle: crate::io_handle::WaitHandle,
    interest: crate::io_reactor::Interest,
    timeout: Option<std::time::Duration>,
) -> Result<(), crate::io::IoErrorTag> {
    use crate::io_reactor::IoReactor;

    let (io, cpu) = HOST_STATE.with(|c| {
        let state = c.borrow();
        match state.as_ref() {
            Some(s) => (s.io_reactor.clone(), s.cpu_reactor.clone()),
            None => (None, None),
        }
    });
    let wait = |timeout| match (&io, &cpu) {
        (Some(io), Some(cpu)) => {
            io.wait_fd_helping(handle, interest, timeout, || cpu.help_off_stack())
        }
        (Some(io), None) => io.wait_fd(handle, interest, timeout),
        (None, _) => IoReactor::new().wait_fd(handle, interest, timeout),
    };
    io_wait_unless_stopped(timeout, wait)
}

/// How long a wait that a `signal` stop must reach sleeps between looks.
const STOP_SLICE: std::time::Duration = std::time::Duration::from_millis(50);

/// Run `wait(timeout)`, in slices of [`STOP_SLICE`] once a program has
/// signal handlers, so a stop ends it early ([`stop_calls`]).
fn io_wait_unless_stopped(
    timeout: Option<std::time::Duration>,
    wait: impl Fn(Option<std::time::Duration>) -> Result<(), crate::io::IoErrorTag>,
) -> Result<(), crate::io::IoErrorTag> {
    use crate::io::IoErrorTag;
    if !STOP_ARMED.load(Ordering::SeqCst) {
        return wait(timeout);
    }
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    loop {
        if stopping() {
            return Err(IoErrorTag::Other);
        }
        let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        let step = left.map_or(STOP_SLICE, |l| l.min(STOP_SLICE));
        match wait(Some(step)) {
            Err(IoErrorTag::TimedOut) if left.is_none_or(|l| l > step) => {}
            r => return r,
        }
    }
}

/// Wait until `fd` has input, or a `signal` stop: a blocking read of a
/// terminal or pipe would sleep through the stop (`SA_RESTART`). Only once
/// a program has signal handlers, and only for a descriptor in blocking
/// mode (a non-blocking one returns at once and parks the task instead).
#[cfg(unix)]
pub(crate) fn wait_readable_unless_stopped(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    if !STOP_ARMED.load(Ordering::SeqCst) {
        return Ok(());
    }
    // SAFETY: F_GETFL on a descriptor this handle owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_NONBLOCK != 0 {
        return Ok(());
    }
    loop {
        if stopping() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack.
        let r = unsafe { libc::poll(&mut p, 1, STOP_SLICE.as_millis() as libc::c_int) };
        if r > 0
            || (r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
        {
            return Ok(());
        }
    }
}

/// Run the blocking read `read` so a `signal` stop ends it: Windows has no
/// readiness poll for a console or an anonymous pipe, so the thread is
/// listed while it reads and [`stop_calls`] cancels its synchronous IO
/// ([`cancel_blocked_reads`]). Only once a program has signal handlers.
#[cfg(windows)]
pub(crate) fn read_unless_stopped<T>(
    read: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    if !STOP_ARMED.load(Ordering::SeqCst) {
        return read();
    }
    let Some(me) = win_read::BlockedRead::list() else {
        return read();
    };
    // Listed before this look: a stop from here on cancels the read.
    if stopping() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    let out = read();
    drop(me);
    match out {
        // ERROR_OPERATION_ABORTED, or a console read ended by Ctrl+C.
        Err(_) | Ok(_) if stopping() => Err(std::io::ErrorKind::Interrupted.into()),
        out => out,
    }
}

/// Cancel the synchronous IO of every thread in [`read_unless_stopped`],
/// again every 20 ms until each has left it: a cancel that comes before
/// the read starts finds nothing to cancel.
#[cfg(windows)]
fn cancel_blocked_reads() {
    if win_read::none_listed() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("coil-stop-reads".into())
        .spawn(|| {
            while win_read::cancel_listed() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
}

#[cfg(windows)]
mod win_read {
    use std::sync::Mutex;

    type Handle = *mut std::ffi::c_void;

    const DUPLICATE_SAME_ACCESS: u32 = 2;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> Handle;
        fn GetCurrentProcess() -> Handle;
        fn DuplicateHandle(
            src_proc: Handle,
            src: Handle,
            dst_proc: Handle,
            dst: *mut Handle,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn CloseHandle(h: Handle) -> i32;
        fn CancelSynchronousIo(thread: Handle) -> i32;
    }

    /// A thread handle, kept only while its thread is listed.
    struct Thread(Handle);
    // SAFETY: a kernel handle is usable from any thread.
    unsafe impl Send for Thread {}

    /// Threads in a blocking read, by a key of their own.
    static LISTED: Mutex<Vec<(u64, Thread)>> = Mutex::new(Vec::new());
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn listed() -> std::sync::MutexGuard<'static, Vec<(u64, Thread)>> {
        LISTED.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This thread, listed until dropped.
    pub(super) struct BlockedRead(u64);

    impl BlockedRead {
        /// List the calling thread; `None` when its handle cannot be had.
        pub(super) fn list() -> Option<Self> {
            let mut h: Handle = std::ptr::null_mut();
            // SAFETY: the pseudo handles of this process and thread; `h`
            // receives a real handle this module closes.
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    GetCurrentThread(),
                    GetCurrentProcess(),
                    &mut h,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if ok == 0 {
                return None;
            }
            let key = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            listed().push((key, Thread(h)));
            Some(Self(key))
        }
    }

    impl Drop for BlockedRead {
        fn drop(&mut self) {
            let mut l = listed();
            if let Some(i) = l.iter().position(|(k, _)| *k == self.0) {
                let (_, t) = l.swap_remove(i);
                // SAFETY: the handle `list` duplicated; no one else holds it.
                unsafe { CloseHandle(t.0) };
            }
        }
    }

    pub(super) fn none_listed() -> bool {
        listed().is_empty()
    }

    /// Cancel each listed thread's synchronous IO; whether any is listed.
    pub(super) fn cancel_listed() -> bool {
        let l = listed();
        for (_, t) in l.iter() {
            // SAFETY: a live thread handle (closed only under this lock).
            unsafe { CancelSynchronousIo(t.0) };
        }
        !l.is_empty()
    }
}

/// Whether a program registered a `signal` handler ([`arm_stop`]).
pub(crate) fn stop_armed() -> bool {
    STOP_ARMED.load(Ordering::SeqCst)
}

/// Block on IO readiness without CPU help-steal.
///
/// A task's connect probe uses this path (COI-116): `wait_fd_helping` can
/// nest the peer `thread::spawn` job under the client's wait on a 1-worker
/// reactor, so both sides park on the same OS stack and time out. Pool
/// workers still run the peer.
pub(crate) fn host_io_wait_no_help(
    handle: crate::io_handle::WaitHandle,
    interest: crate::io_reactor::Interest,
    timeout: Option<std::time::Duration>,
) -> Result<(), crate::io::IoErrorTag> {
    use crate::io_reactor::IoReactor;

    let io = HOST_STATE.with(|c| c.borrow().as_ref().and_then(|s| s.io_reactor.clone()));
    match io {
        Some(io) => io.wait_fd(handle, interest, timeout),
        None => IoReactor::new().wait_fd(handle, interest, timeout),
    }
}

/// Drop async waiters registered on `handle` (stream close).
pub(crate) fn host_cancel_waiters_for(handle: crate::io_handle::WaitHandle) {
    HOST_STATE.with(|c| {
        if let Some(io) = c.borrow().as_ref().and_then(|s| s.io_reactor.as_ref()) {
            io.cancel_waits_for(handle);
        }
    });
}

/// Poll async waiters once on the bound IO reactor.
pub(crate) fn host_io_drive() -> usize {
    HOST_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.io_reactor.as_ref())
            .map(|io| io.poll_once(Some(std::time::Duration::ZERO)))
            .unwrap_or(0)
    })
}

/// Block until any registered async waiter is ready (batch poll).
pub(crate) fn host_io_wait_ready() -> usize {
    HOST_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.io_reactor.as_ref())
            .map(|io| io.wait_any(None))
            .unwrap_or(0)
    })
}

/// Allocate the `set` error enum variant for `tag` on the heap.
pub fn alloc_thread_error(heap: &mut Heap, set: ErrorSet, tag: ThreadErrorTag) -> Value {
    let _ = common::BUILTIN_THREAD_ERROR_ENUMS;
    if (set, tag) == (ErrorSet::Thread, ThreadErrorTag::Panicked) {
        let message = JOIN_PANIC
            .with(|p| p.borrow_mut().take())
            .unwrap_or_default();
        let gc = heap.intern(message);
        let message = Value::from(gc.as_ptr() as *mut u8 as u64);
        let kinds = common::pack_word_kinds([common::WORD_POINTER]);
        return alloc_enum(
            heap,
            tag.tag_in(set),
            EnumPayload::one(message).with_kinds(kinds),
        );
    }
    alloc_enum(heap, tag.tag_in(set), vec![])
}

pub fn as_result_value(heap: &mut Heap, set: ErrorSet, r: Result<Value, ThreadErrorTag>) -> Value {
    match r {
        Ok(v) => pack_result_or_panic(heap, Ok(v)),
        Err(tag) => {
            let err = alloc_thread_error(heap, set, tag);
            pack_result_or_panic(heap, Err(err))
        }
    }
}

pub fn as_result_unit(heap: &mut Heap, set: ErrorSet, r: Result<(), ThreadErrorTag>) -> Value {
    match r {
        Ok(()) => pack_result_unit_or_panic(heap, Ok(())),
        Err(tag) => {
            let err = alloc_thread_error(heap, set, tag);
            pack_result_unit_or_panic(heap, Err(err))
        }
    }
}

fn alloc_enum(heap: &mut Heap, tag: u32, payload: impl Into<EnumPayload>) -> Value {
    heap.alloc_enum_value(tag, payload)
}

pub(crate) fn is_immediate_value(heap: &Heap, v: Value) -> bool {
    v.is_zero() || !heap.contains_addr(v.bits())
}

pub fn value_to_portable(heap: &Heap, v: Value) -> Result<PortableValue, ThreadErrorTag> {
    encode_root(heap, v, false)
}

fn encode_root(heap: &Heap, v: Value, statics: bool) -> Result<PortableValue, ThreadErrorTag> {
    // A static stays each thread's own: copied.
    if !statics && let Some(w) = share_root(heap, v) {
        return Ok(PortableValue::Shared(w));
    }
    // A copy of a graph, not of a word that names none.
    if !is_immediate_value(heap, v) {
        PORTABLE_ENCODE_COUNT.with(|c| {
            c.fetch_add(1, Ordering::Relaxed);
        });
    }
    let mut cx = Encode {
        visited: HashSet::default(),
        statics,
    };
    encode_value(heap, v, &mut cx)
}

/// Share `v` with another thread by pointer instead of copying it (B2.3):
/// when this heap shares objects ([`Heap::shares_objects`]) and every
/// object `v` reaches can be named from another heap, the graph is marked
/// shared (copy-on-write) and [`crate::memory::FLAG_XHEAP`] (counted
/// atomically from then on), and the word gains the owner it crosses with.
/// `None`: copy it instead. That is a value with no object, or one that
/// reaches an object that cannot be shared: one written in place by design
/// (an identity class, a pinned object), an immortal one of a heap that may
/// go before the receiver (a thread's constant from before its first
/// spawn), or a kind that requires a copy or refusal (closure, stream). A
/// heap whose strategy counts nothing (`NoFree`) shares nothing. The main
/// heap's constants cross unmarked ([`Heap::constant_for_threads`]), and a
/// heap that shares objects takes its constants from the frozen arena.
///
/// The walk stops at an object marked before: everything it names was
/// marked with it, and an object so marked is never written in place
/// ([`Heap::cow_unique`]), so nothing unmarked hangs under it later. It
/// marks as it goes, so the mark is its visited set; a walk that then
/// meets an object it cannot share takes its marks off again, so no later
/// walk stops above that object.
/// Another heap's object under `v` is one that crossed to this heap, so it
/// is marked already, or one of the frozen arena's: skipped either way.
fn share_root(heap: &Heap, v: Value) -> Option<SharedWord> {
    // A shared object's heap stays until the last other owner goes, which
    // only a strategy that counts sees: under one that does not, copy.
    if !heap.shares_objects()
        || !crate::memory::capabilities(heap.memory()).counts
        || is_immediate_value(heap, v)
        || crate::frozen::contains(v.bits())
    {
        return None;
    }
    let root = heap.find_object_by_addr(v.bits())?;
    if !root.is_xheap() && !heap.owns_slot(root.addr()) {
        return None;
    }
    let mut stack = vec![root];
    let mut marked = Vec::new();
    let mut shareable = true;
    while let Some(o) = stack.pop() {
        // Marked before, or a constant of the main heap, which other
        // threads name in place unmarked.
        if o.is_xheap() || heap.constant_for_threads(o) {
            continue;
        }
        if o.rc_count() == crate::memory::COUNT_IMMORTAL || o.is_pinned() {
            shareable = false;
            break;
        }
        match o {
            Object::String(_) | Object::Array(_) | Object::Enum(_) => {}
            Object::Instance(gc) => {
                let t = gc.as_ref().type_id;
                if t == 0 || heap.is_identity_type(t) {
                    shareable = false;
                    break;
                }
            }
            // A handle: an `Arc` under it, no heap graph.
            Object::Sender(_) | Object::Receiver(_) | Object::Mutex(_) | Object::RwLock(_) => {}
            _ => {
                shareable = false;
                break;
            }
        }
        o.set_xheap();
        marked.push(o);
        o.for_each_own_reference(heap, &mut |c| stack.push(c));
    }
    if !shareable {
        for o in &marked {
            o.clear_xheap();
        }
        return None;
    }
    for o in &marked {
        o.set_shared();
    }
    heap.xlive_add(marked.len() as u64);
    root.rc_inc_atomic();
    Some(SharedWord(root.addr()))
}

/// One [`value_to_portable`] walk.
struct Encode {
    visited: HashSet<u64, AddrHashBuilder>,
    /// Copying the spawner's statics for an isolate worker: a stream
    /// anywhere in the value becomes [`PortableValue::StdStream`] or
    /// [`PortableValue::UnsentStream`] instead of refusing the value
    /// (#1684, #1708). Spawn arguments and channel sends refuse it.
    statics: bool,
}

fn encode_value(heap: &Heap, v: Value, cx: &mut Encode) -> Result<PortableValue, ThreadErrorTag> {
    // A `thread::Shared` value crosses as its word: every thread reads the
    // frozen arena in place.
    if is_immediate_value(heap, v) || crate::frozen::contains(v.bits()) {
        return Ok(PortableValue::Immediate(v.bits()));
    }
    let addr = v.bits();
    let Some(obj) = heap.find_object_by_addr(addr) else {
        return Ok(PortableValue::Immediate(v.bits()));
    };
    // So does a constant of the main heap, which outlives the receiver.
    if !cx.statics && heap.shares_objects() && heap.constant_for_threads(obj) {
        return Ok(PortableValue::Immediate(v.bits()));
    }
    // Host handles share an `Arc` — no heap graph to traverse, and the same
    // handle may appear twice in a tuple/record without being a cycle.
    match &obj {
        Object::Sender(gc) => {
            return Ok(PortableValue::Sender(Arc::clone(&gc.as_ref().inner)));
        }
        Object::Receiver(gc) => {
            return Ok(PortableValue::Receiver(Arc::clone(&gc.as_ref().inner)));
        }
        Object::Mutex(gc) => {
            return Ok(PortableValue::MutexHandle(Arc::clone(&gc.as_ref().inner)));
        }
        Object::RwLock(gc) => {
            return Ok(PortableValue::RwLockHandle(Arc::clone(&gc.as_ref().inner)));
        }
        // Like a host handle: no graph under it, and one stream may appear
        // twice in a value.
        Object::Stream(gc) if cx.statics => return Ok(encode_static_stream(gc.as_ref())),
        _ => {}
    }
    // Immortal unit enums are address-shared singletons; re-visits are DAG
    // sharing, not cycles — encode by tag without consulting `visited`.
    if let Object::Enum(gc) = &obj
        && gc.as_ref().payload.is_empty()
    {
        return Ok(PortableValue::Enum {
            tag: gc.as_ref().tag,
            payload: vec![],
            type_id: 0,
            kinds: 0,
        });
    }
    // `visited` holds the objects on the path from the root: one seen
    // again there is a cycle, which a copy cannot keep. One reached twice
    // by two paths (`[s, s]`) is copied twice.
    if !cx.visited.insert(addr) {
        return Err(ThreadErrorTag::NotSendable);
    }
    let out = encode_object(heap, obj, cx);
    cx.visited.remove(&addr);
    out
}

fn encode_object(
    heap: &Heap,
    obj: Object,
    cx: &mut Encode,
) -> Result<PortableValue, ThreadErrorTag> {
    match obj {
        Object::String(gc) => Ok(PortableValue::String(gc.as_ref().data.to_string())),
        Object::Array(gc) if gc.as_ref().is_packed() => {
            Ok(PortableValue::Bytes(gc.as_ref().to_byte_vec()))
        }
        Object::Array(gc) if let Some(singles) = gc.as_ref().singles() => {
            Ok(PortableValue::Singles(singles.to_vec()))
        }
        // Two or more words per element (#3147): each word crosses as a
        // word of a one-word array would.
        Object::Array(gc) if let Some(lanes) = gc.as_ref().lane_words() => {
            let mut words = Vec::with_capacity(lanes.len());
            for w in lanes {
                words.push(encode_value(heap, *w, cx)?);
            }
            Ok(PortableValue::Lanes {
                words,
                k: u8::try_from(gc.as_ref().lanes()).map_err(|_| ThreadErrorTag::NotSendable)?,
                tag_mask: gc.as_ref().tag_mask(),
            })
        }
        Object::Array(gc) => {
            let mut out = Vec::with_capacity(gc.as_ref().len());
            for e in gc.as_ref().iter() {
                out.push(encode_value(heap, e, cx)?);
            }
            Ok(PortableValue::Array(out, gc.as_ref().elem_kind()))
        }
        Object::Enum(gc) => {
            let mut payload = Vec::with_capacity(gc.as_ref().payload.len());
            for m in &gc.as_ref().payload {
                payload.push(encode_value(heap, *m, cx)?);
            }
            Ok(PortableValue::Enum {
                tag: gc.as_ref().tag,
                payload,
                type_id: gc.as_ref().type_id,
                kinds: gc.as_ref().payload.kinds(),
            })
        }
        Object::Instance(gc) => {
            let inst = gc.as_ref();
            let mut fields = Vec::with_capacity(inst.slots().len());
            for v in inst.slots() {
                fields.push(encode_value(heap, *v, cx)?);
            }
            Ok(PortableValue::Instance {
                type_id: inst.type_id,
                fields,
                kinds: inst.own_kinds(),
            })
        }
        Object::Fn(gc) => {
            let f = gc.as_ref();
            if !is_fixed_callback(f) {
                return Err(ThreadErrorTag::NotSendable);
            }
            // Keep the enclosing walk's path so a capture pointing back to
            // this closure is refused, while repeated sibling values are fine.
            let mut captures = Vec::with_capacity(f.captures.len());
            for (i, &v) in f.captures.iter().enumerate() {
                captures.push(
                    if common::packed_word_kind(f.word_kinds, i) == common::WORD_SCALAR {
                        PortableValue::Immediate(v.bits())
                    } else {
                        encode_value(heap, v, cx)?
                    },
                );
            }
            Ok(PortableValue::Function {
                entry: f.entry,
                arity: f.arity,
                captures,
                kinds: f.word_kinds,
            })
        }
        Object::Stream(_)
        | Object::Thread(_)
        | Object::Coroutine(_)
        | Object::Library(_)
        | Object::Root(_)
        | Object::Weak(_) => Err(ThreadErrorTag::NotSendable),
        // Handled above; listed so the match stays exhaustive.
        Object::Sender(_) | Object::Receiver(_) | Object::Mutex(_) | Object::RwLock(_) => {
            unreachable!("host handles returned before deep encode")
        }
    }
}

/// A stream inside one of the spawner's statics, as an isolate worker
/// gets it: a standard stream is process-wide, so the worker opens its own
/// handle to it; a file or socket stream stays with the spawner.
fn encode_static_stream(s: &crate::memory::ObjStream) -> PortableValue {
    use crate::memory::StreamKind;
    match s.kind {
        StreamKind::Stdin | StreamKind::Stdout | StreamKind::Stderr => {
            PortableValue::StdStream(StdStreamCopy {
                kind: s.kind,
                closed: s.closed,
                read_timeout: s.read_timeout,
                write_timeout: s.write_timeout,
            })
        }
        _ => PortableValue::UnsentStream,
    }
}

pub fn portable_to_value(heap: &mut Heap, p: PortableValue) -> Result<Value, ThreadErrorTag> {
    decode_portable(heap, p)
}

/// [`portable_to_value`] for a value the runtime passes straight to a call
/// (a spawned thread's entry, its captures, a lock's callback): a callee
/// writes its parameters in place, as its callers make them unique first,
/// so a shared value ([`PortableValue::Shared`]) is copied at its top here,
/// as a caller's `Cow` would (its words stay shared and are copied on their
/// own writes).
fn portable_to_arg(heap: &mut Heap, p: PortableValue) -> Result<Value, ThreadErrorTag> {
    let shared = matches!(p, PortableValue::Shared(_));
    let v = decode_portable(heap, p)?;
    if shared && let Some(copy) = heap.cow_unique(v) {
        return Ok(copy);
    }
    Ok(v)
}

fn decode_portable(heap: &mut Heap, p: PortableValue) -> Result<Value, ThreadErrorTag> {
    match p {
        PortableValue::Immediate(raw) => Ok(Value::from(raw)),
        PortableValue::Function {
            entry,
            arity,
            captures,
            kinds,
        } => {
            let captures = captures
                .into_iter()
                .map(|c| decode_portable(heap, c))
                .collect::<Result<_, _>>()?;
            let f = ObjFn {
                entry,
                arity,
                is_rest: false,
                filled_mask: 0,
                captured_args: Vec::new(),
                captures,
                dicts: None,
                word_kinds: kinds,
            };
            let (obj, _) = heap.alloc(f, Object::Fn);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::String(s) => {
            let gc = heap.alloc_string(s);
            Ok(Value::from(gc.as_ptr() as *mut u8 as u64))
        }
        PortableValue::Array(elems, kind) => {
            let mut elements = Vec::with_capacity(elems.len());
            for e in elems {
                elements.push(decode_portable(heap, e)?);
            }
            let (obj, _) = heap.alloc(ObjArray::new(elements).of_kind(kind), Object::Array);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Bytes(bytes) => {
            let (obj, _) = heap.alloc(ObjArray::from_bytes(bytes), Object::Array);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Singles(singles) => {
            let (obj, _) = heap.alloc(ObjArray::from_singles(singles), Object::Array);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Lanes { words, k, tag_mask } => {
            let mut lanes = Vec::with_capacity(words.len());
            for w in words {
                lanes.push(decode_portable(heap, w)?);
            }
            let (obj, _) = heap.alloc(
                ObjArray::from_lanes(lanes, usize::from(k), tag_mask),
                Object::Array,
            );
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Enum {
            tag,
            payload,
            type_id,
            kinds,
        } => {
            // Unit variants and `()` are the shared immortals.
            if payload.is_empty() && type_id == 0 {
                return Ok(Value::from(heap.immortal_unit_enum(tag).addr()));
            }
            let mut members = Vec::with_capacity(payload.len());
            for pv in payload {
                let v = decode_portable(heap, pv)?;
                members.push(v);
            }
            let mut obj_enum = ObjEnum::new(tag, EnumPayload::from_vec(members).with_kinds(kinds));
            obj_enum.type_id = type_id;
            let (obj, _) = heap.alloc(obj_enum, Object::Enum);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Instance {
            type_id,
            fields,
            kinds,
        } => {
            let mut slots = Vec::with_capacity(fields.len());
            for pv in fields {
                slots.push(decode_portable(heap, pv)?);
            }
            let (obj, _) = heap.alloc(
                ObjInstance::with_slots(type_id, slots).with_own_kinds(kinds),
                Object::Instance,
            );
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Sender(inner) => {
            let (obj, _) = heap.alloc(ObjSender { inner }, Object::Sender);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::Receiver(inner) => {
            let (obj, _) = heap.alloc(ObjReceiver { inner }, Object::Receiver);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::MutexHandle(inner) => {
            let (obj, _) = heap.alloc(ObjThreadMutex::new(inner), Object::Mutex);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::RwLockHandle(inner) => {
            let (obj, _) = heap.alloc(ObjRwLock { inner }, Object::RwLock);
            Ok(Value::from(obj.addr()))
        }
        PortableValue::StdStream(std) => {
            crate::io::stream_std_reopen(heap, &std).map_err(|_| ThreadErrorTag::Other)
        }
        PortableValue::UnsentStream => Ok(crate::io::alloc_unsent_stream(heap)),
        // The word's owner gives way once the code it is handed to has
        // counted it ([`Heap::rc_owe`]), as a fresh copy starts with none.
        PortableValue::Shared(w) => {
            let v = Value::from(w.into_raw());
            heap.rc_owe(v);
            Ok(v)
        }
        // The job's owner of its result comes along, as a shared word's
        // does.
        PortableValue::Adopted(a) => {
            let Some(AdoptedHeap(done)) = a.heap.lock().unwrap_or_else(|e| e.into_inner()).take()
            else {
                return Err(ThreadErrorTag::JoinFailed);
            };
            heap.absorb(*done);
            let v = Value::from(a.root);
            heap.rc_owe(v);
            Ok(v)
        }
    }
}

/// A fixed-arity callback whose arguments have not been partially applied.
/// Each caller handles the explicit captures separately.
fn is_fixed_callback(f: &ObjFn) -> bool {
    !f.is_rest && f.captured_args.is_empty() && f.filled_mask == 0 && f.dicts.is_none()
}

/// A function value `spawn` can run on another thread: its entry, arity and
/// `use` captures (sendable values, copied). Partial applications and rest
/// functions are not sendable.
fn spawn_fn_from_value(heap: &Heap, v: Value) -> Result<(u32, u32, Vec<SpawnArg>), ThreadErrorTag> {
    let Some(Object::Fn(gc)) = heap.find_object_by_addr(v.bits()) else {
        return Err(ThreadErrorTag::NotSendable);
    };
    let f = gc.as_ref();
    if !is_fixed_callback(f) {
        return Err(ThreadErrorTag::NotSendable);
    }
    let captures = f
        .captures
        .iter()
        .map(|c| value_to_spawn_arg(heap, *c))
        .collect::<Result<_, _>>()?;
    Ok((f.entry, f.arity, captures))
}

pub fn value_to_spawn_arg(heap: &Heap, v: Value) -> Result<SpawnArg, ThreadErrorTag> {
    spawn_arg_from(heap, v, false)
}

/// One of the spawner's statics as an isolate worker gets it: copied like
/// a spawn argument, except that a stream anywhere in it (the whole value,
/// a tuple element, a class field, a closure capture) is reopened if it is
/// a standard stream and otherwise becomes one that panics when used
/// ([`Encode::statics`], #1684, #1708).
fn value_to_static_arg(heap: &Heap, v: Value) -> Result<SpawnArg, ThreadErrorTag> {
    spawn_arg_from(heap, v, true)
}

fn spawn_arg_from(heap: &Heap, v: Value, statics: bool) -> Result<SpawnArg, ThreadErrorTag> {
    if let Some(obj) = heap.find_object_by_addr(v.bits()) {
        match obj {
            Object::Sender(gc) => {
                return Ok(SpawnArg::Sender(Arc::clone(&gc.as_ref().inner)));
            }
            Object::Receiver(gc) => {
                return Ok(SpawnArg::Receiver(Arc::clone(&gc.as_ref().inner)));
            }
            Object::Mutex(gc) => {
                return Ok(SpawnArg::Mutex(Arc::clone(&gc.as_ref().inner)));
            }
            Object::RwLock(gc) => {
                return Ok(SpawnArg::RwLock(Arc::clone(&gc.as_ref().inner)));
            }
            _ => {}
        }
    }
    Ok(SpawnArg::Value(encode_root(heap, v, statics)?))
}

/// Each eligible compiler fork argument can borrow its own transport count through
/// decode and the entry call. Index by argument position, never address:
/// aliases have independent tokens. Dropping the batch on an error or
/// unwind releases each token through SharedWord, even if
/// no argument has yet been retained. Other arguments follow the existing
/// decode-all, then retain-all contract.
#[derive(Default)]
pub(crate) struct WorkerArgs {
    values: Vec<Value>,
    carried: [Option<SharedWord>; common::MAX_THREAD_SPAWN_ARGS],
}

impl WorkerArgs {
    pub(crate) fn decode(
        heap: &mut Heap,
        args: Vec<SpawnArg>,
        fork: bool,
    ) -> Result<Self, ThreadErrorTag> {
        let eligible = fork && args.len() <= common::MAX_THREAD_SPAWN_ARGS;
        let mut batch = Self {
            values: Vec::with_capacity(args.len()),
            ..Self::default()
        };
        for arg in args {
            batch.push(heap, arg, eligible)?;
        }
        for (index, &value) in batch.values.iter().enumerate() {
            if !batch.owns(index) {
                heap.rc_retain(value);
            }
        }
        Ok(batch)
    }

    fn push(
        &mut self,
        heap: &mut Heap,
        arg: SpawnArg,
        eligible: bool,
    ) -> Result<(), ThreadErrorTag> {
        let value = match arg {
            SpawnArg::Read(PortableValue::Shared(w))
                if eligible && heap.carry_read_owner(w.0, true) =>
            {
                let value = Value::from(w.0);
                self.carried[self.values.len()] = Some(w);
                value
            }
            other => spawn_arg_to_value(heap, other)?,
        };
        self.values.push(value);
        Ok(())
    }

    fn owns(&self, index: usize) -> bool {
        self.carried.get(index).is_some_and(Option::is_some)
    }

    pub(crate) fn values(&self) -> &[Value] {
        &self.values
    }

    // Consume the token once, at its position in ordinary release order.
    // rc_drop still drains pending owners, including any repeated argument.
    pub(crate) fn release(mut self, heap: &mut Heap) {
        for (index, &value) in self.values.iter().enumerate() {
            if let Some(word) = self.carried.get_mut(index).and_then(Option::take) {
                heap.rc_drop(Value::from(word.into_raw()));
            } else {
                heap.rc_drop(value);
            }
        }
    }
}

/// Install into a fresh worker static. Only a compiler fork's read
/// argument names the very same object without a possible top copy.
/// Consume the token at the store, with no fallible work in between.
/// Otherwise keep the decode, deferred release and retain protocol.
pub(crate) fn install_worker_static(heap: &mut Heap, slot: &mut Value, arg: SpawnArg) {
    debug_assert_eq!(*slot, Value::default());
    match arg {
        SpawnArg::Read(PortableValue::Shared(w)) if heap.carry_read_owner(w.0, false) => {
            *slot = Value::from(w.into_raw());
        }
        other => {
            if let Ok(v) = spawn_arg_to_value(heap, other) {
                heap.rc_retain(v);
                *slot = v;
            }
        }
    }
}

pub(crate) fn spawn_arg_to_value(heap: &mut Heap, arg: SpawnArg) -> Result<Value, ThreadErrorTag> {
    match arg {
        SpawnArg::Value(pv) => portable_to_arg(heap, pv),
        SpawnArg::Read(pv) => decode_portable(heap, pv),
        SpawnArg::Sender(inner) => {
            let (obj, _) = heap.alloc(ObjSender { inner }, Object::Sender);
            Ok(Value::from(obj.addr()))
        }
        SpawnArg::Receiver(inner) => {
            let (obj, _) = heap.alloc(ObjReceiver { inner }, Object::Receiver);
            Ok(Value::from(obj.addr()))
        }
        SpawnArg::Mutex(inner) => {
            let (obj, _) = heap.alloc(ObjThreadMutex::new(inner), Object::Mutex);
            Ok(Value::from(obj.addr()))
        }
        SpawnArg::RwLock(inner) => {
            let (obj, _) = heap.alloc(ObjRwLock { inner }, Object::RwLock);
            Ok(Value::from(obj.addr()))
        }
    }
}

pub(crate) struct SharedPrintWriter(pub(crate) Arc<Mutex<Vec<u8>>>);

impl Write for SharedPrintWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = self.0.lock().map_err(|_| std::io::ErrorKind::Other)?;
        g.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Context copied from the parent runtime when spawning.
pub struct ThreadSpawnContext {
    pub program: Arc<ThreadProgram>,
    pub natives: Natives,
    pub shared_print: Option<Arc<Mutex<Vec<u8>>>>,
    /// The stdout part of `shared_print` (see [`crate::io::set_shared_stdout_redirect`]).
    pub shared_stdout: Option<Arc<Mutex<Vec<u8>>>>,
    /// The stderr part of `shared_print`: stderr writes and panic messages.
    pub shared_stderr: Option<Arc<Mutex<Vec<u8>>>>,
    pub live_threads: LiveThreadRegistry,
    pub worker_cap: Arc<WorkerCap>,
    pub reactor: Arc<crate::reactor::Reactor>,
    pub io_reactor: Arc<crate::io_reactor::IoReactor>,
    /// Entry-script directory for relative `dload` (as the parent's).
    pub ffi_base_dir: Option<PathBuf>,
    /// `--ffi-search-path` dirs from the parent runtime.
    pub ffi_search_paths: Vec<PathBuf>,
    /// Fail-closed `dload` integrity (lock hash / trusted / host grants).
    pub dload_gate: crate::ffi::DloadGate,
    /// Parent's C struct layouts (pass-by-value FFI).
    pub struct_layouts: Arc<Vec<crate::CStructLayout>>,
    /// The libraries the parent's program loaded (#2902).
    pub ffi_recipes: crate::ffi::LibraryRecipes,
    /// The parent's static slots, raw: a shared-heap job reads the same
    /// startup `const`s (#1561). Its words name the parent's heap, so an
    /// isolate job takes copies ([`copy_statics_out`]) instead.
    pub statics: Arc<Vec<u64>>,
    /// The parent's native code (`None`: interpreter only).
    pub native: Option<Arc<crate::native::NativeCode>>,
}

impl Clone for ThreadSpawnContext {
    fn clone(&self) -> Self {
        Self {
            program: Arc::clone(&self.program),
            natives: self.natives.clone_registry(),
            shared_print: self.shared_print.clone(),
            shared_stdout: self.shared_stdout.clone(),
            shared_stderr: self.shared_stderr.clone(),
            live_threads: Arc::clone(&self.live_threads),
            worker_cap: Arc::clone(&self.worker_cap),
            reactor: Arc::clone(&self.reactor),
            io_reactor: Arc::clone(&self.io_reactor),
            ffi_base_dir: self.ffi_base_dir.clone(),
            ffi_search_paths: self.ffi_search_paths.clone(),
            dload_gate: self.dload_gate.clone(),
            struct_layouts: Arc::clone(&self.struct_layouts),
            ffi_recipes: Arc::clone(&self.ffi_recipes),
            statics: Arc::clone(&self.statics),
            native: self.native.clone(),
        }
    }
}

/// A standard stream (`stdin()` / `stdout()` / `stderr()`) inside one of
/// the spawner's statics: process-wide, so the worker opens its own handle
/// to it ([`crate::io::stream_std_reopen`], #1684).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StdStreamCopy {
    pub kind: crate::memory::StreamKind,
    pub closed: bool,
    pub read_timeout: Option<std::time::Duration>,
    pub write_timeout: Option<std::time::Duration>,
}

/// An isolate worker's statics: each of the spawner's slots copied out of
/// its heap the way spawn arguments are, so startup `const`s read the same
/// values in the worker (#1663). A `static let` starts at the value it had
/// when the worker was spawned, and the worker's writes stay its own. A
/// standard stream anywhere in a slot's value is reopened in the worker and
/// any other stream becomes one that panics when used (#1684, #1708). A
/// slot that is unset, or holds another value that cannot cross threads (a
/// cyclic graph), starts zeroed.
/// `read`: for a compiler-made fork, which only reads them (B2.4): each
/// static goes by pointer when it can ([`share_root`]), else it is copied.
pub(crate) fn copy_statics_out(
    heap: &Heap,
    words: &[u64],
    kinds: &[u8],
    read: bool,
) -> Vec<Option<SpawnArg>> {
    words
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            if w == 0 {
                return None;
            }
            let v = Value::from(w);
            if kinds.get(i) == Some(&common::WORD_SCALAR) || is_immediate_value(heap, v) {
                return Some(SpawnArg::Value(PortableValue::Immediate(w)));
            }
            // An `extern` block's library: the job's runtime loads its own
            // copy the first time it calls through this handle (#2902).
            if matches!(
                heap.find_object_by_addr(w),
                Some(crate::memory::Object::Library(_))
            ) {
                return Some(SpawnArg::Value(PortableValue::Immediate(w)));
            }
            if read && let Some(w) = share_root(heap, v) {
                return Some(SpawnArg::Read(PortableValue::Shared(w)));
            }
            value_to_static_arg(heap, v).ok()
        })
        .collect()
}

pub fn host_spawn(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_spawn(heap, args, false);
    as_result_value(heap, ErrorSet::Thread, r)
}

/// `speculative`: the job is an attempt its spawner discards when it fails
/// ([`crate::reactor::Job::speculative`]).
fn try_host_spawn(
    heap: &mut Heap,
    args: &[Value],
    speculative: bool,
) -> Result<Value, ThreadErrorTag> {
    // From the first thread on, values cross by pointer (B2.3).
    heap.publish_for_threads();
    // A closure's frame starts with its captures, then its parameters.
    let (entry, arity, mut spawn_args) = spawn_fn_from_value(heap, args[0])?;
    if args.len() > 1 {
        if args.len() - 1 != arity as usize {
            return Err(ThreadErrorTag::Other);
        }
        for v in &args[1..] {
            let arg = match value_to_spawn_arg(heap, *v)? {
                // A fork's body only reads what it is handed: no copy of
                // the top (B2.4).
                SpawnArg::Value(pv @ PortableValue::Shared(_)) if speculative => SpawnArg::Read(pv),
                arg => arg,
            };
            spawn_args.push(arg);
        }
    }
    let ctx = host_spawn_context()?;
    let live_threads = Arc::clone(&ctx.live_threads);
    let reactor = Arc::clone(&ctx.reactor);
    let state = Arc::new(if speculative {
        JoinState::new().speculative()
    } else {
        JoinState::new()
    });
    let statics = copy_statics_out(
        heap,
        &ctx.statics,
        &ctx.program.static_word_kinds,
        speculative,
    );
    let mut job =
        crate::reactor::job_from_spawn_context(ctx, entry, spawn_args, Arc::clone(&state));
    job.statics = Some(statics);
    job.speculative = speculative;
    if speculative {
        // Listed and noted as a shared-heap job is, so a failed join or
        // a panic cancels it too.
        note_child(&state);
        host_speculative_out(&state);
    }
    reactor.submit(job);
    register_live_thread(&live_threads, Arc::clone(&state));
    let (obj, _) = heap.alloc(ObjThread { state }, Object::Thread);
    Ok(Value::from(obj.addr()))
}

/// A Coil `fn(int) -> int` that a runtime thread can call, each call a
/// job the calling thread runs itself ([`crate::reactor::Reactor::run_now`]): what the `signal`
/// module's handlers run as ([`crate::signals`]). Its captures and the
/// statics are taken now, as `spawn` takes them, and copied to each call.
/// The result is `None` when the call panicked.
pub(crate) fn callback_from_value(
    heap: &mut Heap,
    f: Value,
) -> Result<impl Fn(i64) -> Option<i64> + Send + Sync + 'static, ThreadErrorTag> {
    heap.publish_for_threads();
    let (entry, arity, captures) = spawn_fn_from_value(heap, f)?;
    if arity != 1 {
        return Err(ThreadErrorTag::Other);
    }
    let ctx = host_spawn_context()?;
    let statics = copy_statics_out(heap, &ctx.statics, &ctx.program.static_word_kinds, false);
    let parts = Mutex::new((ctx, captures, statics));
    Ok(move |arg: i64| {
        let (ctx, mut args, statics) = {
            let p = parts.lock().unwrap_or_else(|e| e.into_inner());
            (p.0.clone(), p.1.clone(), p.2.clone())
        };
        args.push(SpawnArg::Value(PortableValue::Immediate(
            Value::from(arg).bits(),
        )));
        let reactor = Arc::clone(&ctx.reactor);
        let state = Arc::new(JoinState::new());
        let mut job = crate::reactor::job_from_spawn_context(ctx, entry, args, Arc::clone(&state));
        job.statics = Some(statics);
        reactor.run_now(job);
        match state.wait_result() {
            Ok(PortableValue::Immediate(bits)) => Some(Value::from(bits).as_int()),
            _ => None,
        }
    })
}

/// Spawn an auto-par chunk or arm. Only compiler-made fork-joins call this,
/// and each runs the same code itself when the join fails, so the job is
/// speculative: its panic is the join's failure and is not reported. It
/// runs on a heap of its own, like any thread (B2.4): its arguments and the
/// statics cross by pointer, marked, and its body reads them in place.
pub fn host_spawn_shared(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_spawn(heap, args, true);
    as_result_value(heap, ErrorSet::Thread, r)
}

pub fn host_join(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_join(heap, args[0]);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_value(heap, ErrorSet::Thread, r)
}

fn try_host_join(heap: &mut Heap, handle: Value) -> Result<Value, ThreadErrorTag> {
    let Some(Object::Thread(gc)) = heap.find_object_by_addr(handle.bits()) else {
        return Err(ThreadErrorTag::JoinFailed);
    };
    let state = Arc::clone(&gc.as_ref().state);
    if state.joined.load(Ordering::SeqCst) || state.detached.load(Ordering::SeqCst) {
        return Err(ThreadErrorTag::JoinFailed);
    }
    if state.park_task_until_done() {
        // The task runs `join` again once the thread finished.
        return Err(ThreadErrorTag::WouldBlock);
    }
    if state.joined.swap(true, Ordering::SeqCst) {
        return Err(ThreadErrorTag::JoinFailed);
    }
    let joined = match host_spawn_context() {
        Ok(ctx) => ctx.reactor.wait_join(&state),
        Err(_) => state.wait_result(),
    };
    if let Some(h) = state.join_handle.lock().unwrap().take() {
        let _ = h.join();
    }
    if let Err(ThreadErrorTag::Panicked) = joined {
        set_join_panic(state.take_panic_message().unwrap_or_default());
    }
    let joined = joined?;
    // An auto-par chunk's result is used up at once: it stays shared.
    let joined = if state.cancel.is_none() {
        own_joined_result(heap, joined)
    } else {
        joined
    };
    portable_to_value(heap, joined)
}

/// A finished thread's result shared by pointer (B2.3) keeps the thread's
/// heap alive as an orphan for as long as the result lives, holding its
/// chunks and a heap id (#3122). The thread is done, so `join` copies the
/// result into the joiner's heap instead and gives the shared word up: the
/// thread's heap goes once nothing else names its objects. A result that
/// is the joiner's own object, or that cannot be copied, stays shared.
fn own_joined_result(heap: &Heap, p: PortableValue) -> PortableValue {
    let PortableValue::Shared(w) = &p else {
        return p;
    };
    if heap.owns_slot(w.0) {
        return p;
    }
    let mut cx = Encode {
        visited: HashSet::default(),
        statics: false,
    };
    encode_value(heap, Value::from(w.0), &mut cx).unwrap_or(p)
}

pub fn host_detach(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_detach(heap, args[0]);
    as_result_unit(heap, ErrorSet::Thread, r)
}

fn try_host_detach(heap: &mut Heap, handle: Value) -> Result<(), ThreadErrorTag> {
    let Some(Object::Thread(gc)) = heap.find_object_by_addr(handle.bits()) else {
        return Err(ThreadErrorTag::JoinFailed);
    };
    let state = &gc.as_ref().state;
    if state.joined.load(Ordering::SeqCst) {
        return Err(ThreadErrorTag::JoinFailed);
    }
    state.detached.store(true, Ordering::SeqCst);
    if let Some(h) = state.join_handle.lock().unwrap().take() {
        std::mem::forget(h);
    }
    Ok(())
}

pub fn host_channel(heap: &mut Heap, _args: &[Value]) -> Value {
    let inner = Arc::new(ChannelInner::new());
    let (tx_obj, _) = heap.alloc(
        ObjSender {
            inner: Arc::clone(&inner),
        },
        Object::Sender,
    );
    let (rx_obj, _) = heap.alloc(ObjReceiver { inner }, Object::Receiver);
    let pair = vec![Value::from(tx_obj.addr()), Value::from(rx_obj.addr())];
    let kinds = common::pack_word_kinds([common::WORD_POINTER, common::WORD_POINTER]);
    let (tup, _) = heap.alloc(ObjEnum::tuple(&pair, kinds), Object::Enum);
    let v = Value::from(tup.addr());
    as_result_value(heap, ErrorSet::Channel, Ok(v))
}

pub fn host_send(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_send(heap, args[0], args[1], false);
    as_result_unit(heap, ErrorSet::Channel, r)
}

/// `send` of a number (`int`, `float`, `bool`): the word crosses as it is,
/// never read as an object it may share an address with (#3245).
pub fn host_send_word(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_send(heap, args[0], args[1], true);
    as_result_unit(heap, ErrorSet::Channel, r)
}

/// `value` as the portable copy a thread native keeps: a number `word` as
/// its bits, anything else by [`value_to_portable`]. An `int` that equals
/// a live object's address is still that `int` (#3245): on wasm32 the heap
/// lives at small addresses, so the guess `value_to_portable` makes from
/// the word alone fails there for ordinary counts.
fn portable_of(heap: &Heap, value: Value, word: bool) -> Result<PortableValue, ThreadErrorTag> {
    if word {
        return Ok(PortableValue::Immediate(value.bits()));
    }
    value_to_portable(heap, value)
}

fn try_host_send(
    heap: &mut Heap,
    tx: Value,
    value: Value,
    word: bool,
) -> Result<(), ThreadErrorTag> {
    let Some(Object::Sender(gc)) = heap.find_object_by_addr(tx.bits()) else {
        return Err(ThreadErrorTag::Disconnected);
    };
    let inner = &gc.as_ref().inner;
    if inner.is_closed() {
        return Err(ThreadErrorTag::Disconnected);
    }
    let pv = portable_of(heap, value, word)?;
    let mut q = inner.queue.lock().unwrap();
    if inner.is_closed() {
        return Err(ThreadErrorTag::Disconnected);
    }
    q.push_back(pv);
    inner.not_empty.notify_one();
    drop(q);
    inner.waiters.wake_all();
    Ok(())
}

pub fn host_recv(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_recv(heap, args[0]);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_value(heap, ErrorSet::Channel, r)
}

fn try_host_recv(heap: &mut Heap, rx: Value) -> Result<Value, ThreadErrorTag> {
    let Some(Object::Receiver(gc)) = heap.find_object_by_addr(rx.bits()) else {
        return Err(ThreadErrorTag::Disconnected);
    };
    let inner = &gc.as_ref().inner;
    let mut q = inner.queue.lock().unwrap();
    loop {
        if let Some(pv) = q.pop_front() {
            return portable_to_value(heap, pv);
        }
        if inner.is_closed() {
            return Err(ThreadErrorTag::Disconnected);
        }
        // A signal stops every run. A panic in main releases only this
        // run's workers so shutdown can join them (#3332). A worker
        // already asleep checks again within HELP_SLICE.
        if stopping()
            || HOST_STATE.with_borrow(|s| {
                s.as_ref()
                    .and_then(|h| h.cpu_reactor.as_ref())
                    .is_some_and(|r| r.main_panicked())
            })
        {
            return Err(ThreadErrorTag::Disconnected);
        }
        if inner.waiters.park_current() {
            // The task runs `recv` again after the next send or the close.
            return Err(ThreadErrorTag::WouldBlock);
        }
        if crate::host_threads::no_threads() {
            // The senders are queued thread jobs: run one here, then look again.
            drop(q);
            if !help_run_queued_job() {
                // Nothing left that could ever send.
                return Err(ThreadErrorTag::Disconnected);
            }
            q = inner.queue.lock().unwrap();
            continue;
        }
        // The sender may be a queued job (see `help_while_blocked`).
        drop(q);
        help_while_blocked();
        q = inner.queue.lock().unwrap();
        if q.is_empty() && !inner.is_closed() {
            q = inner.not_empty.wait_timeout(q, HELP_SLICE).unwrap().0;
        }
    }
}

/// Run one queued `thread::spawn` job on this thread (targets without OS
/// threads). False when none is queued.
fn help_run_queued_job() -> bool {
    let reactor = HOST_STATE.with(|c| c.borrow().as_ref().and_then(|s| s.cpu_reactor.clone()));
    reactor.is_some_and(|r| r.help_local_once())
}

/// How long an OS-level host wait sleeps between runs of [`help_while_blocked`].
const HELP_SLICE: std::time::Duration = std::time::Duration::from_millis(5);

/// Run queued `thread::spawn` jobs on spare threads before an OS-level
/// block in a host wait (`recv`, `lock`, a join without a reactor). A
/// thread on a pool worker queues the threads it spawns on that worker's
/// own deque, so a wait for one of them with every other executor busy or
/// waiting the same way would never end. Off this stack, as an IO wait
/// helps (#869): a job run under the wait could wait on the frame it sits
/// on. A no-op without a reactor (a bare runtime) or nothing queued.
fn help_while_blocked() {
    let reactor = HOST_STATE.with(|c| c.borrow().as_ref().and_then(|s| s.cpu_reactor.clone()));
    if let Some(r) = reactor {
        r.help_off_stack();
    }
}

pub fn host_try_send(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_try_send(heap, args[0], args[1], false);
    as_result_unit(heap, ErrorSet::Channel, r)
}

/// `try_send` of a number, as [`host_send_word`].
pub fn host_try_send_word(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_try_send(heap, args[0], args[1], true);
    as_result_unit(heap, ErrorSet::Channel, r)
}

/// Non-blocking send. The channel is unbounded today, so this matches `try_host_send`.
fn try_host_try_send(
    heap: &mut Heap,
    tx: Value,
    value: Value,
    word: bool,
) -> Result<(), ThreadErrorTag> {
    try_host_send(heap, tx, value, word)
}

pub fn host_try_recv(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_try_recv(heap, args[0]);
    as_result_value(heap, ErrorSet::Channel, r)
}

fn try_host_try_recv(heap: &mut Heap, rx: Value) -> Result<Value, ThreadErrorTag> {
    let Some(Object::Receiver(gc)) = heap.find_object_by_addr(rx.bits()) else {
        return Err(ThreadErrorTag::Disconnected);
    };
    let inner = &gc.as_ref().inner;
    let mut q = inner.queue.lock().unwrap();
    if let Some(pv) = q.pop_front() {
        return portable_to_value(heap, pv);
    }
    if inner.is_closed() {
        Err(ThreadErrorTag::Disconnected)
    } else {
        Err(ThreadErrorTag::WouldBlock)
    }
}

pub fn host_close(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_close(heap, args[0]);
    as_result_unit(heap, ErrorSet::Channel, r)
}

fn try_host_close(heap: &mut Heap, tx: Value) -> Result<(), ThreadErrorTag> {
    let Some(Object::Sender(gc)) = heap.find_object_by_addr(tx.bits()) else {
        return Err(ThreadErrorTag::Disconnected);
    };
    gc.as_ref().inner.close();
    Ok(())
}

pub fn host_mutex(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_mutex(heap, args[0], false);
    as_result_value(heap, ErrorSet::Lock, r)
}

/// `mutex` of a number, as [`host_send_word`].
pub fn host_mutex_word(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_mutex(heap, args[0], true);
    as_result_value(heap, ErrorSet::Lock, r)
}

fn try_host_mutex(heap: &mut Heap, initial: Value, word: bool) -> Result<Value, ThreadErrorTag> {
    let pv = portable_of(heap, initial, word)?;
    let inner = Arc::new(MutexInner::new(pv));
    let (obj, _) = heap.alloc(ObjThreadMutex::new(inner), Object::Mutex);
    Ok(Value::from(obj.addr()))
}

/// A lock callback's entry and `use (…)` captures. It runs on the calling
/// thread, so its captures stay in the same heap (#1979).
fn lock_callback(heap: &Heap, v: Value) -> Result<(u32, Vec<Value>), ThreadErrorTag> {
    let Some(Object::Fn(gc)) = heap.find_object_by_addr(v.bits()) else {
        return Err(ThreadErrorTag::NotSendable);
    };
    let f = gc.as_ref();
    if !is_fixed_callback(f) {
        return Err(ThreadErrorTag::NotSendable);
    }
    Ok((f.entry, f.captures.clone()))
}

/// A callback frame's arguments: its captures, then the locked value.
fn callback_args(mut captures: Vec<Value>, value: Value) -> Vec<Value> {
    captures.push(value);
    captures
}

pub fn host_with_lock(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_with_lock(heap, args[0], args[1]);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_value(heap, ErrorSet::Lock, r)
}

fn try_host_with_lock(
    heap: &mut Heap,
    mtx: Value,
    callback: Value,
) -> Result<Value, ThreadErrorTag> {
    let (entry, captures) = lock_callback(heap, callback)?;
    let Some(Object::Mutex(gc)) = heap.find_object_by_addr(mtx.bits()) else {
        return Err(ThreadErrorTag::Other);
    };
    let inner = Arc::clone(&gc.as_ref().inner);
    if !inner.lock_or_park_task() {
        // The task runs `with_lock` again after an unlock.
        return Err(ThreadErrorTag::WouldBlock);
    }
    let _unlock = RawUnlock(&inner);
    let t_val = portable_to_arg(heap, unsafe { (*inner.value()).clone() })?;
    let ret = host_call_function(entry, &callback_args(captures, t_val))?;
    let (new_t, out_r) = parse_lock_callback_result(heap, ret)?;
    unsafe { *inner.value() = value_to_portable(heap, new_t)? };
    Ok(out_r)
}

fn parse_lock_callback_result(heap: &Heap, ret: Value) -> Result<(Value, Value), ThreadErrorTag> {
    let Some(gc) = heap
        .find_object_by_addr(ret.bits())
        .and_then(Object::as_tuple)
    else {
        return Err(ThreadErrorTag::Other);
    };
    let elems = &gc.as_ref().elements();
    if elems.len() != 2 {
        return Err(ThreadErrorTag::Other);
    }
    Ok((elems[0], elems[1]))
}

pub fn host_lock(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_lock(heap, args[0]);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_unit(heap, ErrorSet::Lock, r)
}

fn try_host_lock(heap: &mut Heap, mtx: Value) -> Result<(), ThreadErrorTag> {
    let Some(Object::Mutex(gc)) = heap.find_object_by_addr(mtx.bits()) else {
        return Err(ThreadErrorTag::Other);
    };
    let inner = Arc::clone(&gc.as_ref().inner);
    let addr = Arc::as_ptr(&inner) as u64;
    HELD_MUTEX.with(|h| {
        if h.borrow().is_some() {
            return Err(ThreadErrorTag::AlreadyHeld);
        }
        if !inner.lock_or_park_task() {
            // The task runs `lock` again after an unlock.
            return Err(ThreadErrorTag::WouldBlock);
        }
        *h.borrow_mut() = Some((addr, Arc::clone(&inner)));
        Ok(())
    })
}

pub fn host_unlock(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_unlock(heap, args[0]);
    as_result_unit(heap, ErrorSet::Lock, r)
}

fn try_host_unlock(heap: &mut Heap, mtx: Value) -> Result<(), ThreadErrorTag> {
    let Some(Object::Mutex(gc)) = heap.find_object_by_addr(mtx.bits()) else {
        return Err(ThreadErrorTag::Other);
    };
    let addr = Arc::as_ptr(&gc.as_ref().inner) as u64;
    HELD_MUTEX.with(|h| {
        let mut slot = h.borrow_mut();
        match slot.take() {
            Some((held_addr, inner)) if held_addr == addr => {
                unsafe { inner.unlock() };
                Ok(())
            }
            Some((held_addr, inner)) => {
                *slot = Some((held_addr, inner));
                Err(ThreadErrorTag::NotHeld)
            }
            None => Err(ThreadErrorTag::NotHeld),
        }
    })
}

pub fn host_try_lock(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_try_lock(heap, args[0]);
    as_result_unit(heap, ErrorSet::Lock, r)
}

fn try_host_try_lock(heap: &mut Heap, mtx: Value) -> Result<(), ThreadErrorTag> {
    let Some(Object::Mutex(gc)) = heap.find_object_by_addr(mtx.bits()) else {
        return Err(ThreadErrorTag::Other);
    };
    let inner = Arc::clone(&gc.as_ref().inner);
    let addr = Arc::as_ptr(&inner) as u64;
    if !inner.try_lock() {
        return Err(ThreadErrorTag::WouldBlock);
    }
    HELD_MUTEX.with(|h| {
        if h.borrow().is_some() {
            unsafe { inner.unlock() };
            return Err(ThreadErrorTag::AlreadyHeld);
        }
        *h.borrow_mut() = Some((addr, inner));
        Ok(())
    })
}

pub fn host_rwlock(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_rwlock(heap, args[0], false);
    as_result_value(heap, ErrorSet::Lock, r)
}

/// `rwlock` of a number, as [`host_send_word`].
pub fn host_rwlock_word(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_rwlock(heap, args[0], true);
    as_result_value(heap, ErrorSet::Lock, r)
}

fn try_host_rwlock(heap: &mut Heap, initial: Value, word: bool) -> Result<Value, ThreadErrorTag> {
    let pv = portable_of(heap, initial, word)?;
    let inner = Arc::new(RwLockInner::new(pv));
    let (obj, _) = heap.alloc(ObjRwLock { inner }, Object::RwLock);
    Ok(Value::from(obj.addr()))
}

pub fn host_with_read(heap: &mut Heap, args: &[Value]) -> Value {
    let r = try_host_with_read(heap, args[0], args[1]);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_value(heap, ErrorSet::Lock, r)
}

/// `RwLock` `lock`'s inner cell, or `Other` for any other handle.
fn rwlock_inner(heap: &Heap, lock: Value) -> Result<Arc<RwLockInner>, ThreadErrorTag> {
    let Some(Object::RwLock(gc)) = heap.find_object_by_addr(lock.bits()) else {
        return Err(ThreadErrorTag::Other);
    };
    Ok(Arc::clone(&gc.as_ref().inner))
}

/// Run a lock callback on a copy of the value under a shared hold, taken
/// parking (`try_only` false) or not at all; the hold ends before the
/// callback runs.
fn read_with(
    heap: &mut Heap,
    lock: Value,
    callback: Value,
    try_only: bool,
) -> Result<Value, ThreadErrorTag> {
    let (entry, captures) = lock_callback(heap, callback)?;
    let inner = rwlock_inner(heap, lock)?;
    let locked = if try_only {
        inner.try_lock(false)
    } else {
        inner.lock_or_park_task(false)
    };
    if !locked {
        // Parked: the task runs it again after a release.
        return Err(ThreadErrorTag::WouldBlock);
    }
    let value = {
        let _unlock = RwUnlock(&inner, false);
        unsafe { (*inner.value()).clone() }
    };
    let t_val = portable_to_arg(heap, value)?;
    host_call_function(entry, &callback_args(captures, t_val))
}

/// Run a `(T) -> (T, R)` lock callback under an exclusive hold, taken
/// parking (`try_only` false) or not at all, and store its new value.
fn write_with(
    heap: &mut Heap,
    lock: Value,
    callback: Value,
    try_only: bool,
) -> Result<Value, ThreadErrorTag> {
    let (entry, captures) = lock_callback(heap, callback)?;
    let inner = rwlock_inner(heap, lock)?;
    let locked = if try_only {
        inner.try_lock(true)
    } else {
        inner.lock_or_park_task(true)
    };
    if !locked {
        return Err(ThreadErrorTag::WouldBlock);
    }
    let _unlock = RwUnlock(&inner, true);
    let t_val = portable_to_arg(heap, unsafe { (*inner.value()).clone() })?;
    let ret = host_call_function(entry, &callback_args(captures, t_val))?;
    let (new_t, out_r) = parse_lock_callback_result(heap, ret)?;
    unsafe { *inner.value() = value_to_portable(heap, new_t)? };
    Ok(out_r)
}

fn try_host_with_read(
    heap: &mut Heap,
    lock: Value,
    callback: Value,
) -> Result<Value, ThreadErrorTag> {
    read_with(heap, lock, callback, false)
}

pub fn host_with_write(heap: &mut Heap, args: &[Value]) -> Value {
    let r = write_with(heap, args[0], args[1], false);
    if crate::task::thread_parked() {
        return Value::default();
    }
    as_result_value(heap, ErrorSet::Lock, r)
}

pub fn host_try_read(heap: &mut Heap, args: &[Value]) -> Value {
    let r = read_with(heap, args[0], args[1], true);
    as_result_value(heap, ErrorSet::Lock, r)
}

pub fn host_try_write(heap: &mut Heap, args: &[Value]) -> Value {
    let r = write_with(heap, args[0], args[1], true);
    as_result_value(heap, ErrorSet::Lock, r)
}

// Lock primitives the Coil `with_lock` family builds on (`prelude::thread`).
// A hold taken here outlives the native: the Coil caller releases it, in a
// `defer` right after the acquire, so a panic or a cancel releases it too.
// Acquires park the running task as `lock` does and run again from the
// start after the wake; they never block a thread a scope's tasks share.

/// `Mutex` `m`'s inner cell.
pub(crate) fn mutex_inner(heap: &Heap, m: Value) -> Option<Arc<MutexInner>> {
    match heap.find_object_by_addr(m.bits()) {
        Some(Object::Mutex(gc)) => Some(Arc::clone(&gc.as_ref().inner)),
        _ => None,
    }
}

/// `lock_acquire(m)`: lock `m`, parking the task while another holds it.
pub fn host_lock_acquire(heap: &mut Heap, args: &[Value]) -> Value {
    if let Some(inner) = mutex_inner(heap, args[0]) {
        // False: parked, and run again after an unlock.
        let _ = inner.lock_or_park_task();
    }
    Value::from(0i64)
}

/// `lock_release(m)`: unlock `m` (a no-op when it is not locked).
pub fn host_lock_release(heap: &mut Heap, args: &[Value]) -> Value {
    if let Some(inner) = mutex_inner(heap, args[0])
        && inner.lock.is_locked()
    {
        unsafe { inner.unlock() };
    }
    Value::from(0i64)
}

/// `lock_load(m) -> Result<T, LockError>`: a copy of the value `m` guards.
/// The caller holds `m`.
pub fn host_lock_load(heap: &mut Heap, args: &[Value]) -> Value {
    let r = match mutex_inner(heap, args[0]) {
        Some(inner) => portable_to_value(heap, unsafe { (*inner.value()).clone() }),
        None => Err(ThreadErrorTag::Other),
    };
    as_result_value(heap, ErrorSet::Lock, r)
}

/// `lock_store(m, v) -> Result<(), LockError>`: make `v` the value `m`
/// guards. The caller holds `m`.
pub fn host_lock_store(heap: &mut Heap, args: &[Value]) -> Value {
    lock_store(heap, args, false)
}

/// `lock_store` of a number, as [`host_send_word`].
pub fn host_lock_store_word(heap: &mut Heap, args: &[Value]) -> Value {
    lock_store(heap, args, true)
}

fn lock_store(heap: &mut Heap, args: &[Value], word: bool) -> Value {
    let r = match mutex_inner(heap, args[0]) {
        Some(inner) => portable_of(heap, args[1], word).map(|pv| unsafe { *inner.value() = pv }),
        None => Err(ThreadErrorTag::Other),
    };
    as_result_unit(heap, ErrorSet::Lock, r)
}

fn rw_acquire(heap: &mut Heap, lock: Value, write: bool) -> Value {
    if let Ok(inner) = rwlock_inner(heap, lock) {
        // False: parked, and run again after a release.
        let _ = inner.lock_or_park_task(write);
    }
    Value::from(0i64)
}

fn rw_try(heap: &mut Heap, lock: Value, write: bool) -> Value {
    Value::from(rwlock_inner(heap, lock).is_ok_and(|inner| inner.try_lock(write)))
}

fn rw_release(heap: &mut Heap, lock: Value, write: bool) -> Value {
    if let Ok(inner) = rwlock_inner(heap, lock) {
        // A writer waiting for the readers to leave already sets the
        // exclusive bit, so a reader's release must not read it as a write
        // hold: the read hold would never end, and the writer would wait
        // for it forever (#2861).
        let held = if write {
            inner.lock.is_locked_exclusive()
        } else {
            inner.lock.is_locked()
        };
        if held {
            unsafe { inner.unlock(write) };
        }
    }
    Value::from(0i64)
}

/// `rw_acquire_read(l)`: a shared hold, parking while a writer holds `l`.
pub fn host_rw_acquire_read(heap: &mut Heap, args: &[Value]) -> Value {
    rw_acquire(heap, args[0], false)
}

/// `rw_acquire_write(l)`: the exclusive hold, parking while any holds `l`.
pub fn host_rw_acquire_write(heap: &mut Heap, args: &[Value]) -> Value {
    rw_acquire(heap, args[0], true)
}

/// `rw_try_read(l) -> bool`: a shared hold if one is free now.
pub fn host_rw_try_read(heap: &mut Heap, args: &[Value]) -> Value {
    rw_try(heap, args[0], false)
}

/// `rw_try_write(l) -> bool`: the exclusive hold if it is free now.
pub fn host_rw_try_write(heap: &mut Heap, args: &[Value]) -> Value {
    rw_try(heap, args[0], true)
}

/// `rw_release_read(l)`: end a shared hold.
pub fn host_rw_release_read(heap: &mut Heap, args: &[Value]) -> Value {
    rw_release(heap, args[0], false)
}

/// `rw_release_write(l)`: end the exclusive hold.
pub fn host_rw_release_write(heap: &mut Heap, args: &[Value]) -> Value {
    rw_release(heap, args[0], true)
}

/// `rw_load(l) -> Result<T, LockError>`: a copy of `l`'s value. The caller
/// holds `l`.
pub fn host_rw_load(heap: &mut Heap, args: &[Value]) -> Value {
    let r = rwlock_inner(heap, args[0])
        .and_then(|inner| portable_to_value(heap, unsafe { (*inner.value()).clone() }));
    as_result_value(heap, ErrorSet::Lock, r)
}

/// `rw_store(l, v) -> Result<(), LockError>`: make `v` `l`'s value. The
/// caller holds `l` exclusive.
pub fn host_rw_store(heap: &mut Heap, args: &[Value]) -> Value {
    rw_store(heap, args, false)
}

/// `rw_store` of a number, as [`host_send_word`].
pub fn host_rw_store_word(heap: &mut Heap, args: &[Value]) -> Value {
    rw_store(heap, args, true)
}

fn rw_store(heap: &mut Heap, args: &[Value], word: bool) -> Value {
    let r = rwlock_inner(heap, args[0]).and_then(|inner| {
        portable_of(heap, args[1], word).map(|pv| unsafe { *inner.value() = pv })
    });
    as_result_unit(heap, ErrorSet::Lock, r)
}

/// HostInvoke wiring for the lock primitives (archive 6.21), last.
pub const LOCK_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    ("lock_acquire", 1, host_lock_acquire),
    ("lock_release", 1, host_lock_release),
    ("lock_load", 1, host_lock_load),
    ("lock_store", 2, host_lock_store),
    ("rw_acquire_read", 1, host_rw_acquire_read),
    ("rw_acquire_write", 1, host_rw_acquire_write),
    ("rw_try_read", 1, host_rw_try_read),
    ("rw_try_write", 1, host_rw_try_write),
    ("rw_release_read", 1, host_rw_release_read),
    ("rw_release_write", 1, host_rw_release_write),
    ("rw_load", 1, host_rw_load),
    ("rw_store", 2, host_rw_store),
];

/// HostInvoke wiring of the number twins of the natives that copy a value
/// for another thread (archive 8.48, #3245): the compiler calls one in
/// place of its generic native when the value is an `int`, `float` or
/// `bool`.
pub const WORD_VALUE_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::THREAD_SEND_WORD_NATIVE, 2, host_send_word),
    (common::THREAD_TRY_SEND_WORD_NATIVE, 2, host_try_send_word),
    (common::THREAD_MUTEX_WORD_NATIVE, 1, host_mutex_word),
    (common::THREAD_RWLOCK_WORD_NATIVE, 1, host_rwlock_word),
    (common::LOCK_STORE_WORD_NATIVE, 2, host_lock_store_word),
    (common::RW_STORE_WORD_NATIVE, 2, host_rw_store_word),
];

// Pipeline registry names (`thread_spawn`, …).
pub use host_channel as thread_channel;
pub use host_close as thread_close;
pub use host_detach as thread_detach;
pub use host_join as thread_join;
pub use host_lock as thread_lock;
pub use host_mutex as thread_mutex;
pub use host_recv as thread_recv;
pub use host_rwlock as thread_rwlock;
pub use host_send as thread_send;
pub use host_spawn as thread_spawn;
pub use host_spawn_shared as thread_spawn_shared;
pub use host_try_lock as thread_try_lock;
pub use host_try_read as thread_try_read;
pub use host_try_recv as thread_try_recv;
pub use host_try_send as thread_try_send;
pub use host_try_write as thread_try_write;
pub use host_unlock as thread_unlock;
pub use host_with_lock as thread_with_lock;
pub use host_with_read as thread_with_read;
pub use host_with_write as thread_with_write;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{Member, ObjFn};
    use std::time::Duration;

    #[test]
    fn fork_arguments_carry_each_alias_until_release_or_unwind() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (s, _) = source.alloc(
            crate::memory::ObjString::from("read by chunks"),
            Object::String,
        );
        let value = Value::from(s.addr());
        source.rc_retain(value);
        let read = || SpawnArg::Read(value_to_portable(&source, value).unwrap());
        let args = [read(), read(), read(), read(), read()];
        let full = (0..common::MAX_THREAD_SPAWN_ARGS).map(|_| read()).collect();
        source.rc_drop(value);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let full = WorkerArgs::decode(&mut heap, full, true).unwrap();
            assert!(full.carried.iter().all(Option::is_some));
            let object = heap.rc_object(full.values()[0]).unwrap();
            assert_eq!(
                object.rc_count(),
                (common::MAX_THREAD_SPAWN_ARGS + args.len()) as u32
            );
            full.release(&mut heap);
            assert_eq!(object.rc_count(), args.len() as u32);

            let [cancel, unwind, first, second, last] = args;
            let mut partial = WorkerArgs::default();
            partial.push(&mut heap, cancel, true).unwrap();
            assert!(partial.owns(0));
            let string = heap.rc_object(partial.values()[0]).unwrap();
            drop(partial); // cancelled before the remaining arguments arrived
            assert_eq!(string.rc_count(), 4);

            let batch = WorkerArgs::decode(&mut heap, vec![unwind], true).unwrap();
            assert!(batch.owns(0));
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _batch = batch;
                panic!("entry unwound");
            }));
            assert!(unwound.is_err());
            assert_eq!(string.rc_count(), 3);

            // A repeated word still has one transport owner per position.
            let scalar = SpawnArg::Value(PortableValue::Immediate(42));
            let batch = WorkerArgs::decode(&mut heap, vec![scalar, first, second], true).unwrap();
            assert!(!batch.owns(0) && batch.owns(1) && batch.owns(2));
            assert_eq!(batch.values()[1], batch.values()[2]);
            assert_eq!(
                string.rc_count(),
                3,
                "neither alias acquired a duplicate count"
            );
            heap.rc_release_pending();
            assert_eq!(string.rc_count(), 3);
            batch.release(&mut heap);
            assert_eq!(string.rc_count(), 1);

            let batch = WorkerArgs::decode(&mut heap, vec![last], true).unwrap();
            assert!(
                batch.owns(0),
                "the folded Coil plan carried the one eligible argument"
            );
            assert_eq!(string.rc_count(), 1, "no legacy retain");
            heap.rc_release_pending();
            assert_eq!(string.rc_count(), 1, "no legacy deferred release");
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 1);
        assert_eq!(source.drain_remote_frees(), 1);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_strings_keep_distinct_tokens_through_admission_and_rollback() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let objects = ["left", "right"].map(|text| {
            let (o, _) = source.alloc(crate::memory::ObjString::from(text), Object::String);
            source.rc_retain(Value::from(o.addr()));
            o
        });
        let pair = || {
            objects
                .map(|o| SpawnArg::Read(value_to_portable(&source, Value::from(o.addr())).unwrap()))
        };
        let pairs = [pair(), pair(), pair(), pair()];
        for o in objects {
            source.rc_drop(Value::from(o.addr()));
        }
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            let [early, cancel, unwind, success] = pairs;
            // Before destination publication the tokens use ordinary
            // deferred decode. This control is outside the carry subset.
            let batch = WorkerArgs::decode(&mut heap, early.into(), true).unwrap();
            assert!(!batch.owns(0) && !batch.owns(1));
            let left = heap.rc_object(batch.values()[0]).unwrap();
            let right = heap.rc_object(batch.values()[1]).unwrap();
            assert_ne!(left.addr(), right.addr());
            let counts = || [left.rc_count(), right.rc_count()];
            assert_eq!(counts(), [5, 5]);
            batch.release(&mut heap);
            assert_eq!(counts(), [3, 3]);

            heap.publish_for_threads();
            let mut partial = WorkerArgs::default();
            for arg in cancel {
                partial.push(&mut heap, arg, true).unwrap();
            }
            assert!(partial.owns(0) && partial.owns(1));
            drop(partial);
            assert_eq!(counts(), [2, 2]);

            let batch = WorkerArgs::decode(&mut heap, unwind.into(), true).unwrap();
            assert!(batch.owns(0) && batch.owns(1));
            assert_eq!(counts(), [2, 2]);
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _batch = batch;
                panic!("fork unwound");
            }));
            assert!(unwound.is_err());
            assert_eq!(counts(), [1, 1]);

            let batch = WorkerArgs::decode(&mut heap, success.into(), true).unwrap();
            assert!(batch.owns(0) && batch.owns(1));
            assert_eq!(counts(), [1, 1], "no legacy acquire");
            heap.rc_release_pending();
            assert_eq!(counts(), [1, 1], "no deferred transport owners");
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 2);
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_leaf_arrays_carry_each_count_and_retire_once() {
        for data in [
            ObjArray::from_bytes(vec![7, 9, 11]),
            ObjArray::new(vec![
                Value::from(7i64),
                Value::from(9i64),
                Value::from(11i64),
            ])
            .of_kind(common::WORD_SCALAR),
        ] {
            check_fork_leaf(data);
        }
    }

    #[test]
    fn fork_singles_carry_packed_floats_through_unwind_and_last_release() {
        check_fork_leaf(ObjArray::from_singles(vec![7.5, -0.0, 11.25]));
    }

    fn check_fork_leaf(data: ObjArray) {
        let singles = data.is_singles();
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (leaf, _) = source.alloc(data, Object::Array);
        let (words, _) = source.alloc(ObjArray::new(vec![Value::from(999i64)]), Object::Array);
        let shared = Value::from(leaf.addr());
        let plain = Value::from(words.addr());
        source.rc_retain(shared);
        source.rc_retain(plain);
        let read = |v| SpawnArg::Read(value_to_portable(&source, v).unwrap());
        let args = [
            read(shared),
            read(shared),
            read(shared),
            read(plain),
            read(shared),
        ];
        source.rc_drop(shared);
        source.rc_drop(plain);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let [cancel, unwind, first, control, second] = args;
            let mut partial = WorkerArgs::default();
            partial.push(&mut heap, cancel, true).unwrap();
            assert!(partial.owns(0));
            let object = heap.rc_object(partial.values()[0]).unwrap();
            drop(partial);
            assert_eq!(object.rc_count(), 3);
            let entry = WorkerArgs::decode(&mut heap, vec![unwind], true).unwrap();
            assert!(entry.owns(0));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _entry = entry;
                panic!("fork unwound");
            }));
            assert!(result.is_err());
            assert_eq!(object.rc_count(), 2);

            let batch = WorkerArgs::decode(&mut heap, vec![first, control, second], true).unwrap();
            assert!(batch.owns(0) && !batch.owns(1) && batch.owns(2));
            let other = heap.rc_object(batch.values()[1]).unwrap();
            assert_eq!((object.rc_count(), other.rc_count()), (2, 2));
            heap.rc_release_pending();
            assert_eq!((object.rc_count(), other.rc_count()), (2, 1));
            let Object::Array(a) = heap.rc_object(batch.values()[2]).unwrap() else {
                unreachable!()
            };
            if singles {
                let values = a.as_ref().singles().unwrap();
                assert_eq!(
                    [0, 1, 2].map(|i| values[i].to_bits()),
                    [7.5f32, -0.0, 11.25].map(f32::to_bits)
                );
            } else {
                assert_eq!(
                    [0, 1, 2].map(|i| a.as_ref().get(i).unwrap().as_int()),
                    [7, 9, 11]
                );
            }
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 2);
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_string_arrays_pin_repeated_edges_until_source_retirement() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let [s, t] = ["left", "right"].map(|text| {
            let (o, _) = source.alloc(crate::memory::ObjString::from(text), Object::String);
            Value::from(o.addr())
        });
        let [a, b] = [[s, s, t], [t, s, t]].map(|edges| {
            let (o, _) = source.alloc(
                ObjArray::new(edges.into()).of_kind(common::WORD_POINTER),
                Object::Array,
            );
            let v = Value::from(o.addr());
            source.rc_retain(v);
            v
        });
        let pair = |v| [a, v].map(|x| SpawnArg::Read(value_to_portable(&source, x).unwrap()));
        let jobs = [pair(b), pair(a), pair(b)];
        source.rc_drop(a);
        source.rc_drop(b);
        let words = [a, b, s, t].map(|v| v.bits());
        let result = std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let counts = |h: &Heap| words.map(|v| h.rc_object(Value::from(v)).unwrap().rc_count());
            let [cancel, unwind, success] = jobs;
            let mut partial = WorkerArgs::default();
            let [first, second] = cancel;
            partial.push(&mut heap, first, true).unwrap();
            assert!(partial.owns(0));
            drop(partial);
            drop(second);
            assert_eq!(counts(&heap), [3, 1, 3, 3]);

            let batch = WorkerArgs::decode(&mut heap, unwind.into(), true).unwrap();
            assert!(batch.owns(0) && batch.owns(1));
            assert_eq!(counts(&heap), [3, 1, 3, 3]);
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _batch = batch;
                panic!("fork unwound");
            }));
            assert!(unwound.is_err());
            let batch = WorkerArgs::decode(&mut heap, success.into(), true).unwrap();
            assert!(batch.owns(0) && batch.owns(1));
            assert_eq!(counts(&heap), [1, 1, 3, 3]);
            heap.rc_release_pending();
            assert_eq!(counts(&heap), [1, 1, 3, 3]);
            // Return a child independently of both argument tokens.
            let Some(Object::Array(array)) = heap.rc_object(batch.values()[0]) else {
                unreachable!()
            };
            let result = value_to_portable(&heap, array.as_ref().words().unwrap()[0]).unwrap();
            assert_eq!(counts(&heap), [1, 1, 4, 3]);
            batch.release(&mut heap);
            result
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 4);
        assert_eq!(source.drain_remote_frees(), 3);
        assert_eq!(source.drain_remote_frees(), 0);
        let returned = portable_to_value(&mut source, result).unwrap();
        assert_eq!(returned.bits(), s.bits());
        source.rc_retain(returned);
        source.rc_release_pending();
        assert_eq!(source.rc_object(returned).unwrap().rc_count(), 1);
        source.rc_drop(returned);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_strings_from_two_heaps_keep_their_separate_retirement_routes() {
        let mut origin = Heap::default();
        origin.set_memory(common::MemoryStrategy::Counting);
        origin.publish_for_threads();
        let (foreign, _) =
            origin.alloc(crate::memory::ObjString::from("other heap"), Object::String);
        let value = Value::from(foreign.addr());
        origin.rc_retain(value);
        let token = value_to_portable(&origin, value).unwrap();
        origin.rc_drop(value);

        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let (local, _) = source.alloc(crate::memory::ObjString::from("local"), Object::String);
        let mut words = vec![Value::from(local.addr()); 7];
        words.push(portable_to_value(&mut source, token).unwrap());
        let (root, _) = source.alloc(
            ObjArray::new(words).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let v = Value::from(root.addr());
        source.rc_retain(v);
        source.rc_release_pending();
        assert_eq!(foreign.rc_count(), 1);
        let arg = SpawnArg::Read(value_to_portable(&source, v).unwrap());
        source.rc_drop(v);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let batch = WorkerArgs::decode(&mut heap, vec![arg], true).unwrap();
            assert!(!batch.owns(0));
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(origin.drain_remote_frees(), 0);
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(origin.drain_remote_frees(), 1);
        assert_eq!(origin.drain_remote_frees(), 0);
    }

    #[test]
    fn fork_array_with_frozen_strings_retires_only_its_counted_edges() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let literal = crate::frozen::program_string("literal");
        let frozen = Value::from(literal.addr());
        let (s, _) = source.alloc(crate::memory::ObjString::from("dynamic"), Object::String);
        let local = Value::from(s.addr());
        let edges = vec![local, frozen, local, frozen];
        let (a, _) = source.alloc(
            ObjArray::new(edges).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let root = Value::from(a.addr());
        source.rc_retain(root);
        let args = [root, root].map(|v| SpawnArg::Read(value_to_portable(&source, v).unwrap()));
        source.rc_drop(root);
        assert_eq!(s.rc_count(), 2);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let batch = WorkerArgs::decode(&mut heap, args.into(), true).unwrap();
            assert!(batch.owns(0) && batch.owns(1));
            assert_eq!(heap.rc_object(batch.values()[0]).unwrap().rc_count(), 2);
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
        assert_eq!(literal.rc_count(), crate::memory::COUNT_IMMORTAL);
    }

    #[test]
    fn fork_string_admission_rechecks_the_last_slot_each_time() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (s, _) = source.alloc(crate::memory::ObjString::from("shared"), Object::String);
        let first = Value::from(s.addr());
        let (array, _) = source.alloc(
            ObjArray::new(vec![first; 1025]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let v = Value::from(array.addr());
        source.rc_retain(v);
        let check = |source: &Heap, expected| {
            let args = [v, v].map(|arg| SpawnArg::Read(value_to_portable(source, arg).unwrap()));
            std::thread::spawn(move || {
                let mut worker = Heap::default();
                worker.set_memory(common::MemoryStrategy::Counting);
                worker.publish_for_threads();
                let batch = WorkerArgs::decode(&mut worker, args.into(), true).unwrap();
                assert_eq!(
                    worker.carry_read_owner(batch.values()[0].bits(), false),
                    expected
                );
                assert_eq!([batch.owns(0), batch.owns(1)], [expected; 2]);
                batch.release(&mut worker);
            })
            .join()
            .unwrap();
            assert_eq!(array.rc_count(), 1);
        };
        check(&source, true);
        // A joined unique local can be written without a runtime Cow.
        // Its old root mark is still set when the next job arrives.
        let write = |source: &mut Heap, word| {
            let before = source.rc_before(v);
            source.array_at(v.bits()).unwrap().as_mut().set(1024, word);
            source.rc_after(before);
            source.rc_release_pending();
            assert!(array.is_xheap());
        };
        // The frozen arena also contains non-strings. Recheck identity,
        // kind and lifetime at the next handoff even on this marked root.
        write(
            &mut source,
            Value::from(crate::frozen::program_string("literal").addr()),
        );
        check(&source, true);
        write(&mut source, Value::from(crate::frozen::unit_enum(0).addr()));
        check(&source, false);
        write(&mut source, Value::default());
        check(&source, false);
        assert_eq!(s.rc_count(), 1024);
        // A live string on the right heap still needs its own sharing
        // evidence. Publishing that string separately changes admission.
        let (other, _) = source.alloc(crate::memory::ObjString::from("new"), Object::String);
        let next = Value::from(other.addr());
        write(&mut source, next);
        assert!(!other.is_xheap());
        check(&source, false);
        drop(share_root(&source, next).unwrap());
        check(&source, true);
        write(&mut source, first);
        check(&source, true);
        assert_eq!(s.rc_count(), 1025);
        source.rc_drop(v);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_tagged_lanes_keep_their_decode_and_retain_contract() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (child, _) = source.alloc(
            crate::memory::ObjString::from("shared payload"),
            Object::String,
        );
        let [a, b] = [3i64, 7].map(|n| {
            let lanes = vec![
                Value::from(child.addr()),
                Value::from(1u64),
                Value::from(n),
                Value::from(0u64),
            ];
            let (root, _) = source.alloc(ObjArray::from_lanes(lanes, 2, 2), Object::Array);
            let v = Value::from(root.addr());
            source.rc_retain(v);
            v
        });
        let args = [a, b, a].map(|v| SpawnArg::Read(value_to_portable(&source, v).unwrap()));
        source.rc_drop(a);
        source.rc_drop(b);
        assert_eq!(child.rc_count(), 2);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let batch = WorkerArgs::decode(&mut heap, args.into(), true).unwrap();
            assert!(batch.carried.iter().all(Option::is_none));
            let counts = |h: &Heap| {
                batch
                    .values()
                    .iter()
                    .map(|&v| h.rc_object(v).unwrap().rc_count())
                    .collect::<Vec<_>>()
            };
            assert_eq!(counts(&heap), [4, 2, 4]);
            heap.rc_release_pending();
            assert_eq!(counts(&heap), [2, 1, 2]);
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.drain_remote_frees(), 3);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_scalar_leaves_require_current_typed_words_and_keep_alias_counts() {
        for (leaf, eligible) in [
            (
                ObjArray::new(vec![Value::from(707i64)]).of_kind(common::WORD_SCALAR),
                true,
            ),
            (ObjArray::new(vec![Value::from(707i64)]), false),
            (ObjArray::from_bytes(vec![7]), false),
            (
                ObjArray::from_lanes(vec![Value::from(7i64); 2], 2, 0),
                false,
            ),
            (ObjArray::new(vec![]).of_kind(common::WORD_SCALAR), false),
        ] {
            let mut source = Heap::default();
            source.set_memory(common::MemoryStrategy::Counting);
            source.publish_for_threads();
            let live = source.live_object_count();
            let (inner, _) = source.alloc(leaf, Object::Array);
            let edge = Value::from(inner.addr());
            let (outer, _) = source.alloc(
                ObjArray::new(vec![edge; 2]).of_kind(common::WORD_POINTER),
                Object::Array,
            );
            let v = Value::from(outer.addr());
            source.rc_retain(v);
            let args = [v, v].map(|v| SpawnArg::Read(value_to_portable(&source, v).unwrap()));
            source.rc_drop(v);
            let addresses = [outer.addr(), inner.addr()];
            std::thread::spawn(move || {
                let mut heap = Heap::default();
                heap.set_memory(common::MemoryStrategy::Counting);
                heap.publish_for_threads();
                assert_eq!(heap.carry_read_owner(addresses[0], false), eligible);
                let batch = WorkerArgs::decode(&mut heap, args.into(), true).unwrap();
                assert_eq!([batch.owns(0), batch.owns(1)], [eligible; 2]);
                let counts = addresses.map(|a| heap.rc_object(Value::from(a)).unwrap().rc_count());
                assert_eq!(counts, [if eligible { 2 } else { 4 }, 2]);
                batch.release(&mut heap);
            })
            .join()
            .unwrap();
            assert_eq!(source.drain_remote_frees(), 2);
            assert_eq!(source.drain_remote_frees(), 0);
            assert_eq!(source.live_object_count(), live);
        }
    }

    #[test]
    fn fork_arguments_and_statics_require_typed_homogeneous_edges() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (child, _) = source.alloc(
            crate::memory::ObjString::from("owned child"),
            Object::String,
        );
        let pointer = Value::from(child.addr());
        let (inner, _) = source.alloc(
            ObjArray::new(vec![pointer]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let arrays = [
            ObjArray::new(vec![Value::from(3i64)]),
            ObjArray::from_lanes(vec![Value::from(4i64), Value::from(5i64)], 2, 0),
            ObjArray::from_lanes(vec![pointer, Value::from(1u64)], 2, 2),
            ObjArray::new(vec![Value::from(inner.addr())]).of_kind(common::WORD_POINTER),
            // A valid prefix cannot certify a non-string final edge.
            ObjArray::new([&[pointer; 8][..], &[Value::from(inner.addr())]].concat())
                .of_kind(common::WORD_POINTER),
            ObjArray::with_capacity(4),
        ];
        let args = arrays.map(|array| {
            let (o, _) = source.alloc(array, Object::Array);
            let value = Value::from(o.addr());
            source.rc_retain(value);
            let arg = SpawnArg::Read(value_to_portable(&source, value).unwrap());
            source.rc_drop(value);
            arg
        });
        assert_eq!(child.rc_count(), 10);
        std::thread::spawn(move || {
            let mut heap = Heap::default();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let batch = WorkerArgs::decode(&mut heap, args.into(), true).unwrap();
            assert_eq!(batch.carried.iter().flatten().count(), 1);
            for (i, &value) in batch.values().iter().enumerate() {
                // Only the fourth case is a fully typed string array tree.
                assert_eq!(batch.owns(i), i == 3);
                assert_eq!(heap.carry_read_owner(value.bits(), true), i == 3);
                assert_eq!(heap.carry_read_owner(value.bits(), false), i == 3);
                assert_eq!(
                    heap.rc_object(value).unwrap().rc_count(),
                    if i == 3 { 1 } else { 2 }
                );
            }
            batch.release(&mut heap);
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 8);
        assert_eq!(source.drain_remote_frees(), 8);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_static_scalar_products_transfer_once_per_slot() {
        for width in 3..=common::PACKED_KIND_WORDS + 1 {
            check_static_product(width);
        }
    }

    #[test]
    fn read_product_walks_shared_array_levels_without_moving_child_counts() {
        for (depth, wrapped, argument) in [
            (2, true, false),
            (65, true, false),
            (2, false, false),
            (65, false, false),
            (2, false, true),
            (65, false, true),
        ] {
            let mut source = Heap::default();
            source.set_memory(common::MemoryStrategy::Counting);
            source.publish_for_threads();
            let live = source.live_object_count();
            let (leaf, _) = source.alloc(crate::memory::ObjString::from("leaf"), Object::String);
            let mut edge = Value::from(leaf.addr());
            let mut addresses = vec![leaf.addr()];
            // A diamond at every level. Re-expanding aliases would walk
            // exponentially many paths, despite there being only 65 arrays.
            for _ in 0..depth {
                let data = ObjArray::new(vec![edge; 2]).of_kind(common::WORD_POINTER);
                let (node, _) = source.alloc(data, Object::Array);
                addresses.push(node.addr());
                edge = Value::from(node.addr());
            }
            let v = if wrapped {
                let stamp = common::pack_word_kinds([
                    common::WORD_POINTER,
                    common::WORD_SCALAR,
                    common::WORD_POINTER,
                ]);
                let tuple = ObjEnum::tuple(&[edge, Value::from(7i64), edge], stamp);
                let (root, _) = source.alloc(tuple, Object::Enum);
                addresses.push(root.addr());
                Value::from(root.addr())
            } else {
                edge
            };
            source.rc_retain(v);
            let mut args =
                copy_statics_out(&source, &[v.bits(); 3], &[common::WORD_POINTER; 3], true);
            drop(args.pop());
            source.rc_drop(v);
            let addr = v.bits();
            let result = std::thread::spawn(move || {
                let mut rt = crate::runtime::Runtime::new();
                rt.statics = vec![Value::default(); 2];
                let heap = rt.heap.owned_mut();
                heap.set_memory(common::MemoryStrategy::Counting);
                heap.publish_for_threads();
                assert!(heap.carry_read_owner(addr, false));
                assert_eq!(heap.carry_read_owner(addr, true), !wrapped);
                let check = |h: &Heap| {
                    for &addr in &addresses {
                        assert_eq!(h.rc_object(Value::from(addr)).unwrap().rc_count(), 2);
                    }
                };
                if argument {
                    let args = args.into_iter().map(Option::unwrap).collect();
                    let batch = WorkerArgs::decode(heap, args, true).unwrap();
                    assert!(batch.owns(0) && batch.owns(1));
                    check(heap);
                    let result = value_to_portable(heap, Value::from(addresses[0])).unwrap();
                    batch.release(heap);
                    return result;
                }
                for (slot, arg) in rt.statics.iter_mut().zip(args) {
                    install_worker_static(heap, slot, arg.unwrap());
                    check(heap);
                }
                heap.rc_release_pending();
                check(heap);
                let result = value_to_portable(heap, Value::from(addresses[0])).unwrap();
                rt.reset_isolate();
                result
            })
            .join()
            .unwrap();
            assert_eq!(source.drain_remote_frees(), depth + usize::from(wrapped));
            assert_eq!(source.live_object_count(), live + 1);
            assert_eq!(leaf.rc_count(), 1);
            drop(result);
            source.drain_remote_frees();
            assert_eq!(source.live_object_count(), live);
        }
    }

    #[test]
    fn read_product_rechecks_inner_edges_and_declines_cycles() {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let (s, _) = source.alloc(crate::memory::ObjString::from("live"), Object::String);
        let text = Value::from(s.addr());
        let (inner, _) = source.alloc(ObjArray::new(vec![text; 2]), Object::Array);
        let item = Value::from(inner.addr());
        let (outer, _) = source.alloc(
            ObjArray::new(vec![item; 2]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let stamp = common::pack_word_kinds([
            common::WORD_POINTER,
            common::WORD_SCALAR,
            common::WORD_POINTER,
        ]);
        let tuple = ObjEnum::tuple(&[text, Value::from(3i64), Value::from(outer.addr())], stamp);
        let (root, _) = source.alloc(tuple, Object::Enum);
        let v = Value::from(root.addr());
        source.rc_retain(v);
        let check = |source: &Heap, want| {
            let direct = outer.addr();
            let args = copy_statics_out(
                source,
                &[v.bits(), direct],
                &[common::WORD_POINTER; 2],
                true,
            );
            let addr = v.bits();
            std::thread::spawn(move || {
                let mut worker = Heap::default();
                worker.set_memory(common::MemoryStrategy::Counting);
                worker.publish_for_threads();
                assert!(matches!(args[0], Some(SpawnArg::Read(_))));
                assert!(matches!(args[1], Some(SpawnArg::Read(_))));
                assert_eq!(worker.carry_read_owner(addr, false), want);
                assert_eq!(worker.carry_read_owner(direct, false), want);
                assert_eq!(worker.carry_read_owner(direct, true), want);
                drop(args);
            })
            .join()
            .unwrap();
        };
        // Valid string addresses alone do not supply a missing stamp.
        check(&source, false);
        source
            .array_at(item.bits())
            .unwrap()
            .as_mut()
            .set_elem_kind(common::WORD_POINTER);
        check(&source, true);
        inner.set_pinned(true);
        check(&source, false);
        inner.set_pinned(false);
        let write = |h: &mut Heap, value| {
            let before = h.rc_before(item);
            h.array_at(item.bits()).unwrap().as_mut().set(1, value);
            h.rc_after(before);
            h.rc_release_pending();
        };
        write(&mut source, Value::from(outer.addr()));
        check(&source, false);
        write(&mut source, text);
        check(&source, true);
        source.rc_drop(v);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn fork_product_keeps_nested_string_vector_owners_until_last_release() {
        for width in [3, 5, common::PACKED_KIND_WORDS] {
            let mut source = Heap::default();
            source.set_memory(common::MemoryStrategy::Counting);
            source.publish_for_threads();
            let live = source.live_object_count();
            let (s, _) = source.alloc(crate::memory::ObjString::from("alias"), Object::String);
            let text = Value::from(s.addr());
            let data = ObjArray::new(vec![text; 17]).of_kind(common::WORD_POINTER);
            let (a, _) = source.alloc(data, Object::Array);
            let mut values = vec![Value::from(7i64); width];
            let mut kinds = vec![common::WORD_SCALAR; width];
            for i in [0, width - 1] {
                values[i] = Value::from(a.addr());
                kinds[i] = common::WORD_POINTER;
            }
            let tuple = ObjEnum::tuple(&values, common::pack_word_kinds(kinds));
            let (root, _) = source.alloc(tuple, Object::Enum);
            let v = Value::from(root.addr());
            source.rc_retain(v);
            let writable = copy_statics_out(&source, &[v.bits()], &[common::WORD_POINTER], false);
            assert!(matches!(&writable[0], Some(SpawnArg::Value(_))));
            drop(writable);
            let mut args =
                copy_statics_out(&source, &[v.bits(); 3], &[common::WORD_POINTER; 3], true);
            drop(args.pop());
            source.rc_drop(v);
            let words = [root.addr(), a.addr(), s.addr()];
            let returned = std::thread::spawn(move || {
                let mut rt = crate::runtime::Runtime::new();
                rt.statics = vec![Value::default(); 2];
                let heap = rt.heap.owned_mut();
                heap.set_memory(common::MemoryStrategy::Counting);
                heap.publish_for_threads();
                let counts =
                    |h: &Heap| words.map(|w| h.rc_object(Value::from(w)).unwrap().rc_count());
                for (slot, arg) in rt.statics.iter_mut().zip(args) {
                    install_worker_static(heap, slot, arg.unwrap());
                    assert_eq!(slot.bits(), words[0]);
                    assert_eq!(counts(heap), [2, 2, 17]);
                }
                assert!(!heap.carry_read_owner(words[0], true));
                heap.rc_release_pending();
                assert_eq!(counts(heap), [2, 2, 17]);
                let returned = value_to_portable(heap, Value::from(words[2])).unwrap();
                rt.reset_isolate();
                returned
            })
            .join()
            .unwrap();
            assert_eq!(source.drain_remote_frees(), 2);
            assert_eq!(source.live_object_count(), live + 1);
            assert_eq!(s.rc_count(), 1);
            drop(returned);
            source.drain_remote_frees();
            assert_eq!(source.live_object_count(), live);
        }
    }

    #[test]
    fn read_static_products_keep_repeated_string_edges_until_source_retirement() {
        for width in [3, 5, common::PACKED_KIND_WORDS] {
            let mut source = Heap::default();
            source.set_memory(common::MemoryStrategy::Counting);
            source.publish_for_threads();
            let live = source.live_object_count();
            let (child, _) = source.alloc(crate::memory::ObjString::from("alias"), Object::String);
            let string = Value::from(child.addr());
            let (nested, _) = source.alloc(ObjArray::from_bytes(vec![1]), Object::Array);
            let mut values = vec![Value::from(7i64); width];
            let mut kinds = vec![common::WORD_SCALAR; width];
            values[0] = string;
            values[width - 1] = string;
            kinds[0] = common::WORD_POINTER;
            kinds[width - 1] = common::WORD_POINTER;
            let stamp = common::pack_word_kinds(kinds);
            let (pair, _) = source.alloc(ObjEnum::tuple(&values, stamp), Object::Enum);
            // Same stamp, but the final edge is not a string.
            values[width - 1] = Value::from(nested.addr());
            let (other, _) = source.alloc(ObjEnum::tuple(&values, stamp), Object::Enum);
            let v = Value::from(pair.addr());
            let w = Value::from(other.addr());
            source.rc_retain(v);
            source.rc_retain(w);
            let words = [v.bits(), v.bits(), w.bits(), v.bits()];
            let kinds = [common::WORD_POINTER; 4];
            let copies = copy_statics_out(&source, &words, &kinds, false);
            assert!(copies.iter().all(|c| matches!(c, Some(SpawnArg::Value(_)))));
            drop(copies);
            let mut args = copy_statics_out(&source, &words, &kinds, true);
            drop(args.pop());
            source.rc_drop(v);
            source.rc_drop(w);
            let expected = [v.bits(), w.bits(), string.bits()];
            let result = std::thread::spawn(move || {
                let [v, w, string] = expected.map(Value::from);
                let mut rt = crate::runtime::Runtime::new();
                rt.statics = vec![Value::default(); 3];
                let heap = rt.heap.owned_mut();
                heap.set_memory(common::MemoryStrategy::Counting);
                heap.publish_for_threads();
                for (slot, arg) in rt.statics.iter_mut().zip(args) {
                    install_worker_static(heap, slot, arg.unwrap());
                }
                let counts = |h: &Heap| [v, w, string].map(|x| h.rc_object(x).unwrap().rc_count());
                assert_eq!(rt.statics, [v, v, w]);
                assert!(!heap.carry_read_owner(v.bits(), true));
                assert_eq!(counts(heap), [2, 2, 3]);
                heap.rc_release_pending();
                assert_eq!(counts(heap), [2, 1, 3]);
                let returned = value_to_portable(heap, string).unwrap();
                rt.reset_isolate();
                returned
            })
            .join()
            .unwrap();
            assert_eq!(source.drain_remote_frees(), 3);
            assert_eq!(child.rc_count(), 1);
            drop(result);
            source.drain_remote_frees();
            assert_eq!(source.live_object_count(), live);
        }
    }

    fn check_static_product(width: usize) {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let values: Vec<_> = (7..7 + width as i64).map(Value::from).collect();
        let kinds = common::pack_word_kinds(vec![common::WORD_SCALAR; width]);
        let partial = common::pack_word_kinds(vec![common::WORD_SCALAR; width - 1]);
        let (product, _) = source.alloc(ObjEnum::tuple(&values, kinds), Object::Enum);
        let (unknown, _) = source.alloc(ObjEnum::tuple(&values, partial), Object::Enum);
        let (variant, _) = source.alloc(
            ObjEnum::new(1, EnumPayload::from_slice(&values).with_kinds(kinds)),
            Object::Enum,
        );
        for o in [product, unknown, variant] {
            source.rc_retain(Value::from(o.addr()));
        }
        let words = [
            product.addr(),
            product.addr(),
            unknown.addr(),
            variant.addr(),
            product.addr(),
        ];
        let mut args = copy_statics_out(&source, &words, &[common::WORD_POINTER; 5], true);
        drop(args.pop());
        assert_eq!(product.rc_count(), 3);
        for o in [product, unknown, variant] {
            source.rc_drop(Value::from(o.addr()));
        }
        std::thread::spawn(move || {
            let mut rt = crate::runtime::Runtime::new();
            rt.statics = vec![Value::default(); 4];
            let heap = rt.heap.owned_mut();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            for (slot, arg) in rt.statics.iter_mut().zip(args) {
                install_worker_static(heap, slot, arg.unwrap());
            }
            let objects = std::array::from_fn::<_, 4, _>(|i| {
                assert_eq!(rt.statics[i].bits(), words[i]);
                heap.rc_object(rt.statics[i]).unwrap()
            });
            // The two aliases transfer their transport counts only when
            // all slots have evidence. A missing final kind, an untracked
            // suffix or a variant must keep its deferred transport drop.
            let expected = if width <= common::PACKED_KIND_WORDS {
                2
            } else {
                4
            };
            assert_eq!(
                objects.map(|o| o.rc_count()),
                [expected, expected, 2, 2],
                "width {width}"
            );
            heap.rc_release_pending();
            assert_eq!(objects.map(|o| o.rc_count()), [2, 2, 1, 1]);
            let Object::Enum(gc) = objects[0] else {
                unreachable!()
            };
            assert_eq!(gc.as_ref().elements().len(), width);
            for (i, value) in gc.as_ref().elements().iter().enumerate() {
                assert_eq!(*value, Value::from(7 + i as i64));
            }
            rt.reset_isolate();
        })
        .join()
        .unwrap();
        assert_eq!(source.drain_remote_frees(), 3);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn worker_statics_carry_each_read_string_and_retire_on_the_source_heap() {
        check_static_alias(None);
    }

    #[test]
    fn worker_statics_carry_the_vector_but_leave_each_string_edge_in_place() {
        for repeats in [2, 7, 8, 4096] {
            check_read_vector(repeats);
        }
    }

    fn check_read_vector(repeats: usize) {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let [s, t] = ["first", "last"].map(|text| {
            let (o, _) = source.alloc(crate::memory::ObjString::from(text), Object::String);
            Value::from(o.addr())
        });
        let mut edges = vec![s; repeats];
        edges.push(t);
        let data = ObjArray::new(edges).of_kind(common::WORD_POINTER);
        let (array, _) = source.alloc(data, Object::Array);
        let v = Value::from(array.addr());
        source.rc_retain(v);
        // An ordinary spawn copies this static. Only a read-only fork can carry it.
        let copied = copy_statics_out(&source, &[v.bits()], &[common::WORD_POINTER], false);
        assert!(matches!(&copied[0], Some(SpawnArg::Value(_))));
        drop(copied);
        let mut args = copy_statics_out(&source, &[v.bits(); 3], &[common::WORD_POINTER; 3], true);
        drop(args.pop()); // cancelled before installation
        source.rc_drop(v);
        let words = [v, s, t].map(|x| x.bits());
        let returned = std::thread::spawn(move || {
            let mut rt = crate::runtime::Runtime::new();
            rt.statics = vec![Value::default(); 2];
            let heap = rt.heap.owned_mut();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            let aliases = repeats as u32;
            let counts = |h: &Heap| words.map(|x| h.rc_object(Value::from(x)).unwrap().rc_count());
            for (slot, arg) in rt.statics.iter_mut().zip(args) {
                install_worker_static(heap, slot, arg.unwrap());
                assert_eq!(counts(heap), [2, aliases, 1]);
            }
            assert_eq!(rt.statics[0], rt.statics[1]);
            heap.rc_release_pending();
            assert_eq!(counts(heap), [2, aliases, 1]);
            let Some(Object::Array(a)) = heap.rc_object(rt.statics[0]) else {
                unreachable!()
            };
            let result = value_to_portable(heap, a.as_ref().words().unwrap()[1]).unwrap();
            assert_eq!(counts(heap), [2, aliases + 1, 1]);
            rt.reset_isolate();
            result
        })
        .join()
        .unwrap();
        // Only the returned string outlives the array and its repeated edges.
        assert_eq!(source.live_object_count(), live + 3);
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.rc_object(s).unwrap().rc_count(), 1);
        drop(returned);
        source.drain_remote_frees();
        assert_eq!(source.live_object_count(), live);
    }

    #[test]
    fn worker_statics_carry_scalar_buffers_until_the_last_alias_leaves() {
        for data in [
            ObjArray::from_bytes(vec![7, 9, 11]),
            ObjArray::from_singles(vec![7.5, -0.0, 11.25]),
            ObjArray::new(vec![Value::from(300i64), Value::from(301i64)])
                .of_kind(common::WORD_SCALAR),
        ] {
            check_static_alias(Some(data));
        }
    }

    fn check_static_alias(data: Option<ObjArray>) {
        let mut source = Heap::default();
        source.set_memory(common::MemoryStrategy::Counting);
        source.publish_for_threads();
        let live = source.live_object_count();
        let s = match data {
            Some(a) => source.alloc(a, Object::Array).0,
            None => {
                source
                    .alloc(
                        crate::memory::ObjString::from("shared static"),
                        Object::String,
                    )
                    .0
            }
        };
        let (a, _) = source.alloc(ObjArray::new(vec![Value::from(42i64)]), Object::Array);
        source.rc_retain(Value::from(s.addr()));
        source.rc_retain(Value::from(a.addr()));
        let words = [s.addr(), s.addr(), a.addr(), s.addr()];
        let mut args = copy_statics_out(&source, &words, &[common::WORD_POINTER; 4], true);
        drop(args.pop()); // discarded before execution
        assert_eq!(s.rc_count(), 3);
        source.rc_drop(Value::from(s.addr()));
        source.rc_drop(Value::from(a.addr()));
        std::thread::spawn(move || {
            let mut rt = crate::runtime::Runtime::new();
            rt.statics = vec![Value::default(); 3];
            let heap = rt.heap.owned_mut();
            heap.set_memory(common::MemoryStrategy::Counting);
            heap.publish_for_threads();
            for (slot, arg) in rt.statics.iter_mut().zip(args) {
                install_worker_static(heap, slot, arg.unwrap());
            }
            assert_eq!(rt.statics[0].bits(), words[0]);
            assert_eq!(rt.statics[1], rt.statics[0]);
            assert_eq!(heap.rc_object(rt.statics[0]).unwrap().rc_count(), 2);
            // The untyped array still has a deferred transport owner.
            let array = heap.rc_object(rt.statics[2]).unwrap();
            assert_eq!(array.rc_count(), 2);
            heap.rc_release_pending();
            assert_eq!(array.rc_count(), 1);
            assert_eq!(heap.rc_object(rt.statics[0]).unwrap().rc_count(), 2);
            rt.reset_isolate();
        })
        .join()
        .unwrap();
        assert_eq!(source.live_object_count(), live + 2);
        assert_eq!(source.drain_remote_frees(), 2);
        assert_eq!(source.drain_remote_frees(), 0);
        assert_eq!(source.live_object_count(), live);
    }

    /// A thread the program spawns has no cancel; a speculative job's
    /// cancel reaches the jobs it spawned, the ones it spawns after, and
    /// the stack limits of its calls (#2442).
    #[test]
    fn a_cancel_stops_a_speculative_job_and_its_children_only() {
        let user = Arc::new(JoinState::new());
        user.cancel();
        assert!(
            !user.cancelled(),
            "a thread the program spawns is never cancelled"
        );

        let job = Arc::new(JoinState::new().speculative());
        let child = Arc::new(JoinState::new().speculative());
        let mut early = 7u64;
        let mut late = 9u64;
        let (child_before, child_after);
        {
            let _scope = JobScope::enter(Some(Arc::clone(&job)));
            note_child(&child);
            let early_call = CallGuard::enter(&raw mut early);
            let mut fuel = 0u64;
            assert!(refuel(&raw mut fuel), "a running job gets another slice");
            assert_eq!(fuel, FUEL_SLICE);
            job.cancel();
            assert_eq!(
                early, CANCELLED_STACK_LIMIT,
                "a call in progress is poisoned"
            );
            assert!(!refuel(&raw mut fuel), "a cancelled job gets no more fuel");
            child_before = child.cancelled();
            // Calls and spawns after the cancel start cancelled.
            let late_call = CallGuard::enter(&raw mut late);
            let spawned = Arc::new(JoinState::new().speculative());
            note_child(&spawned);
            child_after = spawned.cancelled();
            drop(late_call);
            drop(early_call);
        }
        assert!(child_before, "a child is cancelled with its parent");
        assert!(child_after, "a child spawned after the cancel is cancelled");
        assert_eq!(
            late, CANCELLED_STACK_LIMIT,
            "a call entered after the cancel is poisoned"
        );
        let mut fuel = 0u64;
        assert!(
            !refuel(&raw mut fuel),
            "outside a job, a zero stops the run"
        );
    }

    /// A thread listed in a blocking read of a pipe leaves it once its
    /// synchronous IO is cancelled, as a `signal` stop does
    /// ([`cancel_blocked_reads`]).
    #[cfg(windows)]
    #[test]
    fn cancelling_a_listed_read_ends_a_blocked_pipe_read() {
        use std::io::Read;
        let (r, _w) = std::io::pipe().expect("a pipe");
        let mut r = std::fs::File::from(std::os::windows::io::OwnedHandle::from(r));
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let me = super::win_read::BlockedRead::list().expect("a thread handle");
            tx.send(()).expect("the test waits");
            let mut buf = [0u8; 8];
            let out = r.read(&mut buf);
            drop(me);
            out
        });
        rx.recv().expect("the reader listed itself");
        let start = std::time::Instant::now();
        while !reader.is_finished() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "the read was not cancelled"
            );
            super::win_read::cancel_listed();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let out = reader.join().expect("the reader");
        // ERROR_OPERATION_ABORTED
        assert_eq!(out.expect_err("a cancelled read").raw_os_error(), Some(995));
        assert!(super::win_read::none_listed());
    }

    #[test]
    fn first_armed_call_leaves_no_stack_pointer_after_return() {
        let mut calls = ThreadCalls::default();
        let mut limit = 42u64;
        calls.enter(&raw mut limit, true);
        calls.leave(&raw mut limit);
        let shared = calls.shared.unwrap();
        assert!(shared.limits.lock().unwrap().is_empty());
    }

    /// A stop poisons a thread's calls in progress once; a thread with
    /// none is stopped at its next call instead.
    #[test]
    fn a_stop_poisons_a_threads_calls_once() {
        let (mut outer, mut inner, mut later) = (7u64, 8u64, 9u64);
        let shared = SharedCalls {
            limits: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
        };
        shared.stop(&[]);
        assert!(
            !shared.stopped.load(Ordering::SeqCst),
            "nothing to stop yet"
        );
        shared.stop(&[StackLimit(&raw mut outer), StackLimit(&raw mut inner)]);
        assert_eq!(
            (outer, inner),
            (CANCELLED_STACK_LIMIT, CANCELLED_STACK_LIMIT)
        );
        shared.stop(&[StackLimit(&raw mut later)]);
        assert_eq!(later, 9, "calls made while unwinding (defers) run");
    }

    /// A failed job cancels what its spawner added after it, and what it
    /// adds until the failed job is joined; not what came before it.
    #[test]
    fn a_failed_job_cancels_the_jobs_spawned_after_it() {
        let out = SpeculativeOut::default();
        let push = |s: &Arc<JoinState>| {
            let _ = s.spawned_in.set(Arc::downgrade(&out));
            out.lock().unwrap().push(Arc::clone(s));
        };
        let [before, failed, after] = [(); 3].map(|()| Arc::new(JoinState::new().speculative()));
        for s in [&before, &failed, &after] {
            push(s);
        }
        failed.cancel_later();
        assert!(!before.cancelled(), "an enclosing fork-join's job runs on");
        assert!(
            after.cancelled(),
            "a later arm of the failed fork-join is cancelled"
        );
        assert!(failed.failed.load(Ordering::SeqCst));
    }

    #[test]
    fn live_thread_registries_are_per_runtime() {
        let r1 = crate::runtime::Runtime::new();
        let r2 = crate::runtime::Runtime::new();
        assert!(
            !std::sync::Arc::ptr_eq(&r1.live_threads, &r2.live_threads),
            "each runtime must own a distinct live-thread registry"
        );
        // Joining an empty registry must not touch another runtime's list.
        let sentinel = Arc::new(JoinState::new());
        register_live_thread(&r2.live_threads, Arc::clone(&sentinel));
        join_undetached_threads(&r1.live_threads);
        assert_eq!(
            r2.live_threads.lock().unwrap().len(),
            1,
            "joining r1 must not drain r2's undetached spawns"
        );
        // Avoid leaving a JoinState that never finishes: mark detached so a
        // later join skips waiting.
        sentinel.detached.store(true, Ordering::SeqCst);
        join_undetached_threads(&r2.live_threads);
    }

    #[test]
    fn join_undetached_drains_threads_registered_during_join() {
        // Mimic nested spawn: while waiting for the first worker, a second
        // JoinState appears on the same registry and must still be joined.
        let registry = new_live_thread_registry();
        let first = Arc::new(JoinState::new());
        let nested = Arc::new(JoinState::new());
        register_live_thread(&registry, Arc::clone(&first));

        let nested_for_first = Arc::clone(&nested);
        let registry_for_first = Arc::clone(&registry);
        let first_handle = {
            let state = Arc::clone(&first);
            thread::spawn(move || {
                // Nested registration while the root join waits on `first`.
                register_live_thread(&registry_for_first, nested_for_first);
                thread::sleep(Duration::from_millis(20));
                state.store_result(Ok(PortableValue::Immediate(1)));
            })
        };
        *first.join_handle.lock().unwrap() = Some(first_handle);

        let nested_handle = {
            let state = Arc::clone(&nested);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(40));
                state.store_result(Ok(PortableValue::Immediate(2)));
            })
        };
        // Attach handle after spawn so join can reap it even if registration
        // races ahead of this assignment.
        thread::sleep(Duration::from_millis(5));
        *nested.join_handle.lock().unwrap() = Some(nested_handle);

        join_undetached_threads(&registry);
        assert!(
            registry.lock().unwrap().is_empty(),
            "nested registration during join must be drained"
        );
        assert!(first.joined.load(Ordering::SeqCst));
        assert!(nested.joined.load(Ordering::SeqCst));
    }

    fn enum_tag(heap: &Heap, v: Value) -> Option<u32> {
        match heap.find_object_by_addr(v.bits()) {
            Some(Object::Enum(gc)) => Some(gc.as_ref().tag),
            _ => None,
        }
    }

    /// The error variant tag of a `Result::Err` from a native.
    fn result_err_tag(heap: &Heap, result: Value) -> u32 {
        let Object::Enum(gc) = heap.find_object_by_addr(result.bits()).unwrap() else {
            panic!("expected Result enum");
        };
        assert_eq!(gc.as_ref().tag, 1, "expected Result::Err");
        let Member::Object(Object::Enum(err)) = &heap.member_of(gc.as_ref().payload[0]) else {
            panic!("expected an error enum payload");
        };
        err.as_ref().tag
    }

    fn channel_pair(heap: &mut Heap) -> (Value, Value) {
        let ok = host_channel(heap, &[]);
        let Object::Enum(gc) = heap.find_object_by_addr(ok.bits()).unwrap() else {
            panic!("expected Result");
        };
        assert_eq!(gc.as_ref().tag, 0);
        let Member::Object(Object::Enum(tup)) = &heap.member_of(gc.as_ref().payload[0]) else {
            panic!("expected (Sender, Receiver) tuple");
        };
        let elems = &tup.as_ref().elements();
        (elems[0], elems[1])
    }

    /// The object a native's `Ok` result holds.
    fn ok_object(heap: &Heap, result: Value) -> Value {
        let Object::Enum(gc) = heap.find_object_by_addr(result.bits()).unwrap() else {
            panic!("expected Result");
        };
        assert_eq!(gc.as_ref().tag, 0, "expected Result::Ok");
        let Member::Object(obj) = &heap.member_of(gc.as_ref().payload[0]) else {
            panic!("expected an object payload");
        };
        Value::from(obj.addr())
    }

    /// An `int` equal to a live object's address: the generic natives take
    /// it for that object, their number twins keep it as the `int` in a
    /// mutex, a rwlock and a channel (#3245).
    #[test]
    fn number_twins_keep_an_int_that_equals_an_object_address() {
        let mut heap = Heap::default();
        let (arr, _) = heap.alloc(ObjArray::from_bytes(vec![1, 2, 3]), Object::Array);
        let n = Value::from(arr.addr());
        assert_ne!(
            value_to_portable(&heap, n).unwrap(),
            PortableValue::Immediate(n.bits())
        );

        let r = host_mutex_word(&mut heap, &[n]);
        let m = ok_object(&heap, r);
        let inner = mutex_inner(&heap, m).unwrap();
        assert_eq!(
            unsafe { (*inner.value()).clone() },
            PortableValue::Immediate(n.bits())
        );
        let _ = host_lock_store_word(&mut heap, &[m, Value::from(7_i64)]);
        assert_eq!(
            unsafe { (*inner.value()).clone() },
            PortableValue::Immediate(7)
        );
        let _ = host_lock_store_word(&mut heap, &[m, n]);
        assert_eq!(
            unsafe { (*inner.value()).clone() },
            PortableValue::Immediate(n.bits())
        );

        let r = host_rwlock_word(&mut heap, &[n]);
        let l = ok_object(&heap, r);
        let inner = rwlock_inner(&heap, l).unwrap();
        assert_eq!(
            unsafe { (*inner.value()).clone() },
            PortableValue::Immediate(n.bits())
        );
        let _ = host_rw_store_word(&mut heap, &[l, Value::from(9_i64)]);
        assert_eq!(
            unsafe { (*inner.value()).clone() },
            PortableValue::Immediate(9)
        );

        let (tx, rx) = channel_pair(&mut heap);
        let _ = host_send_word(&mut heap, &[tx, n]);
        let _ = host_try_send_word(&mut heap, &[tx, n]);
        for _ in 0..2 {
            assert_eq!(try_host_recv(&mut heap, rx).unwrap().bits(), n.bits());
        }
    }

    #[test]
    fn portable_roundtrip_immediate_and_string() {
        let mut heap = Heap::default();
        let imm = value_to_portable(&heap, Value::from(42_i64)).unwrap();
        assert_eq!(imm, PortableValue::Immediate(42));
        let back = portable_to_value(&mut heap, imm).unwrap();
        assert_eq!(back.as_int(), 42);

        let gc = heap.intern("hi".into());
        let s = Value::from(gc.as_ptr() as *mut u8 as u64);
        let pv = value_to_portable(&heap, s).unwrap();
        assert_eq!(pv, PortableValue::String("hi".into()));
        let back = portable_to_value(&mut heap, pv).unwrap();
        assert_eq!(
            heap.find_object_by_addr(back.bits()).and_then(|o| match o {
                Object::String(g) => Some(g.as_ref().data.to_string()),
                _ => None,
            }),
            Some("hi".into())
        );
    }

    #[test]
    fn portable_roundtrip_keeps_byte_arrays_packed() {
        let mut heap = Heap::default();
        let (arr, _) = heap.alloc(ObjArray::from_bytes(vec![1, 2, 255]), Object::Array);
        let pv = value_to_portable(&heap, Value::from(arr.addr())).unwrap();
        assert_eq!(pv, PortableValue::Bytes(vec![1, 2, 255]));
        let back = portable_to_value(&mut heap, pv).unwrap();
        let Some(Object::Array(gc)) = heap.find_object_by_addr(back.bits()) else {
            panic!("not an array");
        };
        assert_eq!(gc.as_ref().bytes(), Some(&[1u8, 2, 255][..]));
    }

    #[test]
    fn portable_roundtrip_nested_array() {
        let mut heap = Heap::default();
        let elems = vec![Value::from(1_i64), Value::from(2_i64)];
        let (arr, _) = heap.alloc(ObjArray::new(elems), Object::Array);
        let v = Value::from(arr.addr());
        let pv = value_to_portable(&heap, v).unwrap();
        let back = portable_to_value(&mut heap, pv).unwrap();
        let Object::Array(gc) = heap.find_object_by_addr(back.bits()).unwrap() else {
            panic!("expected array");
        };
        assert_eq!(gc.as_ref().get(0).unwrap().as_int(), 1);
        assert_eq!(gc.as_ref().get(1).unwrap().as_int(), 2);
    }

    #[test]
    fn portable_roundtrip_tuple_and_enum() {
        let mut heap = Heap::default();
        let (tup, _) = heap.alloc(
            ObjEnum::tuple(&[Value::from(7_i64), Value::from(8_i64)], 0),
            Object::Enum,
        );
        let pv = value_to_portable(&heap, Value::from(tup.addr())).unwrap();
        assert!(
            matches!(pv, PortableValue::Enum { tag: common::PRODUCT_TAG, ref payload, .. } if payload.len() == 2)
        );
        let back = portable_to_value(&mut heap, pv).unwrap();
        let Object::Enum(gc) = heap.find_object_by_addr(back.bits()).unwrap() else {
            panic!("expected tuple");
        };
        assert!(gc.as_ref().is_tuple());
        assert_eq!(gc.as_ref().elements()[0].as_int(), 7);
        assert_eq!(gc.as_ref().elements()[1].as_int(), 8);

        let (en, _) = heap.alloc(
            ObjEnum::new(3, EnumPayload::one(Value::from(11_i64))),
            Object::Enum,
        );
        let pv = value_to_portable(&heap, Value::from(en.addr())).unwrap();
        let PortableValue::Enum { tag, payload, .. } = pv else {
            panic!("expected enum portable");
        };
        assert_eq!(tag, 3);
        assert_eq!(payload, vec![PortableValue::Immediate(11)]);
    }

    /// Immortal unit-enum singletons are address-shared; a DAG that points at
    /// the same Leaf twice must still encode (recursive IPA EnumCtor trees).
    #[test]
    fn portable_allows_shared_unit_enum_dag() {
        let mut heap = Heap::default();
        let leaf = heap.immortal_unit_enum(0);
        let (node, _) = heap.alloc(
            ObjEnum::new(
                1,
                EnumPayload::two(Value::from(leaf.addr()), Value::from(leaf.addr())),
            ),
            Object::Enum,
        );
        let pv = value_to_portable(&heap, Value::from(node.addr())).expect("shared Leaf DAG");
        let PortableValue::Enum { tag, payload, .. } = pv else {
            panic!("expected enum portable");
        };
        assert_eq!(tag, 1);
        assert_eq!(payload.len(), 2);
        assert!(matches!(
            &payload[0],
            PortableValue::Enum { tag: 0, payload: p, .. } if p.is_empty()
        ));
        assert!(matches!(
            &payload[1],
            PortableValue::Enum { tag: 0, payload: p, .. } if p.is_empty()
        ));
    }

    /// A payload enum named twice (a DAG, not a cycle) is copied once per
    /// name: only a cycle is refused (#2989).
    #[test]
    fn portable_copies_shared_payload_enum_dag() {
        let mut heap = Heap::default();
        let (shared, _) = heap.alloc(
            ObjEnum::new(0, EnumPayload::one(Value::from(7_i64))),
            Object::Enum,
        );
        let (node, _) = heap.alloc(
            ObjEnum::new(
                1,
                EnumPayload::two(Value::from(shared.addr()), Value::from(shared.addr())),
            ),
            Object::Enum,
        );
        assert!(value_to_portable(&heap, Value::from(node.addr())).is_ok());
    }

    #[test]
    fn portable_closure_keeps_scalar_bits_and_rebuilds_heap_captures() {
        let mut heap = Heap::default();
        let data = heap.intern("payload".into());
        let addr = Value::from(data.as_ptr() as *mut u8 as u64);
        // Same bits, different kinds. Only the second names a string.
        let kinds = common::pack_word_kinds([common::WORD_SCALAR, common::WORD_POINTER]);
        let f = ObjFn {
            entry: 7,
            arity: 1,
            is_rest: false,
            filled_mask: 0,
            captured_args: vec![],
            captures: vec![addr, addr],
            word_kinds: kinds,
            dicts: None,
        };
        let (obj, _) = heap.alloc(f, Object::Fn);
        let value = Value::from(obj.addr());
        let mut receiver = Heap::default();
        let job = value_to_portable(&heap, value).unwrap();
        let copy = portable_to_value(&mut receiver, job).unwrap();
        let Some(Object::Fn(gc)) = receiver.find_object_by_addr(copy.bits()) else {
            panic!("expected a closure");
        };
        let f = gc.as_ref();
        assert_eq!((f.entry, f.arity, f.word_kinds), (7, 1, kinds));
        assert_eq!(f.captures[0].bits(), addr.bits());
        assert_ne!(f.captures[1].bits(), addr.bits());
        assert_eq!(
            value_to_portable(&receiver, f.captures[1]).unwrap(),
            PortableValue::String("payload".into())
        );
    }

    #[test]
    fn portable_rejects_functions_with_extra_state() {
        let mut heap = Heap::default();
        let plain = || ObjFn {
            entry: 0,
            arity: 0,
            is_rest: false,
            filled_mask: 0,
            captured_args: vec![],
            captures: vec![],
            dicts: None,
            word_kinds: 0,
        };
        let root = crate::gc_handles::host_gc_root(&mut heap, &[Value::from(1_i64)]);
        for f in [
            ObjFn {
                captures: vec![root],
                ..plain()
            },
            ObjFn {
                is_rest: true,
                ..plain()
            },
            ObjFn {
                filled_mask: 1,
                captured_args: vec![Value::from(1_i64)],
                ..plain()
            },
            ObjFn::poly(0, 0, vec![None]),
        ] {
            let (obj, _) = heap.alloc(f, Object::Fn);
            let v = Value::from(obj.addr());
            assert_eq!(
                value_to_portable(&heap, v),
                Err(ThreadErrorTag::NotSendable)
            );
        }
    }

    #[test]
    fn nested_stream_is_refused_as_spawn_arg_but_copied_as_static() {
        let mut heap = Heap::default();
        let out = crate::io::stream_stdout(&mut heap).unwrap();
        let unsent = crate::io::alloc_unsent_stream(&mut heap);
        let (tup, _) = heap.alloc(
            ObjEnum::tuple(&[out, Value::from(1_i64), unsent], 0),
            Object::Enum,
        );
        let v = Value::from(tup.addr());
        assert_eq!(
            value_to_portable(&heap, v),
            Err(ThreadErrorTag::NotSendable)
        );
        assert!(value_to_spawn_arg(&heap, v).is_err());
        let Ok(SpawnArg::Value(PortableValue::Enum {
            tag: common::PRODUCT_TAG,
            payload: elems,
            ..
        })) = value_to_static_arg(&heap, v)
        else {
            panic!("expected a copied tuple");
        };
        assert!(matches!(
            elems[0],
            PortableValue::StdStream(StdStreamCopy {
                kind: crate::memory::StreamKind::Stdout,
                closed: false,
                ..
            })
        ));
        assert_eq!(
            elems[1],
            PortableValue::Immediate(Value::from(1_i64).bits())
        );
        assert_eq!(elems[2], PortableValue::UnsentStream);
        let mut worker = Heap::default();
        let copy = portable_to_value(
            &mut worker,
            PortableValue::Enum {
                tag: common::PRODUCT_TAG,
                payload: elems,
                type_id: 0,
                kinds: 0,
            },
        )
        .unwrap();
        let Some(Object::Enum(gc)) = worker.find_object_by_addr(copy.bits()) else {
            panic!("expected a tuple");
        };
        let elems = gc.as_ref().elements().to_vec();
        assert!(!crate::io::is_unsent_stream(&worker, elems[0]));
        assert!(crate::io::is_unsent_stream(&worker, elems[2]));
    }

    #[test]
    fn portable_rejects_root_and_weak_handles() {
        use crate::gc_handles::{host_gc_root, host_gc_weak};

        let mut heap = Heap::default();
        let root = host_gc_root(&mut heap, &[Value::from(1_i64)]);
        assert_eq!(
            value_to_portable(&heap, root),
            Err(ThreadErrorTag::NotSendable)
        );
        let weak = host_gc_weak(&mut heap, &[Value::from(2_i64)]);
        assert_eq!(
            value_to_portable(&heap, weak),
            Err(ThreadErrorTag::NotSendable)
        );
    }

    #[test]
    fn portable_round_trips_channel_and_lock_handles() {
        let mut heap = Heap::default();
        let (tx, rx) = channel_pair(&mut heap);
        let tx_pv = value_to_portable(&heap, tx).unwrap();
        assert!(matches!(tx_pv, PortableValue::Sender(_)));
        let rx_pv = value_to_portable(&heap, rx).unwrap();
        assert!(matches!(rx_pv, PortableValue::Receiver(_)));

        let mtx = host_mutex(&mut heap, &[Value::from(1_i64)]);
        let Object::Enum(gc) = heap.find_object_by_addr(mtx.bits()).unwrap() else {
            panic!("expected Result");
        };
        let Member::Object(obj @ Object::Mutex(_)) = &heap.member_of(gc.as_ref().payload[0]) else {
            panic!("expected Mutex");
        };
        let mtx_val = Value::from(obj.addr());
        let mtx_pv = value_to_portable(&heap, mtx_val).unwrap();
        assert!(matches!(mtx_pv, PortableValue::MutexHandle(_)));

        let rw = host_rwlock(&mut heap, &[Value::from(2_i64)]);
        let Object::Enum(gc) = heap.find_object_by_addr(rw.bits()).unwrap() else {
            panic!("expected Result");
        };
        let Member::Object(obj @ Object::RwLock(_)) = &heap.member_of(gc.as_ref().payload[0])
        else {
            panic!("expected RwLock");
        };
        let rw_val = Value::from(obj.addr());
        let rw_pv = value_to_portable(&heap, rw_val).unwrap();
        assert!(matches!(rw_pv, PortableValue::RwLockHandle(_)));

        // Nested in a tuple (request/reply spawn arg shape).
        let (tup, _) = heap.alloc(ObjEnum::tuple(&[tx, rx], 0), Object::Enum);
        let tup_pv = value_to_portable(&heap, Value::from(tup.addr())).unwrap();
        let PortableValue::Enum {
            tag: common::PRODUCT_TAG,
            payload: elems,
            ..
        } = tup_pv
        else {
            panic!("expected tuple");
        };
        assert_eq!(elems.len(), 2);
        assert!(matches!(elems[0], PortableValue::Sender(_)));
        assert!(matches!(elems[1], PortableValue::Receiver(_)));
    }

    #[test]
    fn value_to_spawn_arg_rewraps_sender_and_mutex() {
        let mut heap = Heap::default();
        let (tx, _rx) = channel_pair(&mut heap);
        assert!(matches!(
            value_to_spawn_arg(&heap, tx).unwrap(),
            SpawnArg::Sender(_)
        ));

        let mtx = host_mutex(&mut heap, &[Value::from(5_i64)]);
        let Object::Enum(gc) = heap.find_object_by_addr(mtx.bits()).unwrap() else {
            panic!("expected Result");
        };
        let Member::Object(obj @ Object::Mutex(_)) = &heap.member_of(gc.as_ref().payload[0]) else {
            panic!("expected Mutex");
        };
        let mtx_val = Value::from(obj.addr());
        assert!(matches!(
            value_to_spawn_arg(&heap, mtx_val).unwrap(),
            SpawnArg::Mutex(_)
        ));
    }

    #[test]
    fn channel_close_then_send_and_try_recv_are_closed() {
        let mut heap = Heap::default();
        let (tx, rx) = channel_pair(&mut heap);
        let close_ok = host_close(&mut heap, &[tx]);
        assert_eq!(enum_tag(&heap, close_ok), Some(0));

        let send_err = host_send(&mut heap, &[tx, Value::from(1_i64)]);
        assert_eq!(
            result_err_tag(&heap, send_err),
            ThreadErrorTag::Disconnected.tag_in(ErrorSet::Channel)
        );

        let recv_err = host_try_recv(&mut heap, &[rx]);
        assert_eq!(
            result_err_tag(&heap, recv_err),
            ThreadErrorTag::Disconnected.tag_in(ErrorSet::Channel)
        );
    }

    #[test]
    fn worker_cap_respects_env_bounds() {
        let cap = WorkerCap::from_count(4);
        assert_eq!(cap.max(), 4);
        let capped = WorkerCap::from_count(0);
        assert_eq!(capped.max(), 1);
        let high = WorkerCap::from_count(10_000);
        assert_eq!(high.max(), 512);
    }

    #[test]
    fn try_recv_empty_open_channel_is_empty() {
        let mut heap = Heap::default();
        let (_tx, rx) = channel_pair(&mut heap);
        let err = host_try_recv(&mut heap, &[rx]);
        // `ChannelError::Empty`.
        assert_eq!(result_err_tag(&heap, err), 1);
    }

    #[test]
    fn channel_send_recv_across_os_threads() {
        let inner = Arc::new(ChannelInner::new());
        let tx_inner = Arc::clone(&inner);
        let child = thread::spawn(move || {
            let mut q = tx_inner.queue.lock().unwrap();
            q.push_back(PortableValue::Immediate(99));
            tx_inner.not_empty.notify_one();
        });
        let mut q = inner.queue.lock().unwrap();
        while q.is_empty() {
            if child.is_finished() {
                break;
            }
            q = inner
                .not_empty
                .wait_timeout(q, Duration::from_secs(2))
                .unwrap()
                .0;
        }
        let pv = q.pop_front().expect("message");
        child.join().unwrap();
        let mut heap = Heap::default();
        let v = portable_to_value(&mut heap, pv).unwrap();
        assert_eq!(v.as_int(), 99);
    }

    #[test]
    fn mutex_lock_panic_does_not_uaf() {
        let inner = Arc::new(MutexInner::new(PortableValue::Immediate(1)));
        let held = Arc::clone(&inner);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert!(held.lock_or_park_task());
            panic!("between lock and unlock");
        }));
        assert!(panicked.is_err());
        // Arc kept the cell alive; unlocking the still-held RawMutex must not UAF.
        unsafe { inner.unlock() };
        assert!(inner.try_lock());
        unsafe { inner.unlock() };
    }
}
