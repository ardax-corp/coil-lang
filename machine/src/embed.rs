//! A program a host application starts and calls: its runtime, which the
//! program's `extern fn`s run on (docs/internals/embedding.md).
//!
//! The host starts one with `coil_runtime_new` (in `coil-rt`), which runs
//! the program's startup and attaches the runtime to the calling thread. An
//! `extern fn`'s C entry calls [`crate::native::coil_native_export`]: inside
//! a C call Coil made (the host called back), the call runs on that call's
//! driver, as a callback does; otherwise on the runtime attached to the
//! thread, on a driver made for the call.

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::sync::Arc;

use crate::driver::{Driver, DriverProgram};
use crate::runtime::Runtime;
use crate::start::NativeStart;
use crate::thread::ThreadProgram;

/// A started program: its main runtime and what a driver over it takes.
pub struct Embedded {
    rt: Runtime,
    program: DriverProgram,
    /// A call panicked since [`Self::clear_panic`]: no more Coil runs.
    panicked: bool,
    /// A call is running on it.
    busy: bool,
}

thread_local! {
    /// The runtime this thread's calls run on ([`attach`]).
    static ATTACHED: Cell<*mut Embedded> = const { Cell::new(std::ptr::null_mut()) };
    /// What went wrong last on this thread ([`last_error`]).
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

impl Embedded {
    /// Start `program`: its startup runs on this thread (a library's `main`
    /// is the start body, which runs only the startup). `None`: the
    /// installed native code does not cover it.
    pub fn start(program: Arc<ThreadProgram>, start: NativeStart) -> Option<Box<Self>> {
        let (rt, program) = crate::start::prepare(program, start)?;
        let mut e = Box::new(Self { rt, program, panicked: false, busy: false });
        e.on_driver(|d| d.run_program());
        Some(e)
    }

    /// Whether a call (or the startup) panicked since [`Self::clear_panic`].
    pub fn panicked(&self) -> bool {
        self.panicked
    }

    /// Let calls run again after a panic. The program's statics and heap are
    /// as the panic left them.
    pub fn clear_panic(&mut self) {
        self.panicked = false;
    }

    /// Whether a call is running on it now.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Call the body at `offset`, of callback signature `sig`
    /// (`common::encode_callback_sig`), on C's argument `words`: C's result
    /// word, `0` after a panic, or when an earlier panic was not cleared.
    pub fn call_export(&mut self, offset: u32, sig: u32, words: &[u64]) -> u64 {
        if self.panicked {
            set_last_error("a Coil call panicked earlier; clear it with coil_runtime_clear_panic");
            return 0;
        }
        let out = self.on_driver(|d| d.callback(offset, sig, words));
        if self.panicked {
            set_last_error("a Coil call panicked");
        }
        out
    }

    /// Run the program's remaining finalizers, join the threads it left
    /// running and stop the runtime's workers.
    pub fn shutdown(mut self: Box<Self>) {
        self.on_driver(|d| d.run_remaining_finalizers());
        crate::start::finish(&mut self.rt);
    }

    fn on_driver<R>(&mut self, f: impl FnOnce(&mut Driver<'_>) -> R) -> R {
        self.busy = true;
        let mut driver = Driver::new(&mut self.rt, self.program.clone());
        let guard = crate::thread::HostStateGuard::enter_driver(&mut driver);
        let out = f(&mut driver);
        drop(guard);
        self.panicked |= driver.panicked();
        drop(driver);
        self.busy = false;
        out
    }
}

/// Make `e` the runtime this thread's calls run on (null: none); the one
/// before.
pub fn attach(e: *mut Embedded) -> *mut Embedded {
    ATTACHED.with(|a| a.replace(e))
}

/// The runtime attached to this thread, or null.
pub fn attached() -> *mut Embedded {
    ATTACHED.with(Cell::get)
}

/// Record what went wrong on this thread, for `coil_last_error`.
pub fn set_last_error(msg: &str) {
    let c = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    LAST_ERROR.with(|e| *e.borrow_mut() = Some(c));
}

/// The last error recorded on this thread, as a C string that stays valid
/// until the next one; null if none.
pub fn last_error() -> *const std::ffi::c_char {
    LAST_ERROR.with(|e| e.borrow().as_ref().map_or(std::ptr::null(), |c| c.as_ptr()))
}

/// Forget this thread's last error.
pub fn clear_last_error() {
    LAST_ERROR.with(|e| *e.borrow_mut() = None);
}
