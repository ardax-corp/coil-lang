//! What a crash of the harness itself leaves in the log.
//!
//! A fault in native code or in the runtime ends the process, and with it
//! every case in flight: without a report the log names neither the signal
//! nor a case (#3544). The handler writes the signal and the address, notes
//! the return addresses on the crashed thread's stack, and lets the watchdog
//! thread (`crate::watchdog`) print the rest: resolving names and listing the
//! cases allocate and need more stack than a signal handler has. The process
//! then dies of the signal, as it would have.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::time::Duration;

const SIGNALS: [(i32, &str); 4] =
    [(libc::SIGSEGV, "SIGSEGV"), (libc::SIGBUS, "SIGBUS"), (libc::SIGILL, "SIGILL"), (libc::SIGFPE, "SIGFPE")];

/// Return addresses kept of the crashed thread.
const FRAMES: usize = 64;

static SIGNAL: AtomicI32 = AtomicI32::new(0);
static STACK: [AtomicUsize; FRAMES] = [const { AtomicUsize::new(0) }; FRAMES];
/// The handler is done noting: the report may start.
static NOTED: AtomicBool = AtomicBool::new(false);
static REPORTED: AtomicBool = AtomicBool::new(false);
/// A watchdog thread runs, so the handler waits for its report.
static WATCHED: AtomicBool = AtomicBool::new(false);

/// How long the crashed thread waits for the report.
const PATIENCE: Duration = Duration::from_secs(20);

struct Old(std::cell::UnsafeCell<[Option<libc::sigaction>; SIGNALS.len()]>);
// SAFETY: written in `install`, before the handler that reads it is set.
unsafe impl Sync for Old {}
static OLD: Old = Old(std::cell::UnsafeCell::new([None; SIGNALS.len()]));

/// Report crashes from here on. A watchdog thread that calls [`take`] must run.
pub fn install() {
    if WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    for (i, (sig, _)) in SIGNALS.iter().enumerate() {
        // SAFETY: plain sigaction calls; the old action of a signal is
        // written before its handler can run.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(*sig, std::ptr::null(), &mut old) != 0 {
                continue;
            }
            (*OLD.0.get())[i] = Some(old);
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_crash as *const () as usize;
            // On the thread's signal stack: the fault may be an overflow.
            act.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut act.sa_mask);
            libc::sigaction(*sig, &act, std::ptr::null_mut());
        }
    }
}

fn name_of(sig: i32) -> &'static str {
    SIGNALS.iter().find(|(s, _)| *s == sig).map_or("a signal", |(_, name)| name)
}

/// Write to stderr with nothing but `write`.
fn say(text: &[u8]) {
    // SAFETY: a valid buffer; a failed write is not worth handling here.
    let _ = unsafe { libc::write(2, text.as_ptr().cast(), text.len()) };
}

/// `n` in hexadecimal.
fn hex(n: usize, out: &mut [u8; 18]) -> &[u8] {
    let mut at = out.len();
    let mut n = n;
    loop {
        at -= 1;
        out[at] = b"0123456789abcdef"[n & 15];
        n >>= 4;
        if n == 0 {
            break;
        }
    }
    out[at - 2..at].copy_from_slice(b"0x");
    &out[at - 2..]
}

extern "C" fn on_crash(sig: i32, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    if SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        // Another thread crashed first and ends the process.
        loop {
            std::thread::sleep(PATIENCE);
        }
    }
    say(b"\nerror: coil-test crashed: ");
    say(name_of(sig).as_bytes());
    say(b" at address ");
    // SAFETY: the kernel passes the signal's information.
    say(hex(unsafe { (*info).si_addr() } as usize, &mut [0; 18]));
    say(b"\n");
    let mut n = 0;
    // SAFETY: one thread at a time gets here.
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            STACK[n].store(frame.ip() as usize, Ordering::Relaxed);
            n += 1;
            n < FRAMES
        });
    }
    NOTED.store(true, Ordering::SeqCst);
    let step = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    while !REPORTED.load(Ordering::SeqCst) && waited < PATIENCE {
        std::thread::sleep(step);
        waited += step;
    }
    // What would have happened without this handler: Rust's own says a
    // thread overflowed its stack, or the process dies of the signal.
    // SAFETY: `install` wrote the old actions before setting this handler.
    unsafe {
        let old = SIGNALS.iter().position(|(s, _)| *s == sig).and_then(|i| (*OLD.0.get())[i]);
        let handler = old.map_or(libc::SIG_DFL, |o| o.sa_sigaction);
        if handler != libc::SIG_DFL && handler != libc::SIG_IGN {
            let f: extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) = std::mem::transmute(handler);
            f(sig, info, context);
        }
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &act, std::ptr::null_mut());
        // Blocked while the handler runs, so it ends the process on return,
        // also when the fault does not come again (`raise`).
        libc::raise(sig);
    }
}

/// The stack of a crash not yet reported, one line per frame. Call
/// [`reported`] once it is printed.
pub fn take() -> Option<String> {
    if !NOTED.load(Ordering::SeqCst) || REPORTED.load(Ordering::SeqCst) {
        return None;
    }
    let mut text = String::from("stack of the crashed thread:");
    for ip in STACK.iter().map(|ip| ip.load(Ordering::Relaxed)).take_while(|&ip| ip != 0) {
        let mut names = Vec::new();
        backtrace::resolve(ip as *mut std::ffi::c_void, |symbol| {
            let Some(name) = symbol.name() else { return };
            let place = match (symbol.filename(), symbol.lineno()) {
                (Some(file), Some(line)) => format!(" ({}:{line})", file.display()),
                _ => String::new(),
            };
            names.push(format!("{name:#}{place}"));
        });
        if names.is_empty() {
            names.push("no name (generated code, or a stripped build)".into());
        }
        for name in names {
            text.push_str(&format!("\n    {ip:#x} {name}"));
        }
    }
    Some(text)
}

/// The report is out: the crashed thread may end the process.
pub fn reported() {
    REPORTED.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::hex;

    #[test]
    fn hex_writes_any_word() {
        assert_eq!(hex(0, &mut [0; 18]), b"0x0");
        assert_eq!(hex(0x1f0, &mut [0; 18]), b"0x1f0");
        assert_eq!(hex(usize::MAX, &mut [0; 18]), b"0xffffffffffffffff");
    }
}
