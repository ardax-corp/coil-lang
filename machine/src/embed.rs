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
use std::sync::{Arc, Mutex};

use common::Value;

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
    /// The last string an `extern fn` returned on this thread ([`result_string`]).
    static RESULT_STRING: RefCell<CString> = RefCell::new(CString::default());
}

/// The objects the host holds by `coil_handle`. A handle is its slot's
/// index plus one in the low 32 bits and the slot's generation in the
/// high, so a released handle names nothing even after its slot is
/// reused. Each live slot is one owner of its object, which keeps it
/// alive (the cycle collector sees an owner from outside the heap).
/// One table per process while a process starts one runtime.
#[derive(Default)]
struct Handles {
    /// Each slot's generation and its object, if live.
    slots: Vec<(u32, Option<u64>)>,
    /// Slots free for reuse.
    free: Vec<u32>,
    /// Objects of released handles whose owner the next Coil run drops:
    /// dropping one can run a `drop`, which needs the runtime.
    released: Vec<u64>,
}

static HANDLES: Mutex<Handles> = Mutex::new(Handles { slots: Vec::new(), free: Vec::new(), released: Vec::new() });

fn handles() -> std::sync::MutexGuard<'static, Handles> {
    HANDLES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Handles {
    fn slot(&self, h: u64) -> Option<usize> {
        let (index, generation) = ((h & 0xFFFF_FFFF) as usize, (h >> 32) as u32);
        let i = index.checked_sub(1)?;
        matches!(self.slots.get(i), Some(&(g, Some(_))) if g == generation).then_some(i)
    }
}

/// A new handle on `v`, taking over one owner of its object.
pub(crate) fn new_handle(v: Value) -> u64 {
    let mut t = handles();
    let i = match t.free.pop() {
        Some(i) => i as usize,
        None => {
            t.slots.push((0, None));
            t.slots.len() - 1
        }
    };
    let slot = &mut t.slots[i];
    slot.0 = slot.0.wrapping_add(1).max(1);
    slot.1 = Some(v.bits());
    (u64::from(slot.0) << 32) | (i as u64 + 1)
}

/// The object handle `h` holds; `None` if it is not live.
pub(crate) fn handle_value(h: u64) -> Option<Value> {
    let t = handles();
    t.slot(h).and_then(|i| t.slots[i].1).map(Value::from)
}

/// Release handle `h`: its object loses the handle's owner when Coil next
/// runs. False if it was not live.
pub fn release_handle(h: u64) -> bool {
    let mut t = handles();
    let Some(i) = t.slot(h) else { return false };
    let v = t.slots[i].1.take();
    t.free.push(i as u32);
    t.released.extend(v);
    true
}

/// The objects of the handles released since the last call, to drop.
pub(crate) fn take_released() -> Vec<Value> {
    std::mem::take(&mut handles().released).into_iter().map(Value::from).collect()
}

/// Release every live handle (the runtime is shutting down).
fn release_all() {
    let mut t = handles();
    let live: Vec<u64> = t.slots.iter_mut().filter_map(|s| s.1.take()).collect();
    t.free = (0..t.slots.len() as u32).collect();
    t.released.extend(live);
}

/// Keep `text` as this thread's last `extern fn` string result: a C
/// string that stays valid until the next.
pub(crate) fn result_string(text: &str) -> *const std::ffi::c_char {
    let c = CString::new(text.replace('\0', " ")).unwrap_or_default();
    RESULT_STRING.with(|r| {
        *r.borrow_mut() = c;
        r.borrow().as_ptr()
    })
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

    /// Drop the objects of released handles now, when no call is running
    /// (one that is drops them when it can).
    pub fn drop_released(&mut self) {
        if !self.busy && !self.panicked {
            self.on_driver(|d| d.release_handles());
        }
    }

    /// Call the `extern fn` body at `offset`, of signature `sig` (a
    /// `common::ExportSig` word), on C's argument `words`: C's result
    /// word, `0` after a panic, or when an earlier panic was not cleared.
    pub fn call_export(&mut self, offset: u32, sig: u64, words: &[u64]) -> u64 {
        if self.panicked {
            set_last_error("a Coil call panicked earlier; clear it with coil_runtime_clear_panic");
            return 0;
        }
        let out = self.on_driver(|d| d.export_call(offset, sig, words));
        if self.panicked {
            set_last_error("a Coil call panicked");
        }
        out
    }

    /// Run the program's remaining finalizers, join the threads it left
    /// running and stop the runtime's workers.
    pub fn shutdown(mut self: Box<Self>) {
        release_all();
        self.on_driver(|d| {
            d.release_handles();
            d.run_remaining_finalizers()
        });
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
