//! What a crash of the harness itself leaves in the log.
//!
//! A fault in native code or in the runtime ends the process, and with it
//! every case in flight: without a report the log names neither the signal
//! nor a case (#3544). The handler writes the signal and the address and
//! lets the watchdog thread (`crate::watchdog`) print the rest, which
//! allocates: first the cases, then the return addresses on the crashed
//! thread's stack, since walking that stack may fault in turn. The process
//! then dies of the signal, as it would have.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

const SIGNALS: [(i32, &str); 4] =
    [(libc::SIGSEGV, "SIGSEGV"), (libc::SIGBUS, "SIGBUS"), (libc::SIGILL, "SIGILL"), (libc::SIGFPE, "SIGFPE")];

/// Return addresses kept of the crashed thread.
const FRAMES: usize = 64;

static SIGNAL: AtomicI32 = AtomicI32::new(0);
static STACK: [AtomicUsize; FRAMES] = [const { AtomicUsize::new(0) }; FRAMES];
/// How far the report is: the handler and the watchdog thread take turns.
static STEP: AtomicU8 = AtomicU8::new(NONE);
const NONE: u8 = 0;
/// Crashed: the watchdog lists the cases.
const CASES: u8 = 1;
/// The handler walks the stack.
const WALK: u8 = 2;
/// The watchdog names the frames.
const NAMES: u8 = 3;
/// All is printed.
const DONE: u8 = 4;
/// A watchdog thread runs, so the handler waits for its report.
static WATCHED: AtomicBool = AtomicBool::new(false);

/// How long either thread waits for the other's part of the report.
const PATIENCE: Duration = Duration::from_secs(20);

struct Old(std::cell::UnsafeCell<[Option<libc::sigaction>; SIGNALS.len()]>);
// SAFETY: written in `install`, before the handler that reads it is set.
unsafe impl Sync for Old {}
static OLD: Old = Old(std::cell::UnsafeCell::new([None; SIGNALS.len()]));

/// Bytes of a thread's signal stack. Rust's own is as small as the registers
/// the kernel saves on it allow (12 KiB where those take 11 KiB), too small
/// to walk a stack on.
const SIGNAL_STACK: usize = 256 * 1024;

/// Give this thread a signal stack the handler has room on. The runtime's
/// threads call it as they start.
pub fn signal_stack() {
    thread_local!(static BYTES: std::cell::OnceCell<Vec<u8>> = const { std::cell::OnceCell::new() });
    BYTES.with(|bytes| {
        bytes.get_or_init(|| {
            let mut bytes: Vec<u8> = Vec::with_capacity(SIGNAL_STACK);
            let stack = libc::stack_t {
                ss_sp: bytes.as_mut_ptr().cast(),
                ss_flags: 0,
                ss_size: SIGNAL_STACK,
            };
            // SAFETY: the buffer lives until the thread's locals go, and
            // Rust turns the signal stack off before that on a thread it
            // started. The main thread's locals go with the process.
            unsafe { libc::sigaltstack(&stack, std::ptr::null_mut()) };
            bytes
        });
    });
}

/// Report crashes from here on. A watchdog thread that calls [`poll`] must run.
pub fn install() {
    if WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    signal_stack();
    machine::host_threads::set_thread_start(signal_stack);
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
    hand_over(CASES, WALK);
    let mut n = 0;
    // SAFETY: one thread at a time gets here.
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            STACK[n].store(frame.ip() as usize, Ordering::Relaxed);
            n += 1;
            n < FRAMES
        });
    }
    hand_over(NAMES, DONE);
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
    }
    die(sig);
}

/// End the process with `sig`.
fn die(sig: i32) {
    // SAFETY: plain signal calls.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &act, std::ptr::null_mut());
        // Blocked while the handler runs: there it ends the process on
        // return, also when the fault does not come again (`raise`).
        libc::raise(sig);
    }
}

/// Let the other thread do `step`, and wait until it sets `next`. False when
/// it does not in time.
fn hand_over(step: u8, next: u8) -> bool {
    STEP.store(step, Ordering::SeqCst);
    let nap = Duration::from_millis(20);
    let mut waited = Duration::ZERO;
    while STEP.load(Ordering::SeqCst) != next {
        if waited >= PATIENCE {
            return false;
        }
        std::thread::sleep(nap);
        waited += nap;
    }
    true
}

/// For the watchdog thread: report the crash, if there was one. `cases` lists
/// the cases not finished, `print` takes each part.
pub fn poll(cases: impl FnOnce() -> String, print: impl Fn(&str)) {
    if STEP.load(Ordering::SeqCst) != CASES {
        return;
    }
    print(&cases());
    // The process ends in here when the walk faults.
    if !hand_over(WALK, NAMES) {
        print("the crashed thread's stack could not be read");
        die(SIGNAL.load(Ordering::SeqCst));
    }
    print(&stack());
    STEP.store(DONE, Ordering::SeqCst);
}

/// The crashed thread's stack, one line per frame.
fn stack() -> String {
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
    text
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
