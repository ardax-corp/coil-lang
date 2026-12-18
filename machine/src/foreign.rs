//! C callbacks on threads Coil did not start: a library's worker pool, an
//! audio or event thread (docs/internals/native.md, "Callbacks from other
//! threads").
//!
//! A callback that C makes inside an extern call runs on that call's
//! driver. One that C makes on a thread of its own has no Coil frames
//! under it, and the program's runtime may be busy on another thread, so
//! it runs on a runtime of that thread's own, as a Coil thread does: its
//! own heap, the program's code, and the program's statics as they were
//! when the first C call that can call back began ([`register`]), copied
//! the way a spawned thread copies them. The thread keeps that runtime for
//! its later callbacks. A panic in such a callback ends the program: no
//! Coil call is under it to report to.

use std::cell::Cell;
use std::sync::{Arc, Mutex, OnceLock};

use common::Value;

use crate::driver::{Driver, DriverProgram};
use crate::runtime::Runtime;
use crate::thread::{HostStateGuard, SpawnArg, ThreadSpawnContext};

/// What a foreign thread's runtime starts from.
struct Snapshot {
    ctx: ThreadSpawnContext,
    statics: Vec<Option<SpawnArg>>,
}

static SNAPSHOT: OnceLock<Mutex<Snapshot>> = OnceLock::new();

/// A foreign thread's runtime and what a driver over it takes.
struct Foreign {
    rt: Runtime,
    program: DriverProgram,
}

thread_local! {
    /// This thread's runtime, once a callback made it. Kept until the
    /// process ends: a thread-exit destructor could run after the
    /// thread-locals the runtime uses are gone.
    static FOREIGN: Cell<*mut Foreign> = const { Cell::new(std::ptr::null_mut()) };
}

/// Take what a foreign thread's runtime starts from, once per process: on
/// the thread of driver `d`, as a C call that can call back begins (before
/// C can hold a Coil callback).
pub(crate) fn register(d: &mut Driver<'_>) {
    if SNAPSHOT.get().is_some() {
        return;
    }
    let Some(ctx) = d.thread_spawn_context() else {
        return;
    };
    let statics = crate::thread::copy_statics_out(
        d.rt.heap.get(),
        &ctx.statics,
        &ctx.program.static_word_kinds,
        false,
    );
    let _ = SNAPSHOT.set(Mutex::new(Snapshot { ctx, statics }));
}

/// Run the callback body at `offset` of callback signature `aux` on C's
/// argument `words`, on this thread's own runtime: C's result word. Ends
/// the program when no runtime can be made here or the callback panics.
pub(crate) fn callback(offset: u32, aux: u32, words: &[u64]) -> u64 {
    if common::decode_callback_sig(aux)
        .is_some_and(|(params, _)| params.contains(&common::tag::USERDATA))
    {
        // Its closure lives on the heap of the thread that passed it.
        eprintln!(
            "coil: a closure callback ran on a thread coil did not start; only a named function can run there"
        );
        std::process::abort();
    }
    let f = FOREIGN.get();
    let f = if f.is_null() {
        let Some(made) = start() else {
            eprintln!(
                "coil: a C callback into coil ran on a thread coil did not start, and that needs native code (not --mir)"
            );
            std::process::abort();
        };
        let made = Box::into_raw(made);
        FOREIGN.set(made);
        made
    } else {
        f
    };
    // SAFETY: this thread's runtime, made above or by an earlier callback;
    // a callback a callback's C call makes runs on that call's driver.
    let f = unsafe { &mut *f };
    let mut d = Driver::new(&mut f.rt, f.program.clone());
    let guard = HostStateGuard::enter_driver(&mut d);
    let out = d.callback(offset, aux, words);
    drop(guard);
    if d.panicked() {
        // The driver reported the panic.
        eprintln!("coil: a C callback panicked on a thread coil did not start");
        std::process::exit(101);
    }
    out
}

/// This thread's runtime, from the [`register`]ed snapshot. `None` before
/// one, or when the program has no native code.
fn start() -> Option<Box<Foreign>> {
    let (ctx, statics) = {
        let s = SNAPSHOT
            .get()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (s.ctx.clone(), s.statics.clone())
    };
    let ThreadSpawnContext {
        program,
        natives,
        shared_print,
        shared_stdout,
        shared_stderr,
        live_threads,
        worker_cap: _,
        reactor,
        io_reactor,
        ffi_base_dir,
        ffi_search_paths,
        dload_gate,
        struct_layouts,
        ffi_recipes,
        statics: _,
        native,
    } = ctx;
    let native = native.filter(|n| n.is_complete())?;
    let mut rt = Runtime::new();
    rt.natives = natives;
    rt.heap
        .owned_mut()
        .set_class_word_kinds(Arc::clone(&program.class_word_kinds));
    rt.heap.owned_mut().set_memory(program.memory);
    rt.heap
        .owned_mut()
        .set_memory_options(program.memory_options);
    crate::collect::swap_static_word_kinds(Arc::clone(&program.static_word_kinds));
    rt.live_threads = live_threads;
    rt.worker_cap = crate::thread::WorkerCap::from_count(reactor.worker_count());
    rt.reactor = reactor;
    rt.io_reactor = io_reactor;
    rt.ffi.base_dir = ffi_base_dir;
    rt.ffi.search_paths = ffi_search_paths;
    rt.ffi.dload_gate = dload_gate;
    rt.ffi.struct_layouts = struct_layouts;
    rt.ffi.recipes = ffi_recipes;
    if let Some(buf) = &shared_print {
        // The test harness's capture, as on a Coil thread.
        crate::io::set_shared_print_redirect(Some(Arc::clone(buf)));
        crate::io::set_shared_stdout_redirect(shared_stdout.clone());
        crate::io::set_shared_stderr_redirect(shared_stderr.clone());
        rt.shared_stdout = shared_stdout;
        rt.shared_stderr = shared_stderr;
    }
    rt.program_strings = Arc::clone(&program.strings);
    rt.program_string_cache = vec![Value::default(); program.strings.len()];
    rt.heap.owned_mut().set_strategy(&native);
    rt.native = Some(Box::new(crate::native::NativeTable::new(Arc::clone(
        &native,
    ))));
    rt.statics = vec![Value::default(); program.static_slot_count as usize];
    for (i, arg) in statics.into_iter().enumerate().take(rt.statics.len()) {
        if let Some(arg) = arg
            && let Ok(v) = crate::thread::spawn_arg_to_value(rt.heap.get_mut(), arg)
        {
            // The static owns its copy (reference counts).
            rt.heap.get_mut().rc_retain(v);
            rt.statics[i] = v;
        }
    }
    let driver_program = DriverProgram {
        startup: Arc::clone(&program.startup),
        main: program.main,
        constants: Arc::clone(&program.constants),
        native,
        debug: Arc::new(program.debug.clone()),
        thread_program: Some(Arc::clone(&program)),
        shared_print,
    };
    Some(Box::new(Foreign {
        rt,
        program: driver_program,
    }))
}
