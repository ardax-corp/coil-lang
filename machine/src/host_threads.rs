//! Who starts the runtime's OS threads, and how many workers there are
//! (docs/internals/embedding.md, phase 5).
//!
//! By default the reactor starts its workers, spares and resolver threads
//! with `std::thread`. A host with a job system of its own sets a
//! [`ThreadStarter`] before its first runtime: each thread the runtime needs
//! is then one call to it, which must run `entry(arg)` on a new thread of its
//! own and return. A host that wants none sets the worker count to 0: the
//! runtime then runs as a target without threads does (a spawned thread runs
//! when it is joined, auto-par runs on the calling thread).

use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// No OS threads on this target: wasm without threads (only
/// wasm32-wasip1-threads has them, `coil_wasm_threads` from build.rs).
const TARGET_NO_THREADS: bool = cfg!(all(target_family = "wasm", not(coil_wasm_threads)));

/// The host asked for no worker threads ([`set_worker_threads`] with 0).
static HOST_NO_THREADS: AtomicBool = AtomicBool::new(false);

/// The facts the thread policy decides by ([`crate::thread_policy`]):
/// whether the target can start OS threads, and whether the host left the
/// workers on.
#[inline]
pub(crate) fn thread_facts() -> (bool, bool) {
    (!TARGET_NO_THREADS, !HOST_NO_THREADS.load(Ordering::Relaxed))
}

/// Whether this process starts no worker threads (the policy's `POOL`):
/// the target has none, or the host asked for none.
#[inline]
pub(crate) fn no_threads() -> bool {
    let (target, host) = thread_facts();
    !crate::thread_policy::pool(target, host)
}

/// Set the worker count of every runtime this process starts: 1 to 512, or
/// 0 for none. False once a runtime has read it (set it before the first
/// runtime), or when it was set already.
pub fn set_worker_threads(n: usize) -> bool {
    if !crate::thread::set_host_worker_threads(n) {
        return false;
    }
    // The host's request is a fact the wait policy reads
    // ([`thread_facts`]); the plan itself is Coil's.
    HOST_NO_THREADS.store(n == 0, Ordering::Relaxed);
    true
}

/// The host's thread start: run `entry(arg)` on a new thread and return 0,
/// or return non-zero when it cannot. `name` (NUL-terminated, valid during
/// the call) and `stack` (bytes the thread wants) are hints.
pub type StartThreadFn = unsafe extern "C" fn(
    entry: unsafe extern "C" fn(*mut c_void),
    arg: *mut c_void,
    name: *const c_char,
    stack: usize,
    user: *mut c_void,
) -> i32;

/// A host's thread start and the pointer it gets back.
pub struct ThreadStarter {
    pub start: StartThreadFn,
    pub user: *mut c_void,
}

// The host promises its start function may be called from any thread.
unsafe impl Send for ThreadStarter {}
unsafe impl Sync for ThreadStarter {}

static STARTER: OnceLock<ThreadStarter> = OnceLock::new();

/// Start every later runtime thread with `s`. False when one was set
/// already. Set it before the first runtime: threads already started stay
/// where they are.
pub fn set_thread_starter(s: ThreadStarter) -> bool {
    STARTER.set(s).is_ok()
}

/// A started thread, to wait for.
pub(crate) enum Joiner {
    Os(std::thread::JoinHandle<()>),
    Host(Arc<Done>),
}

#[derive(Default)]
pub(crate) struct Done {
    done: Mutex<bool>,
    cvar: Condvar,
}

impl Joiner {
    /// Wait until the thread's work has returned.
    pub(crate) fn join(self) {
        match self {
            Joiner::Os(h) => {
                let _ = h.join();
            }
            Joiner::Host(d) => {
                let mut g = d.done.lock().unwrap_or_else(|e| e.into_inner());
                while !*g {
                    g = d.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

struct HostJob {
    work: Box<dyn FnOnce() + Send>,
    done: Arc<Done>,
}

unsafe extern "C" fn run_host_job(arg: *mut c_void) {
    // SAFETY: `spawn` made `arg` from a `Box<HostJob>` and gives it away once.
    let job = unsafe { Box::from_raw(arg.cast::<HostJob>()) };
    let HostJob { work, done } = *job;
    // A panic must not unwind into the host's frames.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
        eprintln!("coil: a runtime thread panicked");
    }
    *done.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
    done.cvar.notify_all();
}

/// What each thread the runtime starts itself runs first
/// ([`set_thread_start`]).
static THREAD_START: OnceLock<fn()> = OnceLock::new();

/// Run `f` first on every thread the runtime starts from here on, unless the
/// host starts them. The first call wins.
pub fn set_thread_start(f: fn()) {
    let _ = THREAD_START.set(f);
}

/// Start `work` on a new thread: the host's, when it set a starter.
pub(crate) fn spawn(name: &str, stack: usize, work: impl FnOnce() + Send + 'static) -> std::io::Result<Joiner> {
    let Some(s) = STARTER.get() else {
        return std::thread::Builder::new()
            .name(name.to_string())
            .stack_size(stack)
            .spawn(move || {
                if let Some(f) = THREAD_START.get() {
                    f();
                }
                work()
            })
            .map(Joiner::Os);
    };
    let done = Arc::new(Done::default());
    let arg = Box::into_raw(Box::new(HostJob { work: Box::new(work), done: Arc::clone(&done) })).cast::<c_void>();
    let cname = CString::new(name).unwrap_or_default();
    // SAFETY: the host's start function, as its setter promised.
    let rc = unsafe { (s.start)(run_host_job, arg, cname.as_ptr(), stack, s.user) };
    if rc != 0 {
        // SAFETY: the host did not take `arg`: it is still ours to free.
        drop(unsafe { Box::from_raw(arg.cast::<HostJob>()) });
        return Err(std::io::Error::other(format!("the host could not start a thread ({rc})")));
    }
    Ok(Joiner::Host(done))
}
