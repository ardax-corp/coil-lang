//! Process signals for Coil code: the runtime core under the `signal`
//! module.
//!
//! No Coil code ever runs in signal context. On Unix the installed handler
//! only bumps a per-signal counter and writes the signal number to a
//! non-blocking, close-on-exec self-pipe; one runtime thread (the *signal
//! thread*, started by the first [`register`]) reads the pipe and runs the
//! registered callbacks for each signal, in registration order, one signal
//! at a time. On Windows the console control handler already runs on a
//! thread of its own; it hands the event to the same signal thread.
//!
//! A signal with no registration keeps (or gets back) the disposition it
//! had before the first registration, so a program that registers nothing
//! behaves as if this module did not exist. `io::tty`'s own handlers (raw
//! mode restore, `SIGWINCH`) count as the runtime's: a registration
//! replaces them while it lasts and puts them back after. A handler that
//! anything else installed (a host embedding Coil) is left alone:
//! [`register`] fails with [`SignalFail::InUse`]. A host that wants Coil to
//! see such a signal declares it [`forward`]ed and hands each arrival to
//! [`deliver`] (`coil_signal_forward` / `coil_signal_deliver`).
//!
//! In a process that embeds Coil ([`set_hosted`]) a handler's stop unwinds
//! the Coil calls but never ends the process: the host reads
//! [`stop_status`] and decides.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The callback a registration runs on the signal thread, with the signal
/// number.
pub type Callback = Arc<dyn Fn(i32) + Send + Sync>;

/// Why a signal cannot be registered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SignalFail {
    /// `SIGKILL`, `SIGSTOP`, or a fault signal the runtime itself needs.
    Forbidden,
    /// The platform has no such signal (or none at all).
    Unsupported,
    /// Another handler (not the runtime's) owns it.
    InUse,
}

/// A registration, as [`register`] returns it; [`unregister`] takes it.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Token(u64);

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Signal numbers [`forward`] and [`deliver`] take: below this.
const SIG_SLOTS: usize = 65;

/// Signals the host forwards with [`deliver`]: a registration installs no
/// OS handler for them.
static FORWARDED: [AtomicBool; SIG_SLOTS] = [const { AtomicBool::new(false) }; SIG_SLOTS];

/// Signals with a registration, for [`deliver`], which may run in a signal
/// handler and so takes no lock. Written under the registry lock.
static REGISTERED: [AtomicBool; SIG_SLOTS] = [const { AtomicBool::new(false) }; SIG_SLOTS];

/// A host embeds the runtime: a stop never ends the process.
static HOSTED: AtomicBool = AtomicBool::new(false);

fn slot(sig: i32) -> Option<usize> {
    usize::try_from(sig).ok().filter(|&s| s < SIG_SLOTS)
}

struct Registry {
    /// Callbacks per signal, in registration order.
    by_signal: BTreeMap<i32, Vec<(Token, Callback)>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| {
        Mutex::new(Registry {
            by_signal: BTreeMap::new(),
        })
    })
}

/// Run `callback` on the signal thread each time `sig` arrives. The first
/// registration of a signal installs the runtime's handler for it.
pub fn register(sig: i32, callback: Callback) -> Result<Token, SignalFail> {
    os::check(sig)?;
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let first = !reg.by_signal.contains_key(&sig);
    if first {
        os::start_thread();
        if !forwarded(sig) {
            os::install(sig)?;
        }
    }
    let token = Token(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    reg.by_signal
        .entry(sig)
        .or_default()
        .push((token, callback));
    if let Some(i) = slot(sig) {
        REGISTERED[i].store(true, Ordering::SeqCst);
    }
    Ok(token)
}

/// Drop a registration. The last one for its signal gives the signal back
/// the disposition it had before. An unknown token is ignored.
pub fn unregister(token: Token) {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut emptied = None;
    for (sig, list) in reg.by_signal.iter_mut() {
        if let Some(i) = list.iter().position(|(t, _)| *t == token) {
            list.remove(i);
            if list.is_empty() {
                emptied = Some(*sig);
            }
            break;
        }
    }
    if let Some(sig) = emptied {
        reg.by_signal.remove(&sig);
        if let Some(i) = slot(sig) {
            REGISTERED[i].store(false, Ordering::SeqCst);
        }
        os::uninstall(sig);
    }
}

fn forwarded(sig: i32) -> bool {
    slot(sig).is_some_and(|i| FORWARDED[i].load(Ordering::SeqCst))
}

/// The host forwards `sig` itself with [`deliver`]: a registration for it
/// installs no OS handler, so one the host installed is never `InUse`. A
/// registration that already installed the runtime's handler gives it up.
pub fn forward(sig: i32) -> Result<(), SignalFail> {
    os::check(sig)?;
    let i = slot(sig).ok_or(SignalFail::Unsupported)?;
    let _reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    if !FORWARDED[i].swap(true, Ordering::SeqCst) {
        // Gives back what was there before the runtime's handler, if any.
        os::uninstall(sig);
    }
    Ok(())
}

/// Hand `sig` to its registrations as if the OS had delivered it: whether
/// any exists. Async-signal-safe on Unix (atomics and a pipe write), so a
/// host may call it from its own signal handler.
pub fn deliver(sig: i32) -> bool {
    if !slot(sig).is_some_and(|i| REGISTERED[i].load(Ordering::SeqCst)) {
        return false;
    }
    os::deliver(sig);
    true
}

/// Drop every registration of `sig`, then have the OS ignore it (`ignore`)
/// or give it its default action. A signal the host forwards keeps the
/// disposition the host gave it; one the host installed a handler for is
/// `InUse`. `io::tty`'s raw-mode restore counts as the default.
pub fn set_disposition(sig: i32, ignore: bool) -> Result<(), SignalFail> {
    os::check(sig)?;
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    if reg.by_signal.remove(&sig).is_some() {
        if let Some(i) = slot(sig) {
            REGISTERED[i].store(false, Ordering::SeqCst);
        }
        os::uninstall(sig);
    }
    if forwarded(sig) {
        return Ok(());
    }
    os::set_disposition(sig, ignore)
}

/// A host embeds the runtime (`machine::Embedded`): from now on a stop
/// unwinds the Coil calls and leaves ending the process to the host.
pub fn set_hosted() {
    HOSTED.store(true, Ordering::SeqCst);
}

/// The exit status a handler's stop asked for: its `Exit` code, or
/// `128 + n` for `Default` on signal `n`. `None` while no handler asked.
pub fn stop_status() -> Option<i32> {
    STOP.lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|s| match s {
            Stop::Exit(code) => code,
            Stop::Default(sig) => 128 + sig,
        })
}

/// Whether any registration exists for `sig`.
pub fn is_registered(sig: i32) -> bool {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .by_signal
        .contains_key(&sig)
}

/// How many times `sig` has arrived while the runtime's handler was
/// installed (deliveries the OS merged count once).
pub fn count(sig: i32) -> u64 {
    os::count(sig)
}

/// Run the callbacks registered for `sig` (on the signal thread). The list
/// is copied first, so a callback may register or unregister.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn dispatch(sig: i32) {
    let callbacks: Vec<Callback> = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.by_signal
            .get(&sig)
            .map(|l| l.iter().map(|(_, c)| c.clone()).collect())
            .unwrap_or_default()
    };
    for cb in callbacks {
        // A panicking callback must not take the signal thread down.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(sig)));
    }
}

/// Spawn the signal thread running `next` until it returns `None`.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn spawn_signal_thread(next: impl FnMut() -> Option<i32> + Send + 'static) {
    let mut next = next;
    // Handlers run Coil code here: a worker's stack.
    let _ = std::thread::Builder::new()
        .name("coil-signals".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            while let Some(sig) = next() {
                dispatch(sig);
            }
        });
}

// ---- The `signal` module's natives ----

/// How a handler's action ends the program once every Coil call unwound.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Stop {
    /// `Action::Exit(code)`.
    Exit(i32),
    /// `Action::Default`: the signal again, with its default disposition.
    Default(i32),
}

static STOP: Mutex<Option<Stop>> = Mutex::new(None);

/// A handler asked the program to stop: note how it ends, then unwind
/// every Coil call so `defer`s run ([`crate::thread::stop_calls`]). The
/// end comes from [`finish_stop`], after `main` returned and its threads
/// were joined. A second request (another signal while unwinding) ends the
/// process at once.
fn request_stop(stop: Stop) {
    {
        let mut s = STOP.lock().unwrap_or_else(|e| e.into_inner());
        if s.is_some() {
            if HOSTED.load(Ordering::SeqCst) {
                return;
            }
            drop(s);
            end(stop);
        }
        *s = Some(stop);
    }
    crate::thread::stop_calls();
}

/// End the process as `stop` says.
fn end(stop: Stop) -> ! {
    use std::io::Write;
    crate::process::stop_tied_children();
    crate::io::flush_open_captures();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    match stop {
        Stop::Exit(code) => std::process::exit(code),
        Stop::Default(sig) => {
            os::reraise(sig);
            // Its default is to ignore it: end as a shell reports a signal.
            std::process::exit(128 + sig)
        }
    }
}

/// After `main` returned and its threads were joined: end the process as
/// a handler's stop asked. Returns when no handler asked.
pub(crate) fn finish_stop() {
    let stop = *STOP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(stop) = stop {
        end(stop);
    }
}

/// `signal_on(sig, handler) -> int`: run the Coil `fn(int) -> int`
/// `handler` on the signal thread each time `sig` arrives, and act on its
/// result (`common::SIGNAL_ACTION_*`, or an exit code). The handler's
/// token, or a negative `common::SIGNAL_FAIL_*`.
pub fn host_signal_on(heap: &mut crate::memory::Heap, args: &[common::Value]) -> common::Value {
    let fail = |f: SignalFail| {
        common::Value::from(match f {
            SignalFail::Forbidden => common::SIGNAL_FAIL_FORBIDDEN,
            SignalFail::Unsupported => common::SIGNAL_FAIL_UNSUPPORTED,
            SignalFail::InUse => common::SIGNAL_FAIL_IN_USE,
        })
    };
    let (Some(sig), Some(f)) = (args.first(), args.get(1)) else {
        return fail(SignalFail::Unsupported);
    };
    let Ok(sig) = i32::try_from(sig.as_int()) else {
        return fail(SignalFail::Unsupported);
    };
    if let Err(e) = os::check(sig) {
        return fail(e);
    }
    let Ok(handler) = crate::thread::callback_from_value(heap, *f) else {
        return fail(SignalFail::Unsupported);
    };
    crate::thread::arm_stop();
    let callback: Callback = Arc::new(move |sig| {
        // A signal while the program unwinds for an earlier one: the user
        // insists, so the process ends now, as the signal would end it.
        if crate::thread::stopping() {
            if HOSTED.load(Ordering::SeqCst) {
                return; // the host decides how its process ends
            }
            end(Stop::Default(sig));
        }
        match handler(i64::from(sig)) {
            Some(common::SIGNAL_ACTION_CONTINUE) => {}
            Some(code) if code >= 0 => request_stop(Stop::Exit(code as i32)),
            // `Default`, or a handler that panicked.
            _ => request_stop(Stop::Default(sig)),
        }
    });
    match register(sig, callback) {
        Ok(Token(t)) => common::Value::from(t as i64),
        Err(e) => fail(e),
    }
}

/// `signal_remove(token)`: drop the handler [`host_signal_on`] returned.
pub fn host_signal_remove(
    _heap: &mut crate::memory::Heap,
    args: &[common::Value],
) -> common::Value {
    if let Some(t) = args.first().and_then(|v| u64::try_from(v.as_int()).ok()) {
        unregister(Token(t));
    }
    common::Value::default()
}

/// `signal_disposition(sig, ignore) -> int`: [`set_disposition`]; 0 or a
/// negative `common::SIGNAL_FAIL_*`.
pub fn host_signal_disposition(
    _heap: &mut crate::memory::Heap,
    args: &[common::Value],
) -> common::Value {
    let sig = args.first().and_then(|v| i32::try_from(v.as_int()).ok());
    let ignore = args.get(1).is_some_and(|v| v.as_bool());
    let out = match sig.map_or(Err(SignalFail::Unsupported), |s| set_disposition(s, ignore)) {
        Ok(()) => 0,
        Err(SignalFail::Forbidden) => common::SIGNAL_FAIL_FORBIDDEN,
        Err(SignalFail::Unsupported) => common::SIGNAL_FAIL_UNSUPPORTED,
        Err(SignalFail::InUse) => common::SIGNAL_FAIL_IN_USE,
    };
    common::Value::from(out)
}

/// `signal_stopping() -> bool`: whether a handler asked the program to stop.
pub fn host_signal_stopping(
    _heap: &mut crate::memory::Heap,
    _args: &[common::Value],
) -> common::Value {
    common::Value::from(crate::thread::stopping())
}

/// `signal_number(kind) -> int`: this platform's number for the
/// `signal::Signal` variant at index `kind`, or -1.
pub fn host_signal_number(
    _heap: &mut crate::memory::Heap,
    args: &[common::Value],
) -> common::Value {
    let kind = args.first().map_or(-1, |v| v.as_int());
    common::Value::from(
        usize::try_from(kind)
            .ok()
            .and_then(|k| os::KIND_NUMBERS.get(k).copied())
            .map_or(-1, i64::from),
    )
}

/// The host wiring of the `signal` natives, after `#[realtime]`'s
/// (archive 8.45).
pub const SIGNAL_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::SIGNAL_ON_NATIVE, 2, host_signal_on),
    (common::SIGNAL_REMOVE_NATIVE, 1, host_signal_remove),
    (common::SIGNAL_STOPPING_NATIVE, 0, host_signal_stopping),
    (common::SIGNAL_NUMBER_NATIVE, 1, host_signal_number),
    (
        common::SIGNAL_DISPOSITION_NATIVE,
        2,
        host_signal_disposition,
    ),
];

#[cfg(unix)]
mod os {
    /// The `signal::Signal` variants' numbers, by variant index.
    pub const KIND_NUMBERS: [i32; 11] = [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGWINCH,
        libc::SIGCHLD,
        libc::SIGPIPE,
        libc::SIGALRM,
        libc::SIGCONT,
    ];
    use super::SignalFail;
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

    /// Highest signal number tracked (Linux real-time signals end at 64).
    const MAX_SIG: usize = 65;

    static COUNTS: [AtomicU64; MAX_SIG] = [const { AtomicU64::new(0) }; MAX_SIG];
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
    static READ_FD: AtomicI32 = AtomicI32::new(-1);
    static START: Once = Once::new();

    /// The action each signal had before the first registration, kept
    /// until the last one is dropped. Guarded by the registry lock.
    struct Saved(std::cell::UnsafeCell<[Option<libc::sigaction>; MAX_SIG]>);
    // SAFETY: only read and written under the registry mutex.
    unsafe impl Sync for Saved {}
    static SAVED: Saved = Saved(std::cell::UnsafeCell::new([None; MAX_SIG]));

    pub fn check(sig: i32) -> Result<(), SignalFail> {
        if sig <= 0 || sig as usize >= MAX_SIG {
            return Err(SignalFail::Unsupported);
        }
        let forbidden = [
            libc::SIGKILL,
            libc::SIGSTOP,
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGFPE,
            libc::SIGILL,
            libc::SIGTRAP,
        ];
        if forbidden.contains(&sig) {
            return Err(SignalFail::Forbidden);
        }
        // SAFETY: querying the current action changes nothing.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } != 0 {
            return Err(SignalFail::Unsupported);
        }
        Ok(())
    }

    extern "C" fn on_signal(sig: libc::c_int) {
        // Async-signal-safe only: atomics and `write`.
        let saved_errno = errno();
        if let Some(c) = COUNTS.get(sig as usize) {
            c.fetch_add(1, Ordering::Relaxed);
        }
        if sig == libc::SIGWINCH {
            crate::tty::note_resize();
        }
        let fd = WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let b = sig as u8;
            // SAFETY: one byte from a stack local; a full pipe drops it,
            // and the counter still has it.
            unsafe { libc::write(fd, (&b as *const u8).cast(), 1) };
        }
        set_errno(saved_errno);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd"
    )))]
    fn errno_ptr() -> *mut libc::c_int {
        std::ptr::null_mut()
    }

    fn errno() -> libc::c_int {
        let p = errno_ptr();
        if p.is_null() { 0 } else { unsafe { *p } }
    }

    fn set_errno(v: libc::c_int) {
        let p = errno_ptr();
        if !p.is_null() {
            unsafe { *p = v };
        }
    }

    fn set_cloexec_nonblock(fd: libc::c_int, nonblock: bool) {
        // SAFETY: plain fcntl on a descriptor this module owns.
        unsafe {
            let fdf = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, fdf | libc::FD_CLOEXEC);
            if nonblock {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
    }

    pub fn start_thread() {
        START.call_once(|| {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `fds` has room for both ends.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return;
            }
            // The read end blocks (the signal thread sleeps in `read`); the
            // write end never blocks the handler.
            set_cloexec_nonblock(fds[0], false);
            set_cloexec_nonblock(fds[1], true);
            READ_FD.store(fds[0], Ordering::Relaxed);
            WRITE_FD.store(fds[1], Ordering::Relaxed);
            super::spawn_signal_thread(move || {
                loop {
                    let mut b = 0u8;
                    // SAFETY: one byte into a stack local.
                    let n = unsafe { libc::read(fds[0], (&mut b as *mut u8).cast(), 1) };
                    if n == 1 {
                        return Some(b as i32);
                    }
                    if n == 0 {
                        return None;
                    }
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        return None;
                    }
                }
            });
        });
    }

    pub fn install(sig: i32) -> Result<(), SignalFail> {
        // SAFETY: sigaction with zeroed structs filled below; SAVED is only
        // touched under the registry lock, which the caller holds.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                return Err(SignalFail::Unsupported);
            }
            let h = old.sa_sigaction;
            if h != libc::SIG_DFL && h != libc::SIG_IGN && !crate::tty::owns_signal_handler(h) {
                return Err(SignalFail::InUse);
            }
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut act.sa_mask);
            // SA_RESTART: a registered signal must not fail the program's
            // own reads with EINTR; waits that must notice it are woken by
            // the stop request instead.
            act.sa_flags = libc::SA_RESTART;
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(SignalFail::Unsupported);
            }
            (*SAVED.0.get())[sig as usize] = Some(old);
        }
        Ok(())
    }

    pub fn uninstall(sig: i32) {
        // SAFETY: under the registry lock (see `install`).
        unsafe {
            if let Some(old) = (*SAVED.0.get())[sig as usize].take() {
                libc::sigaction(sig, &old, std::ptr::null_mut());
            }
        }
    }

    pub fn count(sig: i32) -> u64 {
        COUNTS
            .get(sig as usize)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    pub fn set_disposition(sig: i32, ignore: bool) -> Result<(), SignalFail> {
        // SAFETY: plain sigaction calls on a checked signal number, under the
        // registry lock.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                return Err(SignalFail::Unsupported);
            }
            let h = old.sa_sigaction;
            let tty = crate::tty::owns_signal_handler(h);
            if h != libc::SIG_DFL && h != libc::SIG_IGN && !tty {
                return Err(SignalFail::InUse);
            }
            // `io::tty`'s handler restores the terminal, then acts as the
            // default does: keep it.
            if !ignore && tty {
                return Ok(());
            }
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = if ignore { libc::SIG_IGN } else { libc::SIG_DFL };
            libc::sigemptyset(&mut act.sa_mask);
            if libc::sigaction(sig, &act, std::ptr::null_mut()) != 0 {
                return Err(SignalFail::Unsupported);
            }
        }
        Ok(())
    }

    /// What the runtime's handler does, for a signal the host forwards.
    pub fn deliver(sig: i32) {
        on_signal(sig);
    }

    /// Deliver `sig` again with its default disposition: the process ends
    /// as it would have without a handler (a shell sees the signal). Returns
    /// only when the default is to ignore it.
    pub fn reraise(sig: i32) {
        // SAFETY: plain libc calls on a valid signal number.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(sig);
        }
    }
}

#[cfg(windows)]
mod os {
    use super::SignalFail;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Mutex, Once, OnceLock};

    /// The POSIX numbers the console events map to: Ctrl+C is `SIGINT`,
    /// Ctrl+Break `SIGQUIT`, close `SIGHUP`, logoff / shutdown `SIGTERM`.
    pub const SIGINT: i32 = 2;
    pub const SIGHUP: i32 = 1;
    pub const SIGQUIT: i32 = 3;
    pub const SIGTERM: i32 = 15;

    /// The `signal::Signal` variants that have a console event, by
    /// variant index.
    pub const KIND_NUMBERS: [i32; 4] = [SIGINT, SIGTERM, SIGHUP, SIGQUIT];

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    static COUNTS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
    static START: Once = Once::new();
    static SENDER: OnceLock<Mutex<Sender<i32>>> = OnceLock::new();

    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    fn event_signal(event: u32) -> Option<i32> {
        match event {
            CTRL_C_EVENT => Some(SIGINT),
            CTRL_BREAK_EVENT => Some(SIGQUIT),
            CTRL_CLOSE_EVENT => Some(SIGHUP),
            CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => Some(SIGTERM),
            _ => None,
        }
    }

    unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
        let Some(sig) = event_signal(event) else {
            return 0;
        };
        if super::forwarded(sig) {
            return 0; // the host's handler runs
        }
        if !super::is_registered(sig) {
            // Swallowed when ignored; else the next handler (the default: exit).
            return i32::from(IGNORED[sig as usize].load(Ordering::SeqCst));
        }
        COUNTS[sig as usize].fetch_add(1, Ordering::Relaxed);
        if let Some(tx) = SENDER.get() {
            let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(sig);
        }
        1
    }

    pub fn check(sig: i32) -> Result<(), SignalFail> {
        match sig {
            SIGINT | SIGHUP | SIGQUIT | SIGTERM => Ok(()),
            _ => Err(SignalFail::Unsupported),
        }
    }

    pub fn start_thread() {
        START.call_once(|| {
            let (tx, rx): (Sender<i32>, Receiver<i32>) = channel();
            let _ = SENDER.set(Mutex::new(tx));
            super::spawn_signal_thread(move || rx.recv().ok());
            // SAFETY: registers a plain function; it stays for the process.
            unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
        });
    }

    pub fn install(_sig: i32) -> Result<(), SignalFail> {
        Ok(())
    }

    pub fn uninstall(_sig: i32) {}

    pub fn count(sig: i32) -> u64 {
        COUNTS
            .get(sig as usize)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    /// Console events the program ignores: the console handler swallows
    /// them when no registration takes them.
    static IGNORED: [std::sync::atomic::AtomicBool; 32] =
        [const { std::sync::atomic::AtomicBool::new(false) }; 32];

    pub fn set_disposition(sig: i32, ignore: bool) -> Result<(), SignalFail> {
        if ignore {
            start_thread(); // installs the console handler
        }
        IGNORED[sig as usize].store(ignore, Ordering::SeqCst);
        Ok(())
    }

    /// Hand a signal the host forwards to the signal thread.
    pub fn deliver(sig: i32) {
        if let Some(c) = COUNTS.get(sig as usize) {
            c.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(tx) = SENDER.get() {
            let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(sig);
        }
    }

    /// End the process as the console event's default handler would:
    /// Ctrl+C and Ctrl+Break with `STATUS_CONTROL_C_EXIT`, the others 1.
    pub fn reraise(sig: i32) {
        const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
        let code = if sig == SIGINT || sig == SIGQUIT {
            STATUS_CONTROL_C_EXIT as i32
        } else {
            1
        };
        std::process::exit(code);
    }
}

#[cfg(not(any(unix, windows)))]
mod os {
    use super::SignalFail;

    pub const KIND_NUMBERS: [i32; 0] = [];

    pub fn check(_sig: i32) -> Result<(), SignalFail> {
        Err(SignalFail::Unsupported)
    }
    pub fn start_thread() {}
    pub fn install(_sig: i32) -> Result<(), SignalFail> {
        Err(SignalFail::Unsupported)
    }
    pub fn uninstall(_sig: i32) {}
    pub fn count(_sig: i32) -> u64 {
        0
    }
    pub fn deliver(_sig: i32) {}
    pub fn set_disposition(_sig: i32, _ignore: bool) -> Result<(), SignalFail> {
        Err(SignalFail::Unsupported)
    }
    pub fn reraise(_sig: i32) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    /// Signals are process-wide: the tests that raise one hold this.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn a_registered_signal_runs_its_callbacks_in_order_on_another_thread() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        let tx2 = tx.clone();
        let main = std::thread::current().id();
        let a = register(
            libc::SIGUSR1,
            Arc::new(move |s| tx.send(("a", s, std::thread::current().id())).unwrap()),
        )
        .unwrap();
        let b = register(
            libc::SIGUSR1,
            Arc::new(move |s| tx2.send(("b", s, std::thread::current().id())).unwrap()),
        )
        .unwrap();
        let before = count(libc::SIGUSR1);
        unsafe { libc::raise(libc::SIGUSR1) };
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((first.0, first.1), ("a", libc::SIGUSR1));
        assert_eq!((second.0, second.1), ("b", libc::SIGUSR1));
        assert_ne!(first.2, main);
        assert_eq!(count(libc::SIGUSR1), before + 1);
        unregister(a);
        unregister(b);
        assert!(!is_registered(libc::SIGUSR1));
    }

    #[test]
    fn the_last_unregister_restores_the_previous_action() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_IGN) };
        let t = register(libc::SIGUSR2, Arc::new(|_| {})).unwrap();
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGUSR2, std::ptr::null(), &mut now) };
        assert_ne!(now.sa_sigaction, libc::SIG_IGN);
        unregister(t);
        unsafe { libc::sigaction(libc::SIGUSR2, std::ptr::null(), &mut now) };
        assert_eq!(now.sa_sigaction, libc::SIG_IGN);
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_DFL) };
    }

    #[test]
    fn kill_stop_and_faults_are_forbidden() {
        for sig in [libc::SIGKILL, libc::SIGSTOP, libc::SIGSEGV, libc::SIGBUS] {
            assert_eq!(
                register(sig, Arc::new(|_| {})).err(),
                Some(SignalFail::Forbidden)
            );
        }
        assert_eq!(
            register(0, Arc::new(|_| {})).err(),
            Some(SignalFail::Unsupported)
        );
    }

    #[test]
    fn a_foreign_handler_is_in_use() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        extern "C" fn host(_: libc::c_int) {}
        unsafe { libc::signal(libc::SIGALRM, host as *const () as libc::sighandler_t) };
        assert_eq!(
            register(libc::SIGALRM, Arc::new(|_| {})).err(),
            Some(SignalFail::InUse)
        );
        unsafe { libc::signal(libc::SIGALRM, libc::SIG_DFL) };
    }
}
