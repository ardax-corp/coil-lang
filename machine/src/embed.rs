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

/// The code a host makes for a program it loads: the code, and each
/// `extern fn`'s name and C entry ([`Embedded::load`]).
pub type LoadedCode = (Arc<crate::native::NativeCode>, Vec<(String, usize)>);

/// A runtime's numbers for its host (`coil_stats` in `coil.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EmbedStats {
    /// Bytes of live objects.
    pub heap_bytes: u64,
    /// Its heap limit; 0: none.
    pub heap_limit: u64,
    /// Live objects.
    pub live_objects: u64,
    /// Cycle collections run.
    pub collections: u64,
    /// Handles the host holds.
    pub handles: u64,
}

/// A started program: its main runtime and what a driver over it takes.
pub struct Embedded {
    /// Its id among the process's runtimes ([`RUNTIMES`]).
    id: u32,
    rt: Runtime,
    program: DriverProgram,
    /// A call panicked since [`Self::clear_panic`]: no more Coil runs.
    panicked: bool,
    /// A call is running on it.
    busy: bool,
    /// The C entry of each `extern fn` of the program, by name.
    exports: Vec<(String, usize)>,
    /// Its tasks' parked calls between two drivers: `main`'s and its
    /// tasks' while a page drives its frames (#3516).
    parked: crate::driver::ParkedTasks,
}

thread_local! {
    /// The runtime this thread's calls run on ([`attach`]).
    static ATTACHED: Cell<*mut Embedded> = const { Cell::new(std::ptr::null_mut()) };
    /// What went wrong last on this thread ([`last_error`]).
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
    /// The last string an `extern fn` returned on this thread ([`result_string`]).
    static RESULT_STRING: RefCell<CString> = RefCell::new(CString::default());
}

/// The objects one runtime's host holds by `coil_handle`. A handle is its
/// slot's index plus one in bits 0-23, the slot's generation in bits
/// 24-47 and its runtime's id in bits 48-63, so a released handle names
/// nothing even after its slot is reused, and another runtime's handle
/// names nothing here. Each live slot is one owner of its object, which
/// keeps it alive (the cycle collector sees an owner from outside the
/// heap).
#[derive(Default)]
struct Handles {
    /// Each slot's generation and its object, if live.
    slots: Vec<(u32, Option<u64>)>,
    /// Slots free for reuse.
    free: Vec<u32>,
    /// Objects of released handles whose owner the runtime drops when it
    /// next runs: dropping one can run a `drop`, which needs the runtime.
    released: Vec<u64>,
}

const HANDLE_SLOT_BITS: u32 = 24;
const HANDLE_GEN_BITS: u32 = 24;
const HANDLE_MASK: u64 = (1 << HANDLE_SLOT_BITS) - 1;

/// Each started runtime's handles, by its id (`None` once freed). Ids are
/// not reused, so a handle of a freed runtime names nothing.
static RUNTIMES: Mutex<Vec<Option<Handles>>> = Mutex::new(Vec::new());

fn runtimes() -> std::sync::MutexGuard<'static, Vec<Option<Handles>>> {
    RUNTIMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

thread_local! {
    /// The id of the runtime running Coil on this thread now, plus one.
    static CURRENT: Cell<u32> = const { Cell::new(0) };
}

/// A new runtime's id; `None` past 65535 in a process.
fn new_runtime_id() -> Option<u32> {
    let mut r = runtimes();
    let id = r.len() as u32;
    if id > u32::from(u16::MAX) {
        return None;
    }
    r.push(Some(Handles::default()));
    Some(id)
}

/// The runtime id handle `h` names and its slot index there.
fn split_handle(h: u64) -> (usize, usize, u32) {
    let slot = (h & HANDLE_MASK) as usize;
    let generation = ((h >> HANDLE_SLOT_BITS) & ((1 << HANDLE_GEN_BITS) - 1)) as u32;
    ((h >> (HANDLE_SLOT_BITS + HANDLE_GEN_BITS)) as usize, slot, generation)
}

impl Handles {
    fn slot(&self, slot: usize, generation: u32) -> Option<usize> {
        let i = slot.checked_sub(1)?;
        matches!(self.slots.get(i), Some(&(g, Some(_))) if g == generation).then_some(i)
    }
}

/// The running runtime's id, if Coil runs on this thread for an embedding.
fn current() -> Option<usize> {
    CURRENT.with(Cell::get).checked_sub(1).map(|id| id as usize)
}

/// A new handle on `v` in the running runtime, taking over one owner of its
/// object; `0` when no embedding runtime runs (the owner is then dropped
/// by the caller) or its table is full.
pub(crate) fn new_handle(v: Value) -> u64 {
    let Some(id) = current() else { return 0 };
    let mut r = runtimes();
    let Some(Some(t)) = r.get_mut(id) else { return 0 };
    let i = match t.free.pop() {
        Some(i) => i as usize,
        None if (t.slots.len() as u64) < HANDLE_MASK => {
            t.slots.push((0, None));
            t.slots.len() - 1
        }
        None => return 0,
    };
    let slot = &mut t.slots[i];
    slot.0 = (slot.0 + 1) & ((1 << HANDLE_GEN_BITS) - 1);
    if slot.0 == 0 {
        slot.0 = 1;
    }
    slot.1 = Some(v.bits());
    ((id as u64) << (HANDLE_SLOT_BITS + HANDLE_GEN_BITS)) | (u64::from(slot.0) << HANDLE_SLOT_BITS) | (i as u64 + 1)
}

/// The object handle `h` holds; `None` if it is not live in the running
/// runtime.
pub(crate) fn handle_value(h: u64) -> Option<Value> {
    let (id, slot, generation) = split_handle(h);
    if current() != Some(id) {
        return None;
    }
    let r = runtimes();
    let t = r.get(id)?.as_ref()?;
    t.slot(slot, generation).and_then(|i| t.slots[i].1).map(Value::from)
}

/// Release handle `h`: its object loses the handle's owner when its runtime
/// next runs. Any thread may. False if it was not live.
pub fn release_handle(h: u64) -> bool {
    let (id, slot, generation) = split_handle(h);
    let mut r = runtimes();
    let Some(Some(t)) = r.get_mut(id) else { return false };
    let Some(i) = t.slot(slot, generation) else { return false };
    let v = t.slots[i].1.take();
    t.free.push(i as u32);
    t.released.extend(v);
    true
}

/// The objects of the running runtime's released handles, to drop.
pub(crate) fn take_released() -> Vec<Value> {
    let Some(id) = current() else { return Vec::new() };
    let mut r = runtimes();
    match r.get_mut(id) {
        Some(Some(t)) => std::mem::take(&mut t.released).into_iter().map(Value::from).collect(),
        _ => Vec::new(),
    }
}

/// Release every live handle of runtime `id` (it is shutting down).
fn release_all(id: usize) {
    let mut r = runtimes();
    if let Some(Some(t)) = r.get_mut(id) {
        let live: Vec<u64> = t.slots.iter_mut().filter_map(|s| s.1.take()).collect();
        t.free = (0..t.slots.len() as u32).collect();
        t.released.extend(live);
    }
}

/// The native code of the program the first runtime started: later
/// runtimes of the process run the same.
static LINKED_CODE: std::sync::OnceLock<Arc<crate::native::NativeCode>> = std::sync::OnceLock::new();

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
    /// is the start body, which runs only the startup). A process may start
    /// several: the first takes the installed native code, and later ones
    /// share it. Each has its own heap, statics and handles. `None`: the
    /// native code does not cover the program.
    pub fn start(program: Arc<ThreadProgram>, start: NativeStart) -> Option<Box<Self>> {
        if !crate::native::pending_is_complete()
            && let Some(code) = LINKED_CODE.get()
        {
            crate::native::install_shared_for_next_run(Arc::clone(code));
        }
        crate::signals::set_hosted();
        let (rt, program) = crate::start::prepare(program, start)?;
        let _ = LINKED_CODE.set(Arc::clone(&program.native));
        let id = new_runtime_id()?;
        let mut e = Box::new(Self { id, rt, program, panicked: false, busy: false, parked: Default::default(), exports: Vec::new() });
        e.on_driver(|d| d.run_program());
        Some(e)
    }

    /// Start a program whose `main` a page drives frame by frame (#3516):
    /// as [`Self::start`], but `main` runs as a task, and the first frame
    /// returns when it waits for the next in `task::next_frame` (or ends).
    /// [`Self::frame`] runs each next one.
    pub fn start_frames(program: Arc<ThreadProgram>, start: NativeStart) -> Option<Box<Self>> {
        if !crate::native::pending_is_complete()
            && let Some(code) = LINKED_CODE.get()
        {
            crate::native::install_shared_for_next_run(Arc::clone(code));
        }
        crate::signals::set_hosted();
        let (rt, program) = crate::start::prepare(program, start)?;
        let _ = LINKED_CODE.set(Arc::clone(&program.native));
        let id = new_runtime_id()?;
        let mut e = Box::new(Self { id, rt, program, panicked: false, busy: false, parked: Default::default(), exports: Vec::new() });
        e.on_driver(|d| d.start_frames());
        Some(e)
    }

    /// Run the page's next frame (#3516): whether `main` still runs after
    /// it. `false` once `main` returned or panicked, or when the program
    /// does not run frame by frame.
    pub fn frame(&mut self) -> bool {
        if self.busy || self.panicked || self.rt.frames.is_none() {
            return false;
        }
        self.on_driver(|d| d.run_frame())
    }

    /// Whether `main` runs frame by frame and has not ended.
    pub fn frames_running(&self) -> bool {
        self.rt.frames.is_some() && !self.panicked
    }

    /// Start a program the host loaded (phase 4): as [`Self::start`], on
    /// `code`, which was made for it alone and lives as long as the
    /// runtime, with its `extern fn`s' C entries `exports`.
    pub fn load(program: Arc<ThreadProgram>, start: NativeStart, code: Arc<crate::native::NativeCode>, exports: Vec<(String, usize)>) -> Option<Box<Self>> {
        crate::native::install_shared_for_next_run(code);
        crate::signals::set_hosted();
        let (rt, program) = crate::start::prepare(program, start)?;
        let id = new_runtime_id()?;
        let mut e = Box::new(Self { id, rt, program, panicked: false, busy: false, parked: Default::default(), exports });
        e.on_driver(|d| d.run_program());
        Some(e)
    }

    /// Its `extern fn`s' C entries, for [`Self::export`] (a linked
    /// program's come from the link).
    pub fn set_exports(&mut self, exports: Vec<(String, usize)>) {
        self.exports = exports;
    }

    /// The C entry of the program's `extern fn` `name`.
    pub fn export(&self, name: &str) -> Option<usize> {
        self.exports.iter().find(|(n, _)| n == name).map(|&(_, f)| f)
    }

    /// Put `next` in this runtime's place, keeping its address (a reload):
    /// this one shuts down first, as [`Self::shutdown`], so its handles and
    /// the C entries of its `extern fn`s name nothing any more. `next` keeps
    /// this one's heap limit.
    pub fn replace_with(&mut self, mut next: Box<Self>) {
        let cap = self.rt.heap_cap;
        next.set_heap_limit((cap != usize::MAX).then_some(cap));
        let old = std::mem::replace(self, *next);
        Box::new(old).shutdown();
    }

    /// Bytes its heap may hold before a call panics with "heap limit
    /// exceeded"; `None`: no limit.
    pub fn set_heap_limit(&mut self, bytes: Option<usize>) {
        self.rt.set_heap_cap(bytes);
    }

    /// Whether allocation pressure runs the cycle collector (on by
    /// default); off, it runs only in [`Self::collect`]. Counts still free
    /// every object no cycle holds, as it is let go.
    pub fn set_auto_collect(&mut self, on: bool) {
        self.rt.heap.get_mut().set_auto_cycles(on);
    }

    /// Run the cycle collector now, and the `drop`s due, when no call is
    /// running (a host collects between frames); false when it could not.
    pub fn collect(&mut self) -> bool {
        if self.busy || self.panicked {
            return false;
        }
        self.on_driver(|d| {
            d.release_handles();
            crate::collect::collect(d);
        });
        true
    }

    /// What its heap holds and has done.
    pub fn stats(&self) -> EmbedStats {
        let heap = self.rt.heap.get();
        let handles = runtimes().get(self.id as usize).and_then(Option::as_ref).map_or(0, |t| t.slots.iter().filter(|s| s.1.is_some()).count());
        EmbedStats {
            heap_bytes: heap.size() as u64,
            heap_limit: if self.rt.heap_cap == usize::MAX { 0 } else { self.rt.heap_cap as u64 },
            live_objects: heap.live_object_count() as u64,
            collections: heap.cycle_runs(),
            handles: handles as u64,
        }
    }

    /// Whether a call (or the startup) panicked since [`Self::clear_panic`].
    pub fn panicked(&self) -> bool {
        self.panicked
    }

    /// Let calls run again after a panic. The program's statics and heap are
    /// as the panic left them.
    pub fn clear_panic(&mut self) {
        self.panicked = false;
        self.rearm_limits();
    }

    /// Lift what stopped the last call: a heap limit stays set, and stops
    /// the next call that outgrows it again.
    fn rearm_limits(&mut self) {
        self.rt.set_step_budget(None);
        let cap = self.rt.heap_cap;
        self.rt.set_heap_cap((cap != usize::MAX).then_some(cap));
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
        release_all(self.id as usize);
        // The finalizers run whatever stopped the last call.
        self.rt.set_step_budget(None);
        self.rt.set_heap_cap(None);
        self.on_driver(|d| {
            d.release_handles();
            d.run_remaining_finalizers()
        });
        crate::start::finish(&mut self.rt);
        if let Some(t) = runtimes().get_mut(self.id as usize) {
            *t = None;
        }
    }

    fn on_driver<R>(&mut self, f: impl FnOnce(&mut Driver<'_>) -> R) -> R {
        self.busy = true;
        let outer = CURRENT.with(|c| c.replace(self.id + 1));
        let mut driver = Driver::new(&mut self.rt, self.program.clone());
        driver.put_parked_tasks(std::mem::take(&mut self.parked));
        let guard = crate::thread::HostStateGuard::enter_driver(&mut driver);
        let out = f(&mut driver);
        drop(guard);
        self.parked = driver.take_parked_tasks();
        self.panicked |= driver.panicked();
        drop(driver);
        CURRENT.with(|c| c.set(outer));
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
