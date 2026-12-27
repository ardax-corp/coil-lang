//! Runtime library of a host application that loads Coil programs
//! (docs/internals/embedding.md, phase 4): `coil_runtime_load` maps the code
//! `coil compile` put in a `.ccoil`, which holds its runtime written in Coil,
//! and starts it; `coil_runtime_reload` puts a new build in a runtime's
//! place. Nothing is compiled here.
//!
//! Each loaded program has a runtime of its own, whose functions are in its
//! code. This library is the C API (`coil.h`) in front of them: it knows
//! which runtime a thread is attached to and each thread's last error, gives
//! the process's settings to each program before it starts, and lets code go
//! once nothing can call it.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use coil_native::CoilJit;

mod signals;

/// Which build of `coil` this library is of: scripts/build_target_kit.py
/// looks for it in the archive, whose link drops what nothing uses.
#[used]
static BUILD_ID: &str = coil_build_id::BUILD_ID;

/// A program's code, with its runtime's functions. They take and return
/// words.
struct Program {
    code: CoilJit,
    /// Its runtime's number among the live ones ([`ids`]), which its handles
    /// have on top.
    id: u16,
}

// SAFETY: what is in `code` is only read once it is loaded, and its functions
// have the threading rules of `coil.h`, which the host keeps.
unsafe impl Send for Program {}
unsafe impl Sync for Program {}

/// Where a program's runtime function `name` starts.
fn entry(code: &CoilJit, name: &str) -> *const u8 {
    code.symbol(name).unwrap_or_else(|| panic!("the loaded runtime has no `{name}`"))
}

macro_rules! call {
    ($program:expr, $name:literal $(, $arg:expr)*) => {{
        // SAFETY: every function of the loaded runtime's API is
        // `define_embed_api`'s (coil-native): words in, a word out.
        let f = unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn($(call!(@word $arg)),*) -> u64>(entry(&$program.code, $name)) };
        // SAFETY: as the caller of the C function promised.
        unsafe { f($($arg as u64),*) }
    }};
    (@word $arg:expr) => { u64 };
}

/// A loaded program's runtime, as the host holds it.
pub struct Loaded {
    program: Arc<Program>,
    /// The runtime's context.
    ctx: usize,
    /// The heap limit the host set, which a reload keeps.
    heap_limit: u64,
}

thread_local! {
    /// The runtime this thread's calls run on.
    static ATTACHED: Cell<*mut Loaded> = const { Cell::new(std::ptr::null_mut()) };
    /// What went wrong last on this thread.
    static ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_error(text: &str) {
    let text = CString::new(text.replace('\0', " ")).ok();
    let _ = ERROR.try_with(|e| *e.borrow_mut() = text);
}

/// Fail with `text`.
fn fail(text: &str) -> c_int {
    set_error(text);
    0
}

/// What a program's runtime calls (`em_module_init` in `rt.coil`): with an
/// error's text, to keep it for this thread; with none, for the context
/// attached to this thread when it is runtime `id`'s, else 0.
unsafe extern "C" fn from_runtime(text: *const c_char, id: u64) -> usize {
    if !text.is_null() {
        // SAFETY: a runtime passes a C string of its own.
        let text = unsafe { CStr::from_ptr(text) }.to_owned();
        let _ = ERROR.try_with(|e| *e.borrow_mut() = Some(text));
        return 0;
    }
    let at = ATTACHED.try_with(Cell::get).unwrap_or(std::ptr::null_mut());
    // SAFETY: an attached runtime is live (`coil_thread_attach`).
    unsafe { at.as_ref() }.filter(|rt| u64::from(rt.program.id) == id).map_or(0, |rt| rt.ctx)
}

fn locked<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the host set for every program of the process, before the first.
#[derive(Clone, Copy, Default)]
struct Settings {
    buffers: Option<[usize; 4]>,
    chunks: Option<[usize; 3]>,
    starter: Option<[usize; 2]>,
    workers: Option<u32>,
}

static SETTINGS: Mutex<Settings> = Mutex::new(Settings { buffers: None, chunks: None, starter: None, workers: None });

/// Whether a program was started: too late for a setting.
static STARTED: AtomicBool = AtomicBool::new(false);

/// The programs with a live runtime, by its id.
static PROGRAMS: Mutex<BTreeMap<u16, Arc<Program>>> = Mutex::new(BTreeMap::new());

/// The id the next runtime takes, when it is free.
static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// A free runtime id: they go round, so that a handle of a runtime that is
/// gone names no new one's for long.
fn new_id(live: &BTreeMap<u16, Arc<Program>>) -> Option<u16> {
    // `MAX_RUNTIMES` in `rt.coil`.
    const IDS: usize = 65535;
    let first = NEXT_ID.load(Ordering::Relaxed);
    let id = (0..IDS).map(|k| ((first + k) % IDS) as u16).find(|id| !live.contains_key(id))?;
    NEXT_ID.store(usize::from(id) + 1, Ordering::Relaxed);
    Some(id)
}

/// Code whose last threads just left it, and since when.
static LEAVING: Mutex<Vec<(Instant, Arc<Program>)>> = Mutex::new(Vec::new());

/// How long a thread that said it ended may take to return from the code
/// that said so.
const LEFT: Duration = Duration::from_secs(2);

/// Map the program in the `.ccoil` at `path` and start it.
fn load(path: *const c_char) -> Result<Loaded, String> {
    if path.is_null() {
        return Err("no path".to_string());
    }
    // SAFETY: the caller passes a NUL-terminated string.
    let path = Path::new(unsafe { CStr::from_ptr(path) }.to_str().map_err(|_| "the path is not UTF-8".to_string())?);
    let shown = path.display();
    let code = coil_cli::host_code(path)?;
    // The host grants no library: what a program's `extern` blocks name has
    // to be in the process already.
    let mut bind = |library: &str, symbol: &str| coil_native::process_function(symbol).ok_or_else(|| format!("`{symbol}` of `{library}` is not in this process, and a loaded program opens no library"));
    let code = coil_native::load_coil(&code, &mut bind).map_err(|e| format!("`{shown}`: {e}; rebuild it here with `coil compile`"))?;
    if let Some(why) = code.unopened.first() {
        return Err(format!("`{shown}`: {why}"));
    }
    if !code.unbound.is_empty() {
        return Err(format!("`{shown}` calls C functions this process does not have: {}", code.unbound.join(", ")));
    }
    let program = {
        let mut live = locked(&PROGRAMS);
        let id = new_id(&live).ok_or("too many runtimes")?;
        let program = Arc::new(Program { code, id });
        live.insert(id, program.clone());
        program
    };
    let settings = {
        // Under the lock: a setting is in this copy, or too late.
        let settings = locked(&SETTINGS);
        STARTED.store(true, Ordering::SeqCst);
        *settings
    };
    if let Some([take, change, give, user]) = settings.buffers {
        call!(program, "coil_set_buffer_allocator", take, change, give, user);
    }
    if let Some([map, unmap, user]) = settings.chunks {
        call!(program, "coil_set_chunk_allocator", map, unmap, user);
    }
    if let Some([start, user]) = settings.starter {
        call!(program, "coil_set_thread_starter", start, user);
    }
    if let Some(n) = settings.workers {
        call!(program, "coil_set_worker_threads", n);
    }
    signals::add(&program);
    call!(program, "coil_module_init", program.id, from_runtime as *const () as usize);
    let ctx = call!(program, "coil_runtime_new") as usize;
    if ctx == 0 {
        let why = ERROR.with(|e| e.borrow().as_ref().map(|e| e.to_string_lossy().into_owned())).unwrap_or_default();
        release(program);
        return Err(format!("`{shown}` does not start: {why}"));
    }
    Ok(Loaded { program, ctx, heap_limit: 0 })
}

/// Let `program` go, whose runtime is gone: its code too, unless something
/// may still call it.
fn release(program: Arc<Program>) {
    signals::remove(&program);
    locked(&PROGRAMS).remove(&program.id);
    let end = call!(program, "coil_module_end");
    let mut leaving = locked(&LEAVING);
    leaving.retain(|(since, _)| since.elapsed() < LEFT);
    match end {
        0 => std::mem::forget(program),
        1 => drop(program),
        _ => leaving.push((Instant::now(), program)),
    }
}

/// Shut a runtime down: its finalizers and threads, then its memory.
fn end(rt: Loaded) {
    rt.program.code.forget_debug();
    call!(rt.program, "coil_runtime_free", rt.ctx);
    release(rt.program);
}

/// `rt`, when it is not null.
///
/// # Safety
/// `rt` is null or a live runtime.
unsafe fn live<'a>(rt: *const Loaded) -> Option<&'a Loaded> {
    // SAFETY: as the caller promises.
    unsafe { rt.as_ref() }
}

/// Load the `.ccoil` at `path` and start it: its startup runs on this
/// thread, and the runtime returned is attached to it. A process may load
/// several programs, or the same one several times. Null when it cannot
/// (`coil_last_error` says why).
///
/// # Safety
/// `path` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_load(path: *const c_char) -> *mut Loaded {
    ERROR.with(|e| *e.borrow_mut() = None);
    match load(path) {
        Ok(rt) => {
            let rt = Box::into_raw(Box::new(rt));
            ATTACHED.with(|a| a.set(rt));
            rt
        }
        Err(why) => {
            set_error(&why);
            std::ptr::null_mut()
        }
    }
}

/// Load the `.ccoil` at `path` and put it in `rt`'s place: the new program
/// starts, then the old one shuts down as `coil_runtime_free` would (its
/// handles and its `extern fn`s' entries name nothing after). `rt` keeps its
/// address and its heap limit. 1, or 0 when the new program cannot start
/// (`coil_last_error` says why): `rt` then runs the old one still.
///
/// # Safety
/// `rt` is a live runtime with no call running on it; `path` is a
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_reload(rt: *mut Loaded, path: *const c_char) -> c_int {
    ERROR.with(|e| *e.borrow_mut() = None);
    // SAFETY: as the caller promises.
    let Some(rt) = (unsafe { rt.as_mut() }) else { return fail("no runtime") };
    match load(path) {
        Ok(mut next) => {
            if rt.heap_limit != 0 {
                next.heap_limit = rt.heap_limit;
                call!(next.program, "coil_runtime_set_heap_limit", next.ctx, next.heap_limit);
            }
            end(std::mem::replace(rt, next));
            1
        }
        Err(why) => fail(&why),
    }
}

/// Run the program's remaining finalizers, join its threads and free the
/// runtime. Detaches it from this thread. Null does nothing.
///
/// # Safety
/// `rt` is null or a runtime `coil_runtime_load` returned and not yet freed,
/// with no call running on it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_free(rt: *mut Loaded) {
    if rt.is_null() {
        return;
    }
    ATTACHED.with(|a| {
        if a.get() == rt {
            a.set(std::ptr::null_mut());
        }
    });
    // SAFETY: as the caller promises.
    end(*unsafe { Box::from_raw(rt) });
}

/// Limit `rt`'s heap to `bytes` (0: no limit). A call that outgrows it, after
/// a full collection, panics with "heap limit exceeded".
///
/// # Safety
/// `rt` is a live runtime with no call running on it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_set_heap_limit(rt: *mut Loaded, bytes: u64) {
    // SAFETY: as the caller promises.
    if let Some(rt) = unsafe { rt.as_mut() } {
        rt.heap_limit = bytes;
        call!(rt.program, "coil_runtime_set_heap_limit", rt.ctx, bytes);
    }
}

/// 1 if a call into `rt` (or its startup) panicked since the last
/// `coil_runtime_clear_panic`, else 0. A panicked runtime runs no more Coil.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_panicked(rt: *const Loaded) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { live(rt) }.map_or(0, |rt| call!(rt.program, "coil_runtime_panicked", rt.ctx) as c_int)
}

/// Let calls into `rt` run again after a panic.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_clear_panic(rt: *mut Loaded) {
    // SAFETY: as the caller promises.
    if let Some(rt) = unsafe { live(rt) } {
        call!(rt.program, "coil_runtime_clear_panic", rt.ctx);
    }
}

/// Write `rt`'s numbers to `out`, a `coil_stats`.
///
/// # Safety
/// `rt` is a live runtime; `out` is null or points to a `coil_stats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_stats(rt: *const Loaded, out: *mut c_void) {
    // SAFETY: as the caller promises.
    if let Some(rt) = unsafe { live(rt) } {
        call!(rt.program, "coil_runtime_stats", rt.ctx, out);
    }
}

/// Run `rt`'s cycle collector and the `drop`s due now (between frames,
/// say). 1, or 0 when a call is running on it or it panicked.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_collect(rt: *mut Loaded) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { live(rt) }.map_or(0, |rt| call!(rt.program, "coil_runtime_collect", rt.ctx) as c_int)
}

/// Whether allocation pressure runs `rt`'s cycle collector (1, the default)
/// or only `coil_runtime_collect` does (0). Objects no cycle holds are freed
/// when let go either way.
///
/// # Safety
/// `rt` is a live runtime with no call running on it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_set_auto_collect(rt: *mut Loaded, on: c_int) {
    // SAFETY: as the caller promises.
    if let Some(rt) = unsafe { live(rt) } {
        call!(rt.program, "coil_runtime_set_auto_collect", rt.ctx, on);
    }
}

/// The C entry of `rt`'s `extern fn` named `name`, or null: cast it to its
/// type. Valid until `rt` reloads or is freed.
///
/// # Safety
/// `rt` is a live runtime; `name` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_lookup(rt: *const Loaded, name: *const c_char) -> *const c_void {
    // SAFETY: as the caller promises.
    unsafe { live(rt) }.map_or(std::ptr::null(), |rt| call!(rt.program, "coil_runtime_lookup", rt.ctx, name) as *const c_void)
}

/// The C entry of the `extern fn` named `name` in the runtime attached to
/// this thread, or null.
///
/// # Safety
/// `name` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_export_lookup(name: *const c_char) -> *const c_void {
    // SAFETY: an attached runtime is live; `name` as the caller promises.
    unsafe { coil_runtime_lookup(ATTACHED.with(Cell::get), name) }
}

/// Make `rt` the runtime this thread's calls run on. The host makes sure
/// only one thread calls into a runtime at a time.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_thread_attach(rt: *mut Loaded) {
    ATTACHED.with(|a| a.set(rt));
}

/// Detach this thread's runtime.
#[unsafe(no_mangle)]
pub extern "C" fn coil_thread_detach() {
    ATTACHED.with(|a| a.set(std::ptr::null_mut()));
}

/// What went wrong last on this thread, or null. Valid until the next error.
#[unsafe(no_mangle)]
pub extern "C" fn coil_last_error() -> *const c_char {
    ERROR.with(|e| e.borrow().as_ref().map_or(std::ptr::null(), |e| e.as_ptr()))
}

/// Release handle `h`, which an `extern fn` returned: its object loses the
/// host's hold, and is freed once nothing else holds it. Any thread may
/// release one. `0` (no handle) does nothing. Returns 1, or 0 when `h` was
/// not a live handle.
#[unsafe(no_mangle)]
pub extern "C" fn coil_handle_release(h: u64) -> c_int {
    if h == 0 {
        return 1;
    }
    // The runtime's id is on top (`HANDLE_BITS` in `rt.coil`).
    let program = locked(&PROGRAMS).get(&((h >> 48) as u16)).cloned();
    match program {
        Some(program) => call!(program, "coil_handle_release", h) as c_int,
        None => fail(&format!("coil_handle {h} is not a live handle")),
    }
}

/// Keep `setting` for every program, unless it is too late or set already.
fn set<T>(slot: impl FnOnce(&mut Settings) -> &mut Option<T>, setting: T) -> bool {
    let mut settings = locked(&SETTINGS);
    let slot = slot(&mut settings);
    if STARTED.load(Ordering::SeqCst) || slot.is_some() {
        return false;
    }
    *slot = Some(setting);
    true
}

/// Allocate the runtimes' bytes with the host's functions: `alloc(size,
/// user)`, `resize(ptr, old, new, user)` and `free(ptr, size, user)`, which
/// any thread may call. Before the first program is loaded: 1, or 0 when it
/// is too late or an allocator was set.
#[unsafe(no_mangle)]
pub extern "C" fn coil_set_buffer_allocator(alloc: *const c_void, resize: *const c_void, free: *const c_void, user: *mut c_void) -> c_int {
    if alloc.is_null() || resize.is_null() || free.is_null() {
        return fail("coil_set_buffer_allocator needs all three callbacks");
    }
    if !set(|s| &mut s.buffers, [alloc as usize, resize as usize, free as usize, user as usize]) {
        return fail("coil_set_buffer_allocator: allocator already in use");
    }
    1
}

/// Map the heaps' chunks with the host's allocator: `map(len, user)` returns
/// `len` zeroed bytes aligned to 4096 (null: out of memory), `unmap(ptr, len,
/// user)` takes them back; any thread may call them. Before the first program
/// is loaded: 1, or 0 when it is too late or an allocator was set.
#[unsafe(no_mangle)]
pub extern "C" fn coil_set_chunk_allocator(map: *const c_void, unmap: *const c_void, user: *mut c_void) -> c_int {
    if map.is_null() || unmap.is_null() {
        return fail("coil_set_chunk_allocator needs both functions");
    }
    if !set(|s| &mut s.chunks, [map as usize, unmap as usize, user as usize]) {
        return fail("coil_set_chunk_allocator: a heap chunk was already mapped, or an allocator was set");
    }
    1
}

/// Every later program starts its threads through `start(entry, arg, name,
/// stack, user)`, which runs `entry(arg)` on a new thread of the host's and
/// returns 0 (non-zero: it cannot). 1, or 0 when one was set already.
#[unsafe(no_mangle)]
pub extern "C" fn coil_set_thread_starter(start: *const c_void, user: *mut c_void) -> c_int {
    if start.is_null() {
        return fail("coil_set_thread_starter needs a function");
    }
    let mut settings = locked(&SETTINGS);
    if settings.starter.is_some() {
        return fail("coil_set_thread_starter: a thread starter was set already");
    }
    settings.starter = Some([start as usize, user as usize]);
    1
}

/// The worker count of every program: 1 to 512, or 0 for none (a spawned
/// thread runs when it is joined, auto-par on the calling thread). Before
/// the first program is loaded: 1, or 0 when it is too late or it was set.
#[unsafe(no_mangle)]
pub extern "C" fn coil_set_worker_threads(n: u32) -> c_int {
    if !set(|s| &mut s.workers, n) {
        return fail("coil_set_worker_threads: a runtime already started, or it was set");
    }
    1
}

/// Coil handlers for signal `sig` are fed by the host, which calls
/// `coil_signal_deliver` for each arrival: registering one installs no OS
/// handler, so the host's own handler stays. 1, or 0 for a signal no handler
/// may take (`SIGKILL`, a fault) or the platform lacks.
#[unsafe(no_mangle)]
pub extern "C" fn coil_signal_forward(sig: c_int) -> c_int {
    if !signals::forward(sig) {
        return fail("coil_signal_forward: no handler may take this signal here");
    }
    1
}

/// Run the Coil handlers registered for `sig`, on their runtimes' signal
/// threads, as if it had arrived: 1, or 0 when Coil code registered none.
/// Safe to call from a signal handler.
#[unsafe(no_mangle)]
pub extern "C" fn coil_signal_deliver(sig: c_int) -> c_int {
    c_int::from(signals::deliver(sig))
}

/// The exit status a program that is gone was asked to stop with, or -1.
static STOPPED: AtomicI32 = AtomicI32::new(-1);

fn stop_status(program: &Program) -> c_int {
    call!(program, "coil_signal_stop_status") as c_int
}

/// -1 while no Coil handler asked the program to stop; once one did (and the
/// running calls unwound, their defers run), the exit status it asked for:
/// its `Action::Exit` code, or `128 + n` for `Action::Default` on signal
/// `n`. Ending the process is the host's.
#[unsafe(no_mangle)]
pub extern "C" fn coil_signal_stop_status() -> c_int {
    let programs = locked(&PROGRAMS);
    let asked = programs.values().map(|p| stop_status(p)).find(|&s| s != -1);
    asked.unwrap_or_else(|| STOPPED.load(Ordering::SeqCst))
}
