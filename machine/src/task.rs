//! Task scheduler state (T1): one runtime, one OS thread, FIFO run queue.
//!
//! A task is a coroutine the scheduler resumes (the embedded `task` module
//! wraps each spawned closure in a `gen fn`). The root task is the code
//! that opened the first scope; it never leaves the operand stack. Child
//! tasks run above it and are saved off the stack (coroutine segment save)
//! whenever they suspend. Switches happen only at suspension points: IO
//! parks, `sleep`, `join`, the end of a scope, and `yield_now`.
//!
//! The runtime side (switching, waking, panics) lives in the drivers. See
//! `docs/internals/tasks.md`.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::time::Instant;

use crate::host_enum::HostEnumLayout;
use crate::io::IoErrorTag;
use crate::io_reactor::WaitToken;
use crate::memory::RefCoroutine;

pub(crate) type TaskId = u64;
pub(crate) type ScopeId = i64;

/// The task that opened the scheduler's first scope.
pub(crate) const ROOT: TaskId = 0;

/// What `task_join` / `task_scope_close` return (the `task` module reads it).
pub(crate) const STATUS_OK: i64 = 0;
pub(crate) const STATUS_PANICKED: i64 = 1;
pub(crate) const STATUS_CANCELLED: i64 = 2;
/// Every task waits on another task: nothing can run again.
pub(crate) const STATUS_DEADLOCK: i64 = 3;
/// The root's wake when only frame waits are left (#3516): the frame ends
/// and the driver returns to the page. The `task` module never sees it.
pub(crate) const STATUS_FRAME: i64 = 4;

/// `main` running as a task whose frames a web page drives (#3516): the
/// root is the driver, waiting on `scope`; `task::next_frame` waits on
/// `cond`, which each frame notifies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameRun {
    pub(crate) cond: CondId,
    pub(crate) scope: ScopeId,
    /// The task `main` runs as.
    pub(crate) main: TaskId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskState {
    Ready,
    Running,
    Blocked,
    Done,
    Failed,
    /// Cancelled: never started, or unwound running its `defer`s.
    Dropped,
    /// Its frames are gone; it finishes (as [`TaskRec::ending`]) once the
    /// child tasks of the scopes it opened have finished.
    Ending,
}

impl TaskState {
    pub(crate) fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Dropped)
    }
}

/// Cancellation progress of a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Cancel {
    #[default]
    None,
    /// Delivered when the task next suspends (or leaves its last `shield`).
    Requested,
    /// Running its `defer`s; it is not cancelled again.
    Unwinding,
}

/// What a blocked task waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Block {
    Io(WaitToken, HostEnumLayout),
    Join(TaskId),
    Scope(ScopeId),
    Sleep,
    /// Cancelled: waits for the tasks of its scopes to stop before it unwinds.
    Cancel,
    /// `task_cond_wait`: until a `task_cond_notify` of this condition.
    Cond(CondId),
    /// A `thread` channel, join or lock another OS thread will release:
    /// until that thread posts this key to the scheduler's [`TaskWaker`].
    /// The task then runs the native again.
    Thread(u64),
    /// IO readiness for a native that runs again afterwards (its arguments
    /// stay on the stack): a connect in progress.
    IoRetry(WaitToken),
}

pub(crate) type CondId = i64;

/// Next wait-condition id (process wide: a `task::channel` can be made
/// before the scheduler that waits on it exists).
static NEXT_COND: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

pub(crate) fn new_cond() -> CondId {
    NEXT_COND.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The value a task's suspension point returns when it runs again.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Wake {
    Unit,
    Status(i64),
    Io(Result<(), IoErrorTag>, HostEnumLayout),
    /// Run the suspended HostInvoke again (its arguments are still on the
    /// stack): a [`Block::Thread`] or [`Block::IoRetry`] wait ended.
    Retry,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitQueue {
    Condition(CondId),
    Join(TaskId),
    Joined(TaskId),
    Below(CondId, u64, std::num::NonZeroUsize),
    NotifiedBelow(CondId, u64, std::num::NonZeroUsize),
    Notified,
}

/// Non-owning facts for a parked MIR call, revoked before dispatch.
/// No activation pointer survives in the scheduler.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MirWait {
    pub task: TaskId,
    pub queue: WaitQueue,
    pub coroutine: u64,
    pub generation: std::num::NonZeroUsize,
}

pub(crate) struct TaskRec {
    // Only an observation. Never authorizes wait_published or a root scan.
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    pub below: Option<Box<crate::driver::Below>>,
    pub mir_wait: Option<MirWait>,
    /// `None` for [`ROOT`].
    pub coro: Option<RefCoroutine>,
    pub scope: ScopeId,
    pub state: TaskState,
    pub block: Option<Block>,
    pub wake: Option<Wake>,
    /// Timer entry that may wake this task (stale entries are skipped).
    pub timer_seq: Option<u64>,
    /// Generators this task was resuming when it suspended:
    /// `(coroutine, base_sp offset, frame_depth offset)` from the task's base.
    pub inner: Vec<(RefCoroutine, usize, usize)>,
    pub joiners: Vec<TaskId>,
    pub panic: Option<String>,
    /// It has run at least once (a task that never ran has nothing to unwind).
    pub started: bool,
    /// Lends this blocked task's counted homes or the WASI engine's
    /// tracing snapshot. No ownership or continuation pointer lives here.
    pub(crate) wait_published: bool,
    /// `task::park` lent this task's roots for its I/O wait
    /// ([`Scheduler::park_io`]); cleared when the wait ends.
    pub(crate) park_lends: bool,
    /// Per task, never reused. Only a blocked publication authorizes a read.
    #[cfg(coil_linked_lifetime)]
    pub(crate) wait_stop: crate::lifetime::Stop,
    /// A direct condition signal withdrew a native view from this
    /// record. Only the stop's byte distance from the fiber base
    /// survives. No pointer, count or permission to visit a GC root.
    pub(crate) notified_wait: Option<std::num::NonZeroUsize>,
    pub cancel: Cancel,
    /// Open `task::shield` sections: a cancel waits until they end.
    pub shield: u32,
    /// [`TaskState::Ending`]: the state it finishes in.
    pub ending: Option<TaskState>,
}

impl TaskRec {
    pub(crate) fn publish_wait(&mut self, complete: bool) {
        // An I/O wait lends only what `task::park` decided at park time.
        let direct = match self.block {
            Some(Block::Cond(_)) => true,
            Some(Block::Io(..) | Block::IoRetry(_)) => self.park_lends,
            _ => false,
        };
        self.lend_blocked(complete, direct);
    }

    // Counting still requires a condition home proof. Only WASI tracing
    // can also lend an entire suspended direct join activation.
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    pub(crate) fn publish_traced_wait(&mut self, arg: i64) -> Option<Block> {
        let block = self.block?;
        match block {
            Block::Cond(key) if key == arg => {}
            Block::Join(target) if i64::try_from(target).ok()? == arg => {}
            _ => return None,
        }
        self.lend_blocked(true, true);
        self.wait_published.then_some(block)
    }

    fn lend_blocked(&mut self, complete: bool, direct: bool) {
        let blocked = direct && self.state == TaskState::Blocked
            && self.started && self.cancel == Cancel::None && self.shield == 0;
        self.notified_wait = None;
        self.wait_published = crate::gen_fiber::lend_wait(complete, blocked);
    }

    pub(crate) fn withdraw_wait(&mut self) {
        #[cfg(coil_linked_lifetime)]
        if self.wait_stop.current().is_some() { self.wait_stop.update(false); }
        self.wait_published = false;
    }

    /// All scheduler transitions out of a blocked wait revoke the view
    /// first. A cancellation may subsequently wait for children again.
    pub(crate) fn ready(&mut self) {
        self.withdraw_wait();
        self.notified_wait = None;
        self.mir_wait = None;
        self.park_lends = false;
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        { self.below = None; }
        self.state = TaskState::Ready;
    }

    pub(crate) fn new(coro: Option<RefCoroutine>, scope: ScopeId) -> Self {
        Self {
            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
            below: None,
            coro,
            scope,
            state: TaskState::Ready,
            block: None,
            wake: None,
            timer_seq: None,
            inner: Vec::new(),
            joiners: Vec::new(),
            panic: None,
            started: false,
            mir_wait: None,
            wait_published: false,
            park_lends: false,
            #[cfg(coil_linked_lifetime)]
            wait_stop: Default::default(),
            notified_wait: None,
            cancel: Cancel::None,
            shield: 0,
            ending: None,
        }
    }
}

/// The cancellation state machine's decisions (`machine/coil/task_cancel.coil`),
/// as tables of its actions generated from it. The scheduler passes a task's
/// state in as the codes below and does what the action says. Not every
/// generated code is read here (the scheduler's `_` arms take the rest).
#[allow(dead_code)]
mod cancel_table {
    include!("task_cancel_table.rs");
}

pub(crate) use cancel_table::{REQUEST_DROP, REQUEST_MARK, REQUEST_WAKE};

impl TaskState {
    /// Its code in the cancellation state machine.
    fn cancel_code(self) -> u8 {
        use cancel_table as t;
        match self {
            Self::Ready => t::STATE_READY,
            Self::Running => t::STATE_RUNNING,
            Self::Blocked => t::STATE_BLOCKED,
            Self::Done => t::STATE_DONE,
            Self::Failed => t::STATE_FAILED,
            Self::Dropped => t::STATE_DROPPED,
            Self::Ending => t::STATE_ENDING,
        }
    }
}

impl Cancel {
    /// Its code in the cancellation state machine.
    fn code(self) -> u8 {
        use cancel_table as t;
        match self {
            Self::None => t::CANCEL_NONE,
            Self::Requested => t::CANCEL_REQUESTED,
            Self::Unwinding => t::CANCEL_UNWINDING,
        }
    }
}

/// The code of what a blocked task waits on, in the cancellation state machine.
fn block_code(block: Option<Block>) -> u8 {
    use cancel_table as t;
    match block {
        None => t::BLOCK_NONE,
        Some(Block::Io(..)) => t::BLOCK_IO,
        Some(Block::Join(_)) => t::BLOCK_JOIN,
        Some(Block::Scope(_)) => t::BLOCK_SCOPE,
        Some(Block::Sleep) => t::BLOCK_SLEEP,
        Some(Block::Cancel) => t::BLOCK_CANCEL,
        Some(Block::Cond(_)) => t::BLOCK_COND,
        Some(Block::Thread(_)) => t::BLOCK_THREAD,
        Some(Block::IoRetry(_)) => t::BLOCK_IO_RETRY,
    }
}

impl TaskRec {
    /// What a cancel request does to this task (a `REQUEST_*` action).
    /// `root`: it is [`ROOT`]; `current`: it is the task running now.
    pub(crate) fn cancel_request_action(&self, root: bool, current: bool) -> u8 {
        use cancel_table as t;
        let mut i = usize::from(self.state.cancel_code()) | (usize::from(self.cancel.code()) << t::REQUEST_CANCEL_SHIFT);
        for (on, bit) in [
            (root, t::REQUEST_ROOT_BIT),
            (self.started, t::REQUEST_STARTED_BIT),
            (self.shield > 0, t::REQUEST_SHIELDED_BIT),
            (current, t::REQUEST_CURRENT_BIT),
        ] {
            if on {
                i |= bit;
            }
        }
        t::REQUEST[i]
    }

    /// Its cancellation progress and, if it is inside a `shield`, `shielded`:
    /// the low bits of the tables indexed by both.
    fn cancel_index(&self, shielded: usize) -> usize {
        usize::from(self.cancel.code()) | if self.shield > 0 { shielded } else { 0 }
    }

    /// Switched in, or about to suspend: whether its pending cancel is
    /// delivered now (it unwinds).
    pub(crate) fn cancel_unwinds_on_switch_in(&self) -> bool {
        use cancel_table as t;
        t::SWITCH_IN[self.cancel_index(t::SWITCH_SHIELDED_BIT)] == t::SWITCH_UNWIND
    }

    /// Left a `shield`: whether to switch out and back in, which delivers
    /// its pending cancel. `root`: it is [`ROOT`]; `can_switch`: it may
    /// suspend here.
    pub(crate) fn cancel_on_shield_exit(&self, root: bool, can_switch: bool) -> bool {
        use cancel_table as t;
        let mut i = self.cancel_index(t::SHIELD_SHIELDED_BIT);
        if root {
            i |= t::SHIELD_ROOT_BIT;
        }
        if can_switch {
            i |= t::SHIELD_SWITCH_BIT;
        }
        t::SHIELD_EXIT[i] == t::SHIELD_DELIVER
    }

    /// About to be switched in while `children` (the tasks of the scopes
    /// it opened) still run: whether to cancel them and wait for them first.
    pub(crate) fn cancel_waits_for_children(&self, children: bool) -> bool {
        use cancel_table as t;
        let mut i = self.cancel_index(t::CHILDREN_SHIELDED_BIT);
        if children {
            i |= t::CHILDREN_RUNNING_BIT;
        }
        t::CHILDREN[i] == t::CHILDREN_CANCEL
    }

    /// A `signal` stop cancelled every task: whether to take this one out
    /// of its wait.
    pub(crate) fn stop_wakes(&self) -> bool {
        use cancel_table as t;
        let i = usize::from(self.state.cancel_code()) | (usize::from(block_code(self.block)) << t::STOP_WAKE_BLOCK_SHIFT);
        t::STOP_WAKES[i] == t::STOP_WAKE
    }
}

/// Whether a `signal` stop cancels every task now: `stopping`, and not
/// `cancelled` for it already.
pub(crate) fn stop_cancels_all(stopping: bool, cancelled: bool) -> bool {
    use cancel_table as t;
    let mut i = 0;
    if stopping {
        i |= t::STOP_STOPPING_BIT;
    }
    if cancelled {
        i |= t::STOP_CANCELLED_BIT;
    }
    t::STOP[i] == t::STOP_CANCEL_ALL
}

/// How a task whose body stopped running ends: it returned, or unwound
/// (`panicked`, with a panic `message` or none) with progress `cancel`.
pub(crate) fn body_end(cancel: Cancel, panicked: bool, message: bool) -> TaskState {
    use cancel_table as t;
    let mut i = usize::from(cancel.code());
    if panicked {
        i |= t::END_PANICKED_BIT;
    }
    if message {
        i |= t::END_MESSAGE_BIT;
    }
    match t::BODY_END[i] {
        t::END_DONE => TaskState::Done,
        t::END_DROPPED => TaskState::Dropped,
        _ => TaskState::Failed,
    }
}

/// How a task blocked on `block` is woken when a cancel takes it out of its wait.
pub(crate) fn cancel_wake(block: Option<Block>) -> Wake {
    use cancel_table as t;
    if t::WAKE[usize::from(block_code(block))] == t::WAKE_RETRY { Wake::Retry } else { Wake::Unit }
}

pub(crate) struct ScopeRec {
    pub owner: TaskId,
    pub children: Vec<TaskId>,
    /// Children not finished yet: [`Scheduler::children_finished`] without
    /// scanning `children` on every finish (#2135).
    pub unfinished: usize,
    /// The body returned; no more spawns.
    pub closed: bool,
    /// First child panic message (fails the scope).
    pub failed: Option<String>,
}

pub(crate) struct Scheduler {
    pub tasks: HashMap<TaskId, TaskRec>,
    pub scopes: HashMap<ScopeId, ScopeRec>,
    pub run_queue: VecDeque<TaskId>,
    /// `(deadline, seq, task)`: earliest first.
    pub timers: BinaryHeap<Reverse<(Instant, u64, TaskId)>>,
    /// The ticket of each parked I/O wait, by its reactor token: only an
    /// index into `parks`, whose rows say which task owns the wait.
    pub io_waits: HashMap<WaitToken, u64>,
    /// `task::park`: the I/O waits tasks are parked on.
    pub parks: crate::task_park::ParkTable,
    /// Tasks waiting in `task_cond_wait`, by condition.
    pub cond_waits: HashMap<CondId, Vec<TaskId>>,
    /// [`Block::Thread`] waits by key; other OS threads post keys to `waker`.
    pub thread_waits: HashMap<u64, TaskId>,
    pub waker: std::sync::Arc<TaskWaker>,
    next_thread_key: u64,
    /// Readiness waits of this scheduler's tasks. Its own reactor: test cases
    /// on pool workers share the runtime's, and must not take each other's tokens.
    pub reactor: std::sync::Arc<crate::io_reactor::IoReactor>,
    pub current: TaskId,
    /// Child tasks not finished yet.
    pub live: usize,
    /// Coroutines of removed task records: each record owned a count on
    /// its coroutine, which the runtime drops at its next safepoint.
    pub released: Vec<RefCoroutine>,
    /// A `signal` stop cancelled every task ([`crate::thread::stopping`]).
    pub stop_cancelled: bool,
    next_task: TaskId,
    next_scope: ScopeId,
    next_timer: u64,
}

impl Scheduler {
    /// The tasks a debugger lists: `(id, name, state)`, live ones only, by id.
    pub(crate) fn debug_states(&self) -> Vec<(u64, String, String)> {
        let mut ids: Vec<_> = self.tasks.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| {
                let rec = &self.tasks[&id];
                if rec.state.finished() {
                    return None;
                }
                let state = match (rec.state, rec.block) {
                    (TaskState::Running, _) => "running".to_string(),
                    (TaskState::Ready, _) => "ready".to_string(),
                    (TaskState::Ending, _) => "ending".to_string(),
                    (_, Some(Block::Io(..) | Block::IoRetry(_))) => "blocked (IO)".to_string(),
                    (_, Some(Block::Join(t))) => format!("blocked (join task {t})"),
                    (_, Some(Block::Scope(_))) => "blocked (end of scope)".to_string(),
                    (_, Some(Block::Sleep)) => "blocked (sleep)".to_string(),
                    (_, Some(Block::Cancel)) => "blocked (cancelling)".to_string(),
                    (_, Some(Block::Cond(_))) => "blocked (channel)".to_string(),
                    (_, Some(Block::Thread(_))) => "blocked (thread)".to_string(),
                    _ => "blocked".to_string(),
                };
                let name = if id == ROOT { "main".to_string() } else { format!("task {id}") };
                Some((id, name, state))
            })
            .collect()
    }

    pub(crate) fn new() -> Self {
        let mut tasks = HashMap::new();
        let mut root = TaskRec::new(None, 0);
        root.state = TaskState::Running;
        tasks.insert(ROOT, root);
        Self {
            tasks,
            scopes: HashMap::new(),
            run_queue: VecDeque::new(),
            timers: BinaryHeap::new(),
            io_waits: HashMap::new(),
            parks: Default::default(),
            cond_waits: HashMap::new(),
            thread_waits: HashMap::new(),
            waker: std::sync::Arc::new(TaskWaker::default()),
            next_thread_key: 1,
            reactor: crate::io_reactor::IoReactor::new(),
            current: ROOT,
            live: 0,
            released: Vec::new(),
            stop_cancelled: false,
            next_task: 1,
            next_scope: 1,
            next_timer: 0,
        }
    }

    /// True when nothing is left to schedule (the runtime can drop it).
    pub(crate) fn idle(&self) -> bool {
        self.live == 0 && self.scopes.is_empty() && self.current == ROOT
    }

    pub(crate) fn open_scope(&mut self) -> ScopeId {
        let id = self.next_scope;
        self.next_scope += 1;
        self.scopes.insert(
            id,
            ScopeRec {
                owner: self.current,
                children: Vec::new(),
                unfinished: 0,
                closed: false,
                failed: None,
            },
        );
        id
    }

    pub(crate) fn add_task(&mut self, coro: RefCoroutine, scope: ScopeId) -> TaskId {
        let id = self.add_record(TaskRec::new(Some(coro), scope));
        self.run_queue.push_back(id);
        id
    }

    /// Register a child task record in its scope.
    fn add_record(&mut self, rec: TaskRec) -> TaskId {
        let id = self.next_task;
        self.next_task += 1;
        if let Some(s) = self.scopes.get_mut(&rec.scope) {
            s.children.push(id);
            s.unfinished += 1;
        }
        self.tasks.insert(id, rec);
        self.live += 1;
        id
    }

    pub(crate) fn add_timer(&mut self, task: TaskId, deadline: Instant) {
        let seq = self.next_timer;
        self.next_timer += 1;
        self.timers.push(Reverse((deadline, seq, task)));
        if let Some(rec) = self.tasks.get_mut(&task) {
            rec.timer_seq = Some(seq);
        }
    }

    /// Mark `id` ready to continue with `wake`.
    pub(crate) fn make_ready(&mut self, id: TaskId, wake: Wake) {
        if let Some(rec) = self.tasks.get_mut(&id)
            && rec.state == TaskState::Blocked
        {
            rec.ready();
            rec.block = None;
            rec.timer_seq = None;
            rec.wake = Some(wake);
            self.run_queue.push_back(id);
        }
    }

    /// Status `join` reports for a finished task.
    pub(crate) fn status_of(state: TaskState) -> i64 {
        match state {
            TaskState::Failed => STATUS_PANICKED,
            TaskState::Dropped => STATUS_CANCELLED,
            _ => STATUS_OK,
        }
    }

    /// Wake everyone joining `id` and the scope owner if `id` was its last child.
    pub(crate) fn after_finish(&mut self, id: TaskId) {
        let Some(rec) = self.tasks.get_mut(&id) else {
            return;
        };
        let status = Self::status_of(rec.state);
        let joiners = std::mem::take(&mut rec.joiners);
        let scope = rec.scope;
        for j in joiners {
            if self.tasks.get(&j).is_some_and(|r| r.block == Some(Block::Join(id))) {
                self.make_ready(j, Wake::Status(status));
            }
        }
        self.check_scope_done(scope);
        // The scope's owner may wait for its children to stop: to unwind
        // a cancel, or (its frames gone) to finish.
        if let Some(owner) = self.scopes.get(&scope).map(|s| s.owner)
            && self.owned_children_finished(owner)
            && let Some(rec) = self.tasks.get(&owner)
        {
            if let Some(ending) = rec.ending {
                self.finalize(owner, ending);
            } else if rec.block == Some(Block::Cancel) {
                self.make_ready(owner, Wake::Unit);
            }
        }
    }

    /// Task `id` stopped running: it finishes as `state`, forgets the
    /// scopes it opened and wakes whoever waits for it.
    pub(crate) fn finalize(&mut self, id: TaskId, state: TaskState) {
        let Some(rec) = self.tasks.get_mut(&id) else {
            return;
        };
        let was_finished = rec.state.finished();
        rec.notified_wait = None;
        rec.state = state;
        rec.ending = None;
        self.live -= 1;
        if !was_finished
            && state.finished()
            && let Some(s) = self.scopes.get_mut(&rec.scope)
        {
            s.unfinished -= 1;
        }
        for scope in self.scopes_owned_by(id) {
            self.remove_scope(scope);
        }
        self.after_finish(id);
    }

    /// Every child of every scope `owner` opened has finished.
    pub(crate) fn owned_children_finished(&self, owner: TaskId) -> bool {
        self.scopes
            .iter()
            .filter(|(_, s)| s.owner == owner)
            .all(|(id, _)| self.children_finished(*id))
    }

    /// Wake a scope's owner once its body returned and every child finished.
    pub(crate) fn check_scope_done(&mut self, scope: ScopeId) {
        let Some(s) = self.scopes.get(&scope) else {
            return;
        };
        if !s.closed || !self.children_finished(scope) {
            return;
        }
        let owner = s.owner;
        let status = if s.failed.is_some() {
            STATUS_PANICKED
        } else {
            STATUS_OK
        };
        if self
            .tasks
            .get(&owner)
            .is_some_and(|r| r.block == Some(Block::Scope(scope)))
        {
            // A failed scope stays for `task_scope_error`; a finished one is
            // done (the owner's `scope` returns without naming it again).
            if status == STATUS_OK {
                self.remove_scope(scope);
            }
            self.make_ready(owner, Wake::Status(status));
        }
    }

    pub(crate) fn children_finished(&self, scope: ScopeId) -> bool {
        self.scopes.get(&scope).is_none_or(|s| s.unfinished == 0)
    }

    /// Forget a finished scope and its children's records.
    pub(crate) fn remove_scope(&mut self, scope: ScopeId) -> Option<ScopeRec> {
        let s = self.scopes.remove(&scope)?;
        for c in &s.children {
            if let Some(coro) = self.tasks.remove(c).and_then(|r| r.coro) {
                self.released.push(coro);
            }
        }
        Some(s)
    }

    /// Scopes owned by `task`, still open.
    pub(crate) fn scopes_owned_by(&self, task: TaskId) -> Vec<ScopeId> {
        self.scopes
            .iter()
            .filter(|(_, s)| s.owner == task)
            .map(|(id, _)| *id)
            .collect()
    }

    /// The key the next [`Block::Thread`] wait gets.
    pub(crate) fn peek_thread_key(&self) -> u64 {
        self.next_thread_key
    }

    /// Record that `task` waits for `key` (taken from [`Self::peek_thread_key`]).
    pub(crate) fn add_thread_wait(&mut self, task: TaskId, key: u64) {
        self.next_thread_key = key + 1;
        self.thread_waits.insert(key, task);
    }

    /// Wake every task waiting on condition `cond`.
    pub(crate) fn notify_cond(&mut self, cond: CondId, mut withdraw_native: impl FnMut(TaskId) -> Option<std::num::NonZeroUsize>) {
        for id in self.cond_waits.remove(&cond).unwrap_or_default() {
            if let Some(rec) = self.tasks.get(&id)
                && rec.block == Some(Block::Cond(cond))
            {
                // The driver owns the scheduler and the stopped fibers
                // exclusively. Remove the native view before readying.
                let withdrawn = if rec.state == TaskState::Blocked && rec.wait_published {
                    withdraw_native(id)
                } else {
                    None
                };
                // Only this direct condition signal carries an immutable
                // activation across ready(). The wake is a scalar status.
                // Generic wake, cancellation and dispatch revoke the facts.
                let carry = rec.mir_wait.filter(|w| {
                    rec.state == TaskState::Blocked && rec.wake.is_none()
                        && rec.cancel == Cancel::None && !rec.wait_published
                        && rec.notified_wait.is_none() && w.task == id
                        && w.queue == WaitQueue::Condition(cond)
                });
                self.make_ready(id, Wake::Status(STATUS_OK));
                if let Some(wait) = carry {
                    self.tasks.get_mut(&id).expect("notified child").mir_wait =
                        Some(MirWait { queue: WaitQueue::Notified, ..wait });
                }
                if let Some(depth) = withdrawn {
                    self.tasks.get_mut(&id).expect("notified child").notified_wait = Some(depth);
                }
            }
        }
    }

    /// Wake the tasks whose thread waits were posted, and those whose IO
    /// wait a stream close ended. True when one was.
    pub(crate) fn take_posted(&mut self) -> bool {
        let mut events = Vec::new();
        let threads = self.take_posted_into(&mut events);
        // As before task::park: the closes wake first, then the threads.
        let woke = self.settle_io(&events);
        self.wake_threads(&threads) | woke
    }

    /// [`Self::take_posted`] without waking anyone yet: the closes go to
    /// `events` for the turn's settle; the tasks whose thread waits were
    /// posted are returned, to wake after the turn's I/O reports.
    pub(crate) fn take_posted_into(&mut self, events: &mut Vec<(u64, crate::task_park::Event, WaitToken)>) -> Vec<TaskId> {
        use crate::task_park::Event;
        for token in self.waker.take_closed() {
            events.extend(self.io_event(token, Event::Closed));
        }
        let mut threads = Vec::new();
        for key in self.waker.take() {
            if let Some(id) = self.thread_waits.remove(&key)
                && self.tasks.get(&id).is_some_and(|r| r.block == Some(Block::Thread(key)))
            {
                threads.push(id);
            }
        }
        threads
    }

    /// Wake the tasks [`Self::take_posted_into`] found posted. True when one woke.
    fn wake_threads(&mut self, threads: &[TaskId]) -> bool {
        for &id in threads {
            self.make_ready(id, Wake::Retry);
        }
        !threads.is_empty()
    }

    /// Park the current task `task` on the I/O wait `token` (registered
    /// with [`Self::reactor`]), until `deadline` if any. `retry`: the host
    /// call runs again on the wake ([`Block::IoRetry`]). `task::park`
    /// records the owner and decides whether the task's roots are lent.
    pub(crate) fn park_io(&mut self, task: TaskId, token: WaitToken, deadline: Option<Instant>, retry: bool) {
        use crate::task_park::{FACT_HOST_CALL, FACT_RETRY, FACT_TIMER};
        // An I/O wait parks inside its host call; the frames' map is not
        // known here, so `COMPLETE` is not claimed.
        let mut facts = FACT_HOST_CALL;
        if deadline.is_some() {
            facts |= FACT_TIMER;
        }
        if retry {
            facts |= FACT_RETRY;
        }
        let (ticket, lends) = self.parks.park(task, token, facts);
        self.io_waits.insert(token, ticket);
        if let Some(rec) = self.tasks.get_mut(&task) {
            rec.park_lends = lends;
        }
        if let Some(d) = deadline {
            self.add_timer(task, d);
        }
    }

    /// The `task::park` event for the parked I/O wait `token`, if a task
    /// still holds it.
    pub(crate) fn io_event(&self, token: WaitToken, event: crate::task_park::Event) -> Option<(u64, crate::task_park::Event, WaitToken)> {
        self.io_waits.get(&token).map(|&ticket| (ticket, event, token))
    }

    /// Settle I/O wait `events` (`task::park` decides which end which
    /// waits, and in what order), and do what it says: disarm, forget the
    /// timer, withdraw lent roots, wake. A cancel only cleans up (the
    /// cancel itself readies the task). True when a task woke.
    pub(crate) fn settle_io(&mut self, events: &[(u64, crate::task_park::Event, WaitToken)]) -> bool {
        let mut woke = false;
        for e in self.parks.settle(events) {
            if let Some(wake) = self.end_parked_wait(&e) {
                self.make_ready(e.task, wake);
                woke = true;
            }
        }
        // The index and the table name the same waits.
        debug_assert_eq!(self.parks.live() as usize, self.io_waits.len());
        woke
    }

    /// One scheduler turn's I/O settlement: `events` (the turn's readiness
    /// and closes), then the posted thread waits `threads`, then the
    /// `expired` timers, in deadline order (the order before task::park). Every
    /// expired I/O wait's timeout goes to `task::park` with the turn's
    /// reports, so readiness or a close that came with the deadline wins;
    /// a timeout that wins wakes its task in its timer's place among the
    /// expired sleeps, so tasks whose deadlines passed run in deadline order.
    pub(crate) fn settle_turn(&mut self, mut events: Vec<(u64, crate::task_park::Event, WaitToken)>, threads: &[TaskId], expired: &[(TaskId, Option<Block>)]) {
        use crate::task_park::Event;
        for (_, block) in expired {
            if let Some(Block::Io(token, _) | Block::IoRetry(token)) = *block {
                events.extend(self.io_event(token, Event::Timeout));
            }
        }
        let mut timed_out = HashMap::new();
        for e in self.parks.settle(&events) {
            if let Some(wake) = self.end_parked_wait(&e) {
                if e.event == Event::Timeout {
                    timed_out.insert(e.task, wake);
                } else {
                    self.make_ready(e.task, wake);
                }
            }
        }
        self.wake_threads(threads);
        for &(id, block) in expired {
            match block {
                Some(Block::Sleep) => self.make_ready(id, Wake::Unit),
                Some(Block::Io(..) | Block::IoRetry(_)) => {
                    if let Some(wake) = timed_out.remove(&id) {
                        self.make_ready(id, wake);
                    }
                }
                _ => {}
            }
        }
        debug_assert!(timed_out.is_empty());
        debug_assert_eq!(self.parks.live() as usize, self.io_waits.len());
    }

    /// Carry out what `task::park` decided for the wait `e` ended: forget
    /// it, disarm it, forget its timer, withdraw lent roots. The wake its
    /// task gets, `None` for a cancel (the cancel readies the task itself).
    fn end_parked_wait(&mut self, e: &crate::task_park::Ended) -> Option<Wake> {
        use crate::task_park::Event;
        self.io_waits.remove(&e.token);
        if e.disarm {
            self.reactor.cancel_wait(e.token);
        }
        let rec = self.tasks.get_mut(&e.task)?;
        if e.retire {
            rec.withdraw_wait();
        }
        rec.park_lends = false;
        if e.clear_timer {
            rec.timer_seq = None;
        }
        let result = match e.event {
            Event::Cancel => return None,
            Event::Ready => Ok(()),
            Event::Closed => Err(crate::io::IoErrorTag::AlreadyClosed),
            Event::Timeout => Err(crate::io::IoErrorTag::TimedOut),
        };
        match rec.block {
            // The native runs again and sees the stream's state itself.
            Some(Block::IoRetry(t)) if t == e.token && e.run_again => Some(Wake::Retry),
            Some(Block::Io(t, layout)) if t == e.token && !e.run_again => Some(Wake::Io(result, layout)),
            other => {
                debug_assert!(false, "io wait {:?} is held for task {}, which waits on {other:?}", e.token, e.task);
                None
            }
        }
    }

    /// Forget the wait behind `block` (the task is cancelled or its timer fired).
    pub(crate) fn drop_wait(&mut self, id: TaskId, block: Option<Block>) {
        match block {
            Some(Block::Io(token, _) | Block::IoRetry(token)) => {
                let cancel = self.io_event(token, crate::task_park::Event::Cancel);
                self.settle_io(cancel.as_slice());
            }
            Some(Block::Cond(cond)) => {
                if let Some(w) = self.cond_waits.get_mut(&cond) {
                    w.retain(|t| *t != id);
                }
            }
            Some(Block::Thread(key)) => {
                self.thread_waits.remove(&key);
            }
            _ => {}
        }
    }

    /// Earliest live timer deadline.
    pub(crate) fn next_deadline(&mut self) -> Option<Instant> {
        while let Some(Reverse((deadline, seq, task))) = self.timers.peek().copied() {
            if self.tasks.get(&task).is_some_and(|r| r.timer_seq == Some(seq)) {
                return Some(deadline);
            }
            self.timers.pop();
        }
        None
    }

    /// Pop every expired live timer: `(task, its block)`.
    pub(crate) fn expired_timers(&mut self, now: Instant) -> Vec<(TaskId, Option<Block>)> {
        let mut out = Vec::new();
        while let Some(Reverse((deadline, seq, task))) = self.timers.peek().copied() {
            if deadline > now {
                break;
            }
            self.timers.pop();
            if let Some(rec) = self.tasks.get(&task)
                && rec.timer_seq == Some(seq)
            {
                out.push((task, rec.block));
            }
        }
        out
    }
}

/// Lets other OS threads wake tasks: a thread that releases what a task
/// waits on (sends on a `thread` channel, finishes a joined thread, unlocks
/// a mutex) posts the task's key; the scheduler takes it when it next looks
/// for work, or wakes up for it while every task waits.
#[derive(Default)]
pub(crate) struct TaskWaker {
    posted: std::sync::Mutex<Vec<u64>>,
    /// Waits a stream close dropped from this scheduler's reactor
    /// ([`crate::thread::host_cancel_waiters_for`]): their tasks wake with
    /// `AlreadyClosed`.
    closed: std::sync::Mutex<Vec<WaitToken>>,
    cvar: std::sync::Condvar,
}

impl TaskWaker {
    /// A close dropped the waits `tokens`.
    pub(crate) fn post_closed(&self, tokens: Vec<WaitToken>) {
        if tokens.is_empty() {
            return;
        }
        self.closed.lock().unwrap_or_else(|e| e.into_inner()).extend(tokens);
        // Under the `posted` lock, as `post`: a `wait` that saw no key
        // either sees this or is woken by it.
        let _p = self.posted.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_all();
    }

    fn take_closed(&self) -> Vec<WaitToken> {
        std::mem::take(&mut *self.closed.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn post(&self, key: u64) {
        let mut p = self.posted.lock().unwrap_or_else(|e| e.into_inner());
        p.push(key);
        self.cvar.notify_all();
    }

    fn take(&self) -> Vec<u64> {
        std::mem::take(&mut *self.posted.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Block until a key is posted or `timeout` passes.
    pub(crate) fn wait(&self, timeout: Option<std::time::Duration>) {
        let p = self.posted.lock().unwrap_or_else(|e| e.into_inner());
        if !p.is_empty() {
            return;
        }
        match timeout {
            Some(t) => drop(self.cvar.wait_timeout(p, t)),
            None => drop(self.cvar.wait(p)),
        }
    }
}

/// Tasks (on any thread's scheduler) waiting for a `thread` object.
#[derive(Default)]
pub struct ThreadWaiters(std::sync::Mutex<Vec<(std::sync::Arc<TaskWaker>, u64)>>);

impl ThreadWaiters {
    /// Register the running task, if the native runs under a scheduler that
    /// can switch tasks. True when it did: the native then returns
    /// `Ok(None)` and the interpreter suspends the task, running the native again
    /// once the key is posted. Call it while holding the lock that the
    /// releasing side takes before [`Self::wake_all`], so no wake is lost.
    pub(crate) fn park_current(&self) -> bool {
        let Some(waiter) = TASK_WAITER.with(|w| w.borrow().clone()) else {
            return false;
        };
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(waiter);
        THREAD_PARKED.with(|p| p.set(true));
        true
    }

    /// [`Self::park_current`] unless `ready()`, checked under this list's
    /// lock (for a releasing side that only takes that lock). `Some(true)`:
    /// ready; `Some(false)`: parked; `None`: no scheduler to park on.
    pub(crate) fn park_unless(&self, ready: impl FnOnce() -> bool) -> Option<bool> {
        let waiter = TASK_WAITER.with(|w| w.borrow().clone())?;
        let mut list = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if ready() {
            return Some(true);
        }
        list.push(waiter);
        THREAD_PARKED.with(|p| p.set(true));
        Some(false)
    }

    pub(crate) fn wake_all(&self) {
        let waiters = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for (waker, key) in waiters {
            waker.post(key);
        }
    }
}

thread_local! {
    /// The running task's waker and the key its next thread wait gets.
    static TASK_WAITER: std::cell::RefCell<Option<(std::sync::Arc<TaskWaker>, u64)>> =
        const { std::cell::RefCell::new(None) };
    /// A native registered the task with [`ThreadWaiters::park_current`].
    static THREAD_PARKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The task running the native (with `TASK_WAITER`).
    static CURRENT_TASK: std::cell::Cell<TaskId> = const { std::cell::Cell::new(ROOT) };
    /// Connects in progress, by (scheduler, task).
    static PENDING_CONNECTS: std::cell::RefCell<
        std::collections::HashMap<(usize, TaskId), PendingConnect>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
    /// A native asked to wait for IO readiness and then run again.
    static IO_RETRY_PARK: std::cell::RefCell<Option<crate::io::IoParkRequest>> =
        const { std::cell::RefCell::new(None) };
}

/// Around a native the runtime runs where it can switch tasks: `Some` arms
/// [`ThreadWaiters::park_current`], `None` disarms.
pub(crate) fn set_task_waiter(waiter: Option<(std::sync::Arc<TaskWaker>, u64, TaskId)>) {
    let waiter = waiter.map(|(waker, key, task)| {
        CURRENT_TASK.with(|c| c.set(task));
        (waker, key)
    });
    TASK_WAITER.with(|w| *w.borrow_mut() = waiter);
}

/// A TCP connect a task started without blocking the thread.
struct PendingConnect {
    host: String,
    port: i64,
    ms: i64,
    /// The name lookup the task waits for, on a resolver thread.
    lookup: Option<std::sync::Arc<Lookup>>,
    /// Addresses not tried yet.
    addrs: std::collections::VecDeque<std::net::SocketAddr>,
    /// The attempt in progress.
    sock: Option<std::net::TcpStream>,
    /// Set once the lookup is done: `ms` counts from there, as in place.
    deadline: Option<std::time::Instant>,
    last_err: crate::io::IoErrorTag,
}

type ConnectResult = Result<std::net::TcpStream, crate::io::IoErrorTag>;

type LookupResult = Result<Vec<std::net::SocketAddr>, crate::io::IoErrorTag>;

/// A name lookup a task waits for.
#[derive(Default)]
struct Lookup {
    result: std::sync::Mutex<Option<LookupResult>>,
    waiters: ThreadWaiters,
}

/// Most resolver threads at once. `getaddrinfo` blocks on every platform,
/// so lookups run on these instead of the thread. They start on demand
/// and stay for the process (one malloc arena each, not one per connect).
const RESOLVER_THREADS: usize = 4;

#[derive(Default)]
struct ResolverQueue {
    jobs: std::collections::VecDeque<(String, i64, std::sync::Arc<Lookup>)>,
    threads: usize,
    idle: usize,
}

struct Resolver {
    queue: std::sync::Mutex<ResolverQueue>,
    more: std::sync::Condvar,
}

static RESOLVER: std::sync::OnceLock<Resolver> = std::sync::OnceLock::new();

/// Queue a lookup for a resolver thread. False when no thread could run it
/// (none running and none could start).
fn resolve_on_pool(host: &str, port: i64, lookup: &std::sync::Arc<Lookup>) -> bool {
    let r = RESOLVER.get_or_init(|| Resolver {
        queue: std::sync::Mutex::new(ResolverQueue::default()),
        more: std::sync::Condvar::new(),
    });
    let mut q = r.queue.lock().unwrap_or_else(|e| e.into_inner());
    if q.idle == 0 && q.threads < RESOLVER_THREADS {
        let started = crate::host_threads::spawn("coil-resolve", 2 * 1024 * 1024, move || resolver_loop(r));
        if started.is_ok() {
            q.threads += 1;
        } else if q.threads == 0 {
            return false;
        }
    }
    q.jobs
        .push_back((host.to_string(), port, std::sync::Arc::clone(lookup)));
    r.more.notify_one();
    true
}

fn resolver_loop(r: &'static Resolver) {
    loop {
        let (host, port, lookup) = {
            let mut q = r.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = q.jobs.pop_front() {
                    break job;
                }
                q.idle += 1;
                q = r.more.wait(q).unwrap_or_else(|e| e.into_inner());
                q.idle -= 1;
            }
        };
        let addrs = crate::io::connect_addrs(&host, port);
        *lookup.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(addrs);
        lookup.waiters.wake_all();
    }
}

/// `io::net::tcp::connect` from a task. A host name is looked up on a
/// resolver thread while the task waits like a thread wait. Each address
/// then gets a non-blocking connect (Unix) and the task waits on the
/// reactor until the socket is writable (`SO_ERROR` says whether it
/// connected); Windows connects in place. `None`: no scheduler, so connect
/// in place. `Some(None)`: the task is parked (the native returns `Ok(None)`
/// and runs again on a wake or at the deadline). `Some(Some(r))`: the
/// connect finished.
///
/// A task cancelled while it waits leaves its entry behind; the next
/// connect of the same task id with other arguments replaces it.
pub(crate) fn connect_in_task(host: &str, port: i64, ms: i64) -> Option<Option<ConnectResult>> {
    use crate::io::IoErrorTag;
    use crate::io_reactor::Interest;
    use std::time::{Duration, Instant};
    let (waker, _) = TASK_WAITER.with(|w| w.borrow().clone())?;
    let key = (
        std::sync::Arc::as_ptr(&waker) as usize,
        CURRENT_TASK.with(|c| c.get()),
    );
    let started = PENDING_CONNECTS
        .with(|m| m.borrow_mut().remove(&key))
        .filter(|p| p.host == host && p.port == port && p.ms == ms);
    let mut p = match started {
        Some(p) => p,
        None => {
            let mut p = PendingConnect {
                host: host.to_string(),
                port,
                ms,
                lookup: None,
                addrs: Default::default(),
                sock: None,
                deadline: None,
                last_err: IoErrorTag::Other,
            };
            match crate::io::connect_literal_addr(host, port) {
                Ok(Some(addr)) => p.addrs.push_back(addr),
                Ok(None) => {
                    let lookup = std::sync::Arc::new(Lookup::default());
                    if !resolve_on_pool(host, port, &lookup) {
                        return None;
                    }
                    p.lookup = Some(lookup);
                }
                Err(e) => return Some(Some(Err(e))),
            }
            p
        }
    };
    if let Some(lookup) = p.lookup.take() {
        let mut done = None;
        let ready = lookup.waiters.park_unless(|| {
            done = lookup.result.lock().unwrap_or_else(|e| e.into_inner()).take();
            done.is_some()
        })?;
        if !ready {
            p.lookup = Some(lookup);
            PENDING_CONNECTS.with(|m| m.borrow_mut().insert(key, p));
            return Some(None);
        }
        match done.expect("ready") {
            Ok(addrs) => p.addrs = addrs.into(),
            Err(e) => return Some(Some(Err(e))),
        }
    }
    if p.deadline.is_none() {
        p.deadline = crate::io::duration_from_timeout_ms(ms).map(|d| Instant::now() + d);
    }
    loop {
        let expired = p.deadline.is_some_and(|d| Instant::now() >= d);
        if let Some(sock) = p.sock.take() {
            let handle = crate::io_handle::WaitHandle::from_tcp(&sock);
            // A direct poll: the helping wait times out a zero timeout before it polls.
            let probe = crate::io::reactor_wait_fd_no_help(
                handle,
                Interest::Writable,
                Some(Duration::ZERO),
            );
            match probe {
                Ok(()) => match sock.take_error() {
                    Ok(None) => return Some(Some(Ok(sock))),
                    Ok(Some(e)) | Err(e) => p.last_err = IoErrorTag::from_error(&e),
                },
                Err(IoErrorTag::TimedOut) if !expired => {
                    let timeout = p
                        .deadline
                        .map(|d| d.saturating_duration_since(Instant::now()));
                    IO_RETRY_PARK.with(|r| {
                        *r.borrow_mut() = Some(crate::io::IoParkRequest {
                            handle,
                            interest: Interest::Writable,
                            timeout,
                        });
                    });
                    p.sock = Some(sock);
                    PENDING_CONNECTS.with(|m| m.borrow_mut().insert(key, p));
                    return Some(None);
                }
                Err(e) => p.last_err = e,
            }
        }
        if expired {
            return Some(Some(Err(IoErrorTag::TimedOut)));
        }
        let Some(addr) = p.addrs.pop_front() else {
            return Some(Some(Err(p.last_err)));
        };
        #[cfg(any(unix, windows))]
        match crate::io::connect_start(addr) {
            Ok(sock) => p.sock = Some(sock),
            Err(e) => p.last_err = e,
        }
        // No non-blocking connect here yet: connect in place.
        #[cfg(not(any(unix, windows)))]
        {
            let attempt = match p.deadline {
                None => std::net::TcpStream::connect(addr),
                Some(d) => std::net::TcpStream::connect_timeout(
                    &addr,
                    d.saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                ),
            };
            match attempt.and_then(|s| s.set_nonblocking(true).map(|()| s)) {
                Ok(sock) => p.sock = Some(sock),
                Err(e) => p.last_err = IoErrorTag::from_error(&e),
            }
        }
    }
}

/// The native just run asked to wait for IO readiness and run again.
pub(crate) fn io_retry_parked() -> bool {
    IO_RETRY_PARK.with(|r| r.borrow().is_some())
}

/// The request behind [`io_retry_parked`] (clears it).
pub(crate) fn take_io_retry_park() -> Option<crate::io::IoParkRequest> {
    IO_RETRY_PARK.with(|r| r.borrow_mut().take())
}

/// A native parked the task on a thread object (its result is a dummy).
pub(crate) fn thread_parked() -> bool {
    THREAD_PARKED.with(|p| p.get())
}

/// The native just run parked the task on a thread object (clears the flag).
pub(crate) fn take_thread_parked() -> bool {
    THREAD_PARKED.with(|p| p.replace(false))
}

/// The scheduler rules every host that runs tasks shares (the runtime and the
/// native driver): ending and cancelling tasks, waiting for events.
impl crate::runtime::Runtime {
    /// No task is ready: block until IO readiness, a timer or another OS
    /// thread wakes one. `false` when nothing could ever wake a task.
    pub(crate) fn task_wait_events(&mut self) -> bool {
        self.task_wait_events_for(None)
    }

    /// [`Self::task_wait_events`], waiting at most `cap` (`Some(ZERO)`: look
    /// without blocking, as a frame does before it ends).
    pub(crate) fn task_wait_events_for(&mut self, cap: Option<std::time::Duration>) -> bool {
        // How often IO polling looks for wakes from other threads.
        const THREAD_SLICE: std::time::Duration = std::time::Duration::from_millis(2);
        // A `signal` stop: cancel every task once, so each unwinds from
        // its wait and runs its `defer`s (shielded ones finish first).
        if crate::task::stop_cancels_all(crate::thread::stopping(), self.sched.as_ref().is_some_and(|s| s.stop_cancelled)) {
            let s = self.sched.as_mut().expect("scheduler");
            s.stop_cancelled = true;
            // Children first, by id, the root last: they unwind before the
            // root leaves their scope.
            let mut ids: Vec<_> = s.tasks.keys().copied().collect();
            ids.sort_unstable_by_key(|&id| (id == crate::task::ROOT, id));
            for &id in &ids {
                self.task_request_cancel(id);
            }
            // The root task (never cancelled) and one cancel skips, the
            // current task, still wait: wake them, and their host call
            // unwinds as it returns (its call is poisoned).
            let s = self.sched.as_mut().expect("scheduler");
            for id in ids {
                let Some(rec) = s.tasks.get_mut(&id) else { continue };
                if !rec.stop_wakes() {
                    continue;
                }
                let block = rec.block.take();
                rec.timer_seq = None;
                rec.ready();
                rec.wake = Some(crate::task::cancel_wake(block));
                s.run_queue.push_back(id);
                s.drop_wait(id, block);
            }
            return true;
        }
        let s = self.sched.as_mut().expect("scheduler");
        if s.take_posted() {
            return true;
        }
        let deadline = s.next_deadline();
        let has_io = !s.io_waits.is_empty();
        let has_thread = !s.thread_waits.is_empty();
        if !has_io && !has_thread && deadline.is_none() {
            return false;
        }
        let mut timeout = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        if let Some(cap) = cap {
            timeout = Some(timeout.map_or(cap, |t| t.min(cap)));
        }
        if crate::thread::stop_armed() {
            // Look for a `signal` stop now and then (see above).
            const STOP_SLICE: std::time::Duration = std::time::Duration::from_millis(50);
            timeout = Some(timeout.map_or(STOP_SLICE, |t| t.min(STOP_SLICE)));
        }
        let reactor = std::sync::Arc::clone(&s.reactor);
        let waker = std::sync::Arc::clone(&s.waker);
        if has_io && has_thread {
            timeout = Some(timeout.map_or(THREAD_SLICE, |t| t.min(THREAD_SLICE)));
            self.reactor.help_local_once();
        }
        // This turn's I/O events: `task::park` settles them together, so
        // readiness that comes with a deadline wins over the timeout.
        let mut events = Vec::new();
        if has_io {
            // A deadline that has passed by the time the wait returns still
            // gets one look for readiness, so a ready wait never times out.
            if reactor.wait_any(timeout) == 0 && deadline.is_some_and(|d| d <= std::time::Instant::now()) {
                reactor.poll_once(None);
            }
            let s = self.sched.as_mut().expect("scheduler");
            for token in reactor.take_ready() {
                events.extend(s.io_event(token, crate::task_park::Event::Ready));
            }
        } else if has_thread {
            // The thread a task waits for may be a job queued on this very
            // worker: run queued jobs before sleeping.
            if !self.reactor.help_local_once() {
                waker.wait(timeout.map_or(THREAD_SLICE, |t| t.min(THREAD_SLICE)).into());
            }
        } else if let Some(t) = timeout {
            std::thread::sleep(t);
        }
        let s = self.sched.as_mut().expect("scheduler");
        let threads = s.take_posted_into(&mut events);
        let expired = s.expired_timers(std::time::Instant::now());
        s.settle_turn(events, &threads, &expired);
        true
    }

    /// Whether a frame's tasks wait only for the next frame now (#3516):
    /// some task waits on the frame condition.
    pub(crate) fn frame_waits(&self) -> bool {
        self.frames.is_some_and(|f| self.sched.as_ref().and_then(|s| s.cond_waits.get(&f.cond)).is_some_and(|w| !w.is_empty()))
    }

    /// End this frame: wake the root, which is the driver, with
    /// [`crate::task::STATUS_FRAME`].
    pub(crate) fn task_frame_end(&mut self) {
        use crate::task::{ROOT, STATUS_FRAME, TaskState, Wake};
        let s = self.sched.as_mut().expect("scheduler");
        if let Some(rec) = s.tasks.get_mut(&ROOT) {
            rec.state = TaskState::Blocked;
        }
        s.make_ready(ROOT, Wake::Status(STATUS_FRAME));
    }

    /// Every task waits on another: wake the root with a deadlock status
    /// (the `task` module panics on it).
    pub(crate) fn task_deadlock(&mut self) {
        use crate::task::{ROOT, STATUS_DEADLOCK, TaskState, Wake};
        let s = self.sched.as_mut().expect("scheduler");
        if let Some(rec) = s.tasks.get_mut(&ROOT) {
            rec.state = TaskState::Blocked;
        }
        s.make_ready(ROOT, Wake::Status(STATUS_DEADLOCK));
    }

    /// Task `id` stopped running (its frames are gone) as `state`. A panic
    /// fails its scope and cancels its siblings. The tasks of scopes it
    /// opened are cancelled; it finishes once they have.
    pub(crate) fn task_end(&mut self, id: crate::task::TaskId, state: crate::task::TaskState, panic: Option<String>) {
        use crate::task::TaskState;
        let s = self.sched.as_mut().expect("scheduler");
        let Some(rec) = s.tasks.get_mut(&id) else {
            return;
        };
        rec.state = TaskState::Ending;
        rec.ending = Some(state);
        let scope = rec.scope;
        let mut cancel = Vec::new();
        if let Some(msg) = panic {
            rec.panic = Some(msg.clone());
            if let Some(sc) = s.scopes.get_mut(&scope) {
                sc.failed.get_or_insert(msg);
                cancel.extend(sc.children.iter().copied().filter(|c| *c != id));
            }
        }
        for owned in s.scopes_owned_by(id) {
            if let Some(sc) = s.scopes.get_mut(&owned) {
                sc.closed = true;
                cancel.extend(sc.children.iter().copied());
            }
        }
        for c in cancel {
            self.task_request_cancel(c);
        }
        let s = self.sched.as_mut().expect("scheduler");
        if s.tasks.get(&id).is_some_and(|r| r.state == TaskState::Ending)
            && s.owned_children_finished(id)
        {
            s.finalize(id, state);
        }
    }

    /// Cancel task `id` (`t.cancel()`, a failing sibling, a deadline). A
    /// task that never ran is dropped; otherwise the cancel is delivered at
    /// its next suspension point (now, if it is suspended), once it has left
    /// every `shield`. Delivery unwinds the task, running its `defer`s; it
    /// then ends as cancelled. A task already unwinding is not cancelled again.
    /// What to do is the cancellation state machine's decision
    /// (`machine/coil/task_cancel.coil`); this does it.
    pub(crate) fn task_request_cancel(&mut self, id: crate::task::TaskId) {
        use crate::task::{Cancel, ROOT, REQUEST_DROP, REQUEST_MARK, REQUEST_WAKE, TaskState};
        let Some(s) = self.sched.as_mut() else {
            return;
        };
        let current = s.current;
        let Some(rec) = s.tasks.get_mut(&id) else {
            return;
        };
        match rec.cancel_request_action(id == ROOT, id == current) {
            REQUEST_DROP => {
                let coro = rec.coro;
                s.run_queue.retain(|t| *t != id);
                s.finalize(id, TaskState::Dropped);
                if let Some(c) = coro {
                    // Allocation counted each saved argument. Before the first
                    // resume no frame has taken those counts. Use the same slot
                    // walk as coroutine destruction, including repeated owners.
                    let mut args = Vec::new();
                    if !c.as_ref().started && self.heap.rc_counting() {
                        self.heap.rc_children(crate::memory::Object::Coroutine(c), &mut args);
                    }
                    crate::gen_fiber::finish(c);
                    // The saved stack is empty before any release. Use normal
                    // host-store retirement so callbacks wait for a safepoint.
                    for arg in args {
                        self.heap.rc_dec_word(common::Value::from(arg.addr()), common::WORD_UNKNOWN);
                    }
                }
            }
            action @ (REQUEST_MARK | REQUEST_WAKE) => {
                rec.notified_wait = None;
                rec.mir_wait = None;
                rec.withdraw_wait();
                #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                {
                    rec.below = None;
                }
                rec.cancel = Cancel::Requested;
                if action == REQUEST_WAKE {
                    let block = rec.block.take();
                    rec.timer_seq = None;
                    rec.ready();
                    rec.wake = Some(crate::task::cancel_wake(block));
                    s.run_queue.push_back(id);
                    s.drop_wait(id, block);
                }
            }
            // REQUEST_IGNORE
            _ => {}
        }
    }

    /// Task `id` has a cancel to deliver but its scopes still have running
    /// tasks: cancel those and block until they stop (so they unwind first).
    pub(crate) fn task_cancel_waits_for_children(&mut self, id: crate::task::TaskId) -> bool {
        use crate::task::{Block, TaskState};
        let s = self.sched.as_mut().expect("scheduler");
        let Some(rec) = s.tasks.get(&id) else {
            return false;
        };
        // Only scan the scope map if running children could change this
        // switch-in. The common, uncancelled case has no work to do.
        if !rec.cancel_waits_for_children(true) || s.owned_children_finished(id) {
            return false;
        }
        let children: Vec<_> = s
            .scopes
            .values()
            .filter(|sc| sc.owner == id)
            .flat_map(|sc| sc.children.iter().copied())
            .collect();
        for c in children {
            self.task_request_cancel(c);
        }
        let s = self.sched.as_mut().expect("scheduler");
        let children = !s.owned_children_finished(id);
        let rec = s.tasks.get_mut(&id).expect("task");
        if !rec.cancel_waits_for_children(children) {
            return false;
        }
        rec.state = TaskState::Blocked;
        rec.block = Some(Block::Cancel);
        true
    }

    /// The task just switched in has a cancel to deliver (the cancellation
    /// state machine's decision): mark it unwinding.
    pub(crate) fn task_take_cancel(&mut self) -> bool {
        use crate::task::Cancel;
        let s = self.sched.as_mut().expect("scheduler");
        let current = s.current;
        let rec = s.tasks.get_mut(&current).expect("current task");
        if !rec.cancel_unwinds_on_switch_in() {
            return false;
        }
        rec.cancel = Cancel::Unwinding;
        true
    }

    /// Forget the scheduler once no scope or task is left.
    pub(crate) fn task_drop_idle_scheduler(&mut self) {
        if self.sched.as_ref().is_some_and(|s| s.idle()) {
            self.task_drop_scheduler();
        }
    }

    /// Forget the scheduler: its removed records' coroutines lose the count
    /// each record held, since no safepoint will find them once it is gone.
    pub(crate) fn task_drop_scheduler(&mut self) {
        if let Some(s) = self.sched.take() {
            for coro in s.released {
                self.heap.rc_drop(common::Value::from(crate::memory::Object::Coroutine(coro).addr()));
            }
        }
    }

    /// Removed task records owe their coroutines a release
    /// ([`Scheduler::released`]), which the next safepoint makes.
    pub(crate) fn task_coros_released(&self) -> bool {
        self.sched.as_ref().is_some_and(|s| !s.released.is_empty())
    }

    pub(crate) fn task_string(&mut self, text: String) -> common::Value {
        let s = self.heap.alloc_string(text);
        common::Value::from(s.as_ptr() as *mut u8 as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scheduler packs a record's state into the cancellation tables as
    /// the Coil state machine decodes it (`machine/coil/task_cancel.coil`).
    #[test]
    fn cancel_tables_read_a_records_state() {
        let mut rec = TaskRec::new(None, 0);
        assert_eq!(rec.cancel_request_action(false, false), REQUEST_DROP, "never started");
        rec.started = true;
        assert_eq!(rec.cancel_request_action(false, false), REQUEST_MARK, "ready");
        assert_eq!(rec.cancel_request_action(true, false), cancel_table::REQUEST_IGNORE, "root");
        rec.state = TaskState::Blocked;
        assert_eq!(rec.cancel_request_action(false, false), REQUEST_WAKE, "blocked");
        assert_eq!(rec.cancel_request_action(false, true), REQUEST_MARK, "current");
        rec.shield = 2;
        assert_eq!(rec.cancel_request_action(false, false), REQUEST_MARK, "shielded");
        rec.shield = 0;
        for done in [TaskState::Done, TaskState::Failed, TaskState::Dropped, TaskState::Ending] {
            rec.state = done;
            assert_eq!(rec.cancel_request_action(false, false), cancel_table::REQUEST_IGNORE, "{done:?}");
        }
        rec.state = TaskState::Blocked;
        rec.cancel = Cancel::Requested;
        assert_eq!(rec.cancel_request_action(false, false), cancel_table::REQUEST_IGNORE, "cancelled");
        assert!(rec.cancel_unwinds_on_switch_in());
        rec.shield = 1;
        assert!(!rec.cancel_unwinds_on_switch_in());
        rec.shield = 0;
        rec.cancel = Cancel::Unwinding;
        assert!(!rec.cancel_unwinds_on_switch_in());
        assert!(matches!(cancel_wake(Some(Block::Thread(3))), Wake::Retry));
        assert!(matches!(cancel_wake(Some(Block::IoRetry(crate::io_reactor::WaitToken(1)))), Wake::Retry));
        assert!(matches!(cancel_wake(Some(Block::Sleep)), Wake::Unit));
        assert!(matches!(cancel_wake(Some(Block::Cond(1))), Wake::Unit));
        rec.cancel = Cancel::Requested;
        assert!(rec.cancel_on_shield_exit(false, true));
        assert!(!rec.cancel_on_shield_exit(true, true), "root");
        assert!(!rec.cancel_on_shield_exit(false, false), "cannot switch");
        assert!(rec.cancel_waits_for_children(true));
        assert!(!rec.cancel_waits_for_children(false));
        rec.shield = 1;
        assert!(!rec.cancel_on_shield_exit(false, true), "still shielded");
        assert!(!rec.cancel_waits_for_children(true), "shielded");
        rec.shield = 0;
        rec.state = TaskState::Blocked;
        rec.block = Some(Block::Sleep);
        assert!(rec.stop_wakes());
        rec.block = Some(Block::Cancel);
        assert!(!rec.stop_wakes(), "waits for its children");
        rec.state = TaskState::Ready;
        rec.block = None;
        assert!(!rec.stop_wakes(), "ready");
        assert!(stop_cancels_all(true, false));
        assert!(!stop_cancels_all(true, true));
        assert!(!stop_cancels_all(false, false));
        assert_eq!(body_end(Cancel::None, false, false), TaskState::Done);
        assert_eq!(body_end(Cancel::Unwinding, true, false), TaskState::Dropped);
        assert_eq!(body_end(Cancel::Unwinding, true, true), TaskState::Failed);
        assert_eq!(body_end(Cancel::None, true, false), TaskState::Failed);
    }
    use std::sync::Arc;

    /// A child task record with no coroutine, as `add_task` makes one.
    fn add_bare_task(s: &mut Scheduler, scope: ScopeId) -> TaskId {
        s.add_record(TaskRec::new(None, scope))
    }

    #[test]
    fn joined_task_completion_never_reuses_a_parked_receipt() {
        for cancel in [false, true] {
            let mut rt = crate::runtime::Runtime::new();
            let s = rt.sched.insert(Box::new(Scheduler::new()));
            let scope = s.open_scope();
            let target = add_bare_task(s, scope);
            let id = add_bare_task(s, scope);
            s.tasks.get_mut(&target).unwrap().joiners.push(id);
            let rec = s.tasks.get_mut(&id).unwrap();
            rec.started = true;
            rec.state = TaskState::Blocked;
            rec.block = Some(Block::Join(target));
            rec.mir_wait = Some(MirWait {
                task: id, queue: WaitQueue::Join(target), coroutine: 0, generation: std::num::NonZeroUsize::MIN,
            });
            if cancel {
                rt.task_request_cancel(id);
                let s = rt.sched.as_ref().unwrap();
                assert!(s.tasks[&id].mir_wait.is_none());
                assert_eq!(s.tasks[&target].joiners, [id]);
            }
            let s = rt.sched.as_mut().unwrap();
            s.finalize(target, TaskState::Done);
            assert!(s.tasks[&id].mir_wait.is_none());
            assert_eq!(s.run_queue.iter().copied().collect::<Vec<_>>(), [id]);
            if cancel {
                assert!(matches!(s.tasks[&id].wake, Some(Wake::Unit)));
            } else {
                assert!(matches!(s.tasks[&id].wake, Some(Wake::Status(STATUS_OK))));
            }
        }
    }

    #[test]
    fn only_direct_signal_transfers_a_mir_receipt_until_cancel() {
        for cancel in [false, true] {
            let mut rt = crate::runtime::Runtime::new();
            let s = rt.sched.insert(Box::new(Scheduler::new()));
            let scope = s.open_scope();
            let a = add_bare_task(s, scope);
            let b = add_bare_task(s, scope);
            s.run_queue.clear();
            for (id, key) in [(a, 1), (b, 2)] {
                let rec = s.tasks.get_mut(&id).unwrap();
                rec.started = true;
                rec.state = TaskState::Blocked;
                rec.block = Some(Block::Cond(key));
                rec.mir_wait = Some(MirWait {
                    task: id, queue: WaitQueue::Condition(key), coroutine: 0, generation: std::num::NonZeroUsize::MIN,
                });
                s.cond_waits.insert(key, vec![id]);
            }
            if cancel {
                rt.task_request_cancel(a);
            } else {
                s.notify_cond(1, |_| panic!("no native view"));
            }
            if !cancel {
                let wait = rt.sched.as_ref().unwrap().tasks[&a].mir_wait.unwrap();
                assert!(wait.queue == WaitQueue::Notified);
                assert_eq!(wait.generation, std::num::NonZeroUsize::MIN);
                rt.task_request_cancel(a);
            }
            let s = rt.sched.as_mut().unwrap();
            assert!(s.tasks[&a].mir_wait.is_none());
            assert!(s.tasks[&b].mir_wait.is_some());
            // Even an identical scalar is insufficient without the
            // checked condition transition.
            s.make_ready(b, Wake::Status(STATUS_OK));
            assert!(s.tasks[&b].mir_wait.is_none());
        }
    }

    #[test]
    fn condition_wait_lends_only_until_signal_or_cancel() {
        for cancel in [false, true] {
            let mut rt = crate::runtime::Runtime::new();
            let s = rt.sched.insert(Box::new(Scheduler::new()));
            let scope = s.open_scope();
            let id = add_bare_task(s, scope);
            s.run_queue.clear();
            let rec = s.tasks.get_mut(&id).unwrap();
            rec.started = true;
            rec.state = TaskState::Blocked;
            rec.block = Some(Block::Sleep);
            rec.publish_wait(true);
            assert!(!rec.wait_published);
            rec.block = Some(Block::Cond(1));
            rec.publish_wait(false);
            assert!(!rec.wait_published);
            rec.publish_wait(true);
            assert!(rec.wait_published);
            s.cond_waits.insert(1, vec![id]);
            if cancel {
                rt.task_request_cancel(id);
            } else {
                s.notify_cond(1, |task| { assert_eq!(task, id); std::num::NonZeroUsize::new(64) });
            }
            let rec = &rt.sched.as_ref().unwrap().tasks[&id];
            assert_eq!(rec.state, TaskState::Ready);
            assert!(!rec.wait_published);
            assert_eq!(rec.notified_wait.map(|n| n.get()), (!cancel).then_some(64));
            rt.task_request_cancel(id);
            assert!(rt.sched.as_ref().unwrap().tasks[&id].notified_wait.is_none());
        }
    }

    #[test]
    fn finishing_a_task_does_not_scan_its_finished_siblings() {
        // coil-lang#2135: each finish rescanned every child of the scope, so
        // N spawn + join pairs in one scope cost O(N^2).
        let mut s = Scheduler::new();
        let scope = s.open_scope();
        let n = 20_000;
        let start = std::time::Instant::now();
        for _ in 0..n {
            let id = add_bare_task(&mut s, scope);
            assert!(!s.children_finished(scope));
            s.finalize(id, TaskState::Done);
            assert!(s.children_finished(scope));
        }
        let elapsed = start.elapsed();
        assert_eq!(s.live, 0);
        // Linear work takes milliseconds even in a debug build; the old
        // quadratic scan took minutes.
        assert!(elapsed < std::time::Duration::from_secs(5), "{n} spawn + finish took {elapsed:?}");
    }

    /// A close ends a parked IO wait once, with `AlreadyClosed`; a token
    /// the scheduler no longer holds (timed out first, or delivered) wakes
    /// nobody, and a task parked again holds only its new token.
    #[test]
    fn a_closed_wait_wakes_its_task_once() {
        use crate::io::IoErrorTag;
        use crate::io_reactor::Interest;
        let mut s = Scheduler::new();
        let scope = s.open_scope();
        let handle = crate::io_handle::WaitHandle::from_raw_number(7).expect("descriptor");
        let park = |s: &mut Scheduler, id: TaskId| {
            let token = s.reactor.register_wait(handle, Interest::Readable);
            s.park_io(id, token, None, false);
            let rec = s.tasks.get_mut(&id).unwrap();
            rec.started = true;
            rec.state = TaskState::Blocked;
            rec.block = Some(Block::Io(token, Default::default()));
            token
        };
        let a = add_bare_task(&mut s, scope);
        let old = park(&mut s, a);
        // Its wait timed out first: forgotten, then parked again.
        s.drop_wait(a, Some(Block::Io(old, Default::default())));
        let fresh = park(&mut s, a);
        assert_ne!(old, fresh, "tokens are fresh per wait");
        // A late close report for the old token wakes nobody.
        s.waker.post_closed(vec![old]);
        assert!(!s.take_posted());
        assert_eq!(s.tasks[&a].block, Some(Block::Io(fresh, Default::default())));
        // The close of the handle ends the fresh wait, once.
        s.waker.post_closed(s.reactor.cancel_waits_for(handle));
        assert!(s.take_posted());
        assert!(matches!(s.tasks[&a].wake, Some(Wake::Io(Err(IoErrorTag::AlreadyClosed), _))));
        assert!(s.io_waits.is_empty());
        assert_eq!(s.parks.live(), 0);
        s.waker.post_closed(vec![fresh]);
        assert!(!s.take_posted(), "delivered once");
        assert_eq!(s.run_queue.iter().filter(|t| **t == a).count(), 1);
    }

    #[test]
    fn a_scope_counts_only_its_unfinished_children() {
        let mut s = Scheduler::new();
        let a = s.open_scope();
        let b = s.open_scope();
        let a1 = add_bare_task(&mut s, a);
        let a2 = add_bare_task(&mut s, a);
        let b1 = add_bare_task(&mut s, b);
        s.finalize(a1, TaskState::Failed);
        assert!(!s.children_finished(a));
        assert!(!s.children_finished(b));
        s.finalize(b1, TaskState::Dropped);
        assert!(s.children_finished(b));
        assert!(!s.owned_children_finished(ROOT));
        s.finalize(a2, TaskState::Done);
        assert!(s.children_finished(a));
        assert!(s.owned_children_finished(ROOT));
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn connect_in_task_parks_then_returns_the_stream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = i64::from(listener.local_addr().expect("addr").port());
        let waker = Arc::new(TaskWaker::default());
        set_task_waiter(Some((Arc::clone(&waker), 5, 7)));
        let stream = loop {
            match connect_in_task("127.0.0.1", port, 0) {
                Some(Some(r)) => break r.expect("connect"),
                Some(None) => {
                    let req = take_io_retry_park().expect("parked on the socket");
                    assert_eq!(req.interest, crate::io_reactor::Interest::Writable);
                    crate::io::reactor_wait_fd(
                        req.handle,
                        req.interest,
                        Some(std::time::Duration::from_secs(5)),
                    )
                    .expect("writable");
                }
                None => panic!("a task waiter is set"),
            }
        };
        set_task_waiter(None);
        assert_eq!(
            stream.peer_addr().expect("peer").port(),
            listener.local_addr().expect("addr").port()
        );
        assert!(PENDING_CONNECTS.with(|m| m.borrow().is_empty()));
        assert!(connect_in_task("127.0.0.1", port, 0).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn connect_in_task_looks_up_a_name_off_the_vm_thread() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = i64::from(listener.local_addr().expect("addr").port());
        let waker = Arc::new(TaskWaker::default());
        let mut lookup_waits = 0;
        set_task_waiter(Some((Arc::clone(&waker), 9, 11)));
        let stream = loop {
            match connect_in_task("localhost", port, 5000) {
                Some(Some(r)) => break r.expect("connect"),
                Some(None) if take_thread_parked() => {
                    // The resolver thread posts the key once the lookup is done.
                    lookup_waits += 1;
                    waker.wait(Some(std::time::Duration::from_secs(5)));
                    assert_eq!(waker.take(), vec![9]);
                }
                Some(None) => {
                    let req = take_io_retry_park().expect("parked on the socket");
                    let _ = crate::io::reactor_wait_fd(req.handle, req.interest, req.timeout);
                }
                None => panic!("a task waiter is set"),
            }
        };
        set_task_waiter(None);
        // `localhost` comes from the hosts file, so a resolver thread that is
        // already running can answer before the task would park on it.
        assert!(lookup_waits <= 1, "parked {lookup_waits} times on one lookup");
        let threads = RESOLVER.get().map_or(0, |r| r.queue.lock().unwrap_or_else(|e| e.into_inner()).threads);
        assert!(threads > 0, "the lookup ran on a resolver thread");
        assert_eq!(
            stream.peer_addr().expect("peer").port(),
            listener.local_addr().expect("addr").port()
        );
        assert!(PENDING_CONNECTS.with(|m| m.borrow().is_empty()));
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn connect_in_task_reports_a_refused_connect() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            i64::from(l.local_addr().expect("addr").port())
        };
        let waker = Arc::new(TaskWaker::default());
        set_task_waiter(Some((Arc::clone(&waker), 5, 8)));
        // Windows retries a refused SYN for about two seconds before it
        // reports the refusal, so the deadline leaves room for that.
        let r = loop {
            match connect_in_task("127.0.0.1", port, 10_000) {
                Some(Some(r)) => break r,
                Some(None) => {
                    let req = take_io_retry_park().expect("parked on the socket");
                    let _ = crate::io::reactor_wait_fd(req.handle, req.interest, req.timeout);
                }
                None => panic!("a task waiter is set"),
            }
        };
        set_task_waiter(None);
        // Refused has no own tag.
        assert_eq!(r.err(), Some(crate::io::IoErrorTag::Other));
        assert!(PENDING_CONNECTS.with(|m| m.borrow().is_empty()));
    }
}
