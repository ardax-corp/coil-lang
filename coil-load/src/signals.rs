//! Signals the host forwards (docs/internals/signals.md): every loaded
//! program is told of them, and delivering one asks each program for its
//! handlers.

use std::ffi::c_int;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::{PROGRAMS, Program, STOPPED, entry, locked, stop_status};

/// A program's `coil_signal_deliver` (0: a free place). The places stay for
/// the process, so that a signal handler can walk them.
struct Place {
    deliver: AtomicUsize,
    next: *const Place,
}

/// The first of the places. Only [`CHANGE`]'s holder adds one.
static PLACES: AtomicPtr<Place> = AtomicPtr::new(std::ptr::null_mut());
static CHANGE: Mutex<()> = Mutex::new(());

/// How many [`deliver`]s are looking at the places.
static DELIVERING: AtomicUsize = AtomicUsize::new(0);

/// The signals the host forwards (bit `n`: signal `n`).
static FORWARDED: AtomicU64 = AtomicU64::new(0);

fn places() -> impl Iterator<Item = &'static Place> {
    // SAFETY: a place is leaked, and complete before it is in the list.
    let at = |p: *const Place| unsafe { p.as_ref() };
    std::iter::successors(at(PLACES.load(Ordering::SeqCst)), move |p| at(p.next))
}

fn deliver_of(program: &Program) -> usize {
    entry(&program.code, "coil_signal_deliver") as usize
}

fn tell(program: &Program, sig: c_int) -> bool {
    // SAFETY: the loaded runtime's function takes and returns a word.
    let f = unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn(u64) -> u64>(entry(&program.code, "coil_signal_forward")) };
    // SAFETY: it may be called at any time.
    unsafe { f(sig as u64) != 0 }
}

/// `program` is about to start: tell it of the signals forwarded so far.
pub(crate) fn add(program: &Program) {
    let _change = locked(&CHANGE);
    for sig in (1..64).filter(|sig| FORWARDED.load(Ordering::SeqCst) >> sig & 1 != 0) {
        tell(program, sig);
    }
    let deliver = deliver_of(program);
    match places().find(|p| p.deliver.load(Ordering::SeqCst) == 0) {
        Some(p) => p.deliver.store(deliver, Ordering::SeqCst),
        None => {
            let place = Place { deliver: AtomicUsize::new(deliver), next: PLACES.load(Ordering::SeqCst) };
            PLACES.store(Box::into_raw(Box::new(place)), Ordering::SeqCst);
        }
    }
}

/// `program`'s runtime is gone: no signal goes to it any more.
pub(crate) fn remove(program: &Program) {
    let _change = locked(&CHANGE);
    let deliver = deliver_of(program);
    if let Some(p) = places().find(|p| p.deliver.load(Ordering::SeqCst) == deliver) {
        p.deliver.store(0, Ordering::SeqCst);
    }
    let status = stop_status(program);
    if status != -1 {
        STOPPED.store(status, Ordering::SeqCst);
    }
    // One on another thread may have read the place before.
    while DELIVERING.load(Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
}

/// Safe in a signal handler: it takes no lock, and a runtime's own function
/// writes to a pipe.
pub(crate) fn deliver(sig: c_int) -> bool {
    DELIVERING.fetch_add(1, Ordering::SeqCst);
    let mut taken = false;
    for p in places() {
        let f = p.deliver.load(Ordering::SeqCst);
        if f != 0 {
            // SAFETY: a program's function, which stays while this counts in
            // `DELIVERING` (`remove`); it takes and returns a word.
            taken |= unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(u64) -> u64>(f)(sig as u64) } != 0;
        }
    }
    DELIVERING.fetch_sub(1, Ordering::SeqCst);
    taken
}

/// The host passes `sig` on; false when no handler may take it.
pub(crate) fn forward(sig: c_int) -> bool {
    if !may_handle(sig) {
        return false;
    }
    let _change = locked(&CHANGE);
    FORWARDED.fetch_or(1 << (sig & 63), Ordering::SeqCst);
    let programs: Vec<_> = locked(&PROGRAMS).values().cloned().collect();
    for program in programs {
        tell(&program, sig);
    }
    true
}

/// As `sig_check` in `rt.coil`.
#[cfg(unix)]
fn may_handle(sig: c_int) -> bool {
    let not = [libc::SIGKILL, libc::SIGSTOP, libc::SIGSEGV, libc::SIGBUS, libc::SIGFPE, libc::SIGILL, libc::SIGTRAP];
    // SAFETY: only reads the signal's action.
    sig > 0 && sig < 64 && !not.contains(&sig) && unsafe { libc::sigaction(sig, std::ptr::null(), &mut std::mem::zeroed()) } == 0
}

/// `SIGHUP`, `SIGINT`, `SIGQUIT` and `SIGTERM`, the console events there are.
#[cfg(not(unix))]
fn may_handle(sig: c_int) -> bool {
    matches!(sig, 1 | 2 | 3 | 15)
}
