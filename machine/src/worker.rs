//! A reactor job (a thread, an auto-par body, a harness case) whose native
//! code covers its whole program runs on the driver over a [`Runtime`] of
//! the worker's own.

use std::cell::RefCell;
use std::sync::Arc;

use common::Value;

use crate::driver::{Driver, DriverProgram};
use crate::memory::Heap;
use crate::reactor::Job;
use crate::runtime::Runtime;
use crate::thread::{HostStateGuard, PortableValue, SharedPrintWriter, ThreadErrorTag};

thread_local! {
    /// Idle job runtimes of this thread: a joining job help-steals another
    /// onto its own thread, so a nest takes several at once.
    static RUNTIMES: RefCell<Vec<Runtime>> = const { RefCell::new(Vec::new()) };
}

/// Whether `job`'s native code covers every body and its entry, so
/// [`run_native_job`] can run it.
pub(crate) fn runs_natively(job: &Job) -> bool {
    let Some(native) = job.native.as_ref().filter(|n| n.is_complete()) else {
        return false;
    };
    let startup = job.test.is_none() || Driver::covers(&job.program.startup, None, native);
    native.lookup(job.entry as usize).is_some() && startup
}

/// [`run_native_job`], linked by the one place a job is built
/// ([`crate::reactor::job_from_spawn_context`]): an AOT program that never
/// makes a job (no thread spawn, `signal` handler or harness case) leaves
/// the job runner out.
static JOBS: std::sync::OnceLock<fn(Job)> = std::sync::OnceLock::new();

/// Link the job runner ([`JOBS`]).
pub(crate) fn link_jobs() {
    let _ = JOBS.set(run_native_job);
}

/// The linked job runner ([`JOBS`]), if any.
pub(crate) fn job_runner() -> Option<fn(Job)> {
    JOBS.get().copied()
}

/// Run `job` (one [`runs_natively`] accepts) on the driver and store its
/// result.
fn run_native_job(job: Job) {
    let mut rt = RUNTIMES
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(Runtime::new);
    run_on(&mut rt, job);
    RUNTIMES.with(|p| {
        let mut pool = p.borrow_mut();
        pool.push(rt);
        // Keep one idle runtime: peak RSS is not every nest depth's.
        pool.truncate(1);
    });
}

fn run_on(rt: &mut Runtime, job: Job) {
    let Job {
        entry,
        args,
        state,
        program,
        natives,
        shared_print,
        shared_stdout,
        shared_stderr,
        live_threads,
        reactor,
        io_reactor,
        ffi_base_dir,
        ffi_search_paths,
        dload_gate,
        struct_layouts,
        ffi_recipes,
        test,
        statics,
        native,
        speculative,
    } = job;
    // Cancelled before it started: nothing to run (#2442).
    if state.cancelled() {
        state.store_result_with_panic(Err(ThreadErrorTag::JoinFailed), None);
        reactor.job_done();
        return;
    }
    let job_scope = crate::thread::JobScope::enter(speculative.then(|| Arc::clone(&state)));
    // The print redirects of a job this thread runs while helping a join
    // are put back after it (as the runtime's job run does).
    let redirected = shared_print.is_some();
    let prev_output = redirected
        .then(|| crate::io::set_output_redirect(None))
        .flatten();
    let prev_shared_print = redirected
        .then(|| crate::io::set_shared_print_redirect(None))
        .flatten();
    let prev_shared_stdout = redirected
        .then(|| crate::io::set_shared_stdout_redirect(None))
        .flatten();
    let prev_shared_stderr = redirected
        .then(|| crate::io::set_shared_stderr_redirect(None))
        .flatten();
    let prev_captures = crate::io::take_captures();
    // A list of its own: a job of an earlier run must not find it.
    rt.speculative_out = crate::thread::SpeculativeOut::default();
    let outer_exit = crate::env::take_exit_request();
    let outer_static_kinds =
        crate::collect::swap_static_word_kinds(Arc::clone(&program.static_word_kinds));
    let mut panic_message = None;
    // The result left in the job's heap for the joiner to take over.
    let mut kept: Option<Value> = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.natives = natives.clone_registry();
        // The job's own heap (#2908): values cross to and from it by
        // pointer (B2.3).
        rt.heap
            .owned_mut()
            .set_class_word_kinds(Arc::clone(&program.class_word_kinds));
        rt.heap.owned_mut().set_memory(program.memory);
        rt.heap
            .owned_mut()
            .set_memory_options(program.memory_options);
        rt.heap.owned_mut().publish_for_threads();
        rt.live_threads = Arc::clone(&live_threads);
        rt.reactor = Arc::clone(&reactor);
        rt.io_reactor = Arc::clone(&io_reactor);
        rt.worker_cap = crate::thread::WorkerCap::from_count(reactor.worker_count());
        rt.ffi.base_dir = ffi_base_dir;
        rt.ffi.search_paths = ffi_search_paths;
        rt.ffi.dload_gate = dload_gate;
        rt.ffi.struct_layouts = struct_layouts;
        rt.ffi.recipes = ffi_recipes;
        rt.ffi.adopted.clear();
        rt.output = None;
        if let Some(buf) = &shared_print {
            rt.output = Some(Box::new(SharedPrintWriter(Arc::clone(buf))));
            if let Some(out) = rt.output.as_mut() {
                crate::io::set_output_redirect(Some(
                    out.as_mut() as *mut (dyn std::io::Write + Send)
                ));
            }
            crate::io::set_shared_print_redirect(Some(Arc::clone(buf)));
            rt.shared_stdout = shared_stdout.clone();
            crate::io::set_shared_stdout_redirect(shared_stdout.clone());
            rt.shared_stderr = shared_stderr.clone();
            crate::io::set_shared_stderr_redirect(shared_stderr.clone());
        }
        rt.program_strings = Arc::clone(&program.strings);
        rt.program_string_cache.clear();
        rt.program_string_cache
            .resize(program.strings.len(), Value::default());
        let native = native.expect("runs_natively checked the native code");
        rt.heap.owned_mut().set_strategy(&native);
        rt.native = Some(Box::new(crate::native::NativeTable::new(Arc::clone(
            &native,
        ))));
        // A job reads the spawner's statics, as on the runtime.
        rt.statics = vec![Value::default(); program.static_slot_count as usize];
        for (i, arg) in statics
            .into_iter()
            .flatten()
            .enumerate()
            .take(rt.statics.len())
        {
            if let Some(arg) = arg {
                crate::thread::install_worker_static(rt.heap.get_mut(), &mut rt.statics[i], arg);
            }
        }
        let driver_program = DriverProgram {
            startup: Arc::clone(&program.startup),
            main: program.main,
            constants: Arc::clone(&program.constants),
            native,
            debug: Arc::new(program.debug.clone()),
            thread_program: Some(Arc::clone(&program)),
            shared_print: shared_print.clone(),
        };
        let mut d = Driver::new(rt, driver_program);
        d.set_quiet(speculative);
        if speculative {
            // On the interpreter a cancel is seen when a slice runs out.
            d.rt.fuel = crate::thread::FUEL_SLICE;
        }
        let guard = HostStateGuard::enter_driver(&mut d);
        // The job writes only its own heap's objects (debug and rc-check).
        let write_scope = crate::memory::OwnerWriteScope::enter(d.rt.heap.get());
        let out = (|| {
            if let Some(test) = &test {
                d.rt.begin_probes(test.probes);
                d.rt.set_step_budget(test.step_budget);
                let ret = crate::reactor::test_on_driver(&mut d, entry, test);
                let hits = d.rt.take_probes();
                let steps = (d.rt.steps_charged(), d.rt.step_budget_hit);
                d.rt.set_step_budget(None);
                let out = crate::reactor::finish_test(
                    d.panicked(),
                    ret,
                    d.rt.heap.get(),
                    test,
                    hits,
                    steps,
                );
                // The case's result (a test body's `Result`) is the job's
                // to release once it is read (reference counts).
                if let Some(v) = ret.filter(|_| !d.panicked()) {
                    d.rt.heap.get_mut().rc_drop(v);
                }
                return Ok(out);
            }
            let child_args =
                crate::thread::WorkerArgs::decode(d.rt.heap.get_mut(), args, speculative)?;
            let ret = d
                .call(entry as usize, child_args.values())
                .map_or_else(Value::default, |(lo, _)| Value::from(lo));
            // Release the job's counts after the call and all unwind pads,
            // including on the language panic path.
            child_args.release(d.rt.heap.get_mut());
            if d.panicked() {
                panic_message = Some(d.take_panic_message());
                return Err(ThreadErrorTag::Panicked);
            }
            let heap = d.rt.heap.get_mut();
            // An object of the job's own: its heap may go to the joiner
            // with it, once the job is done (#2927).
            if adopt_candidate(heap, ret) {
                kept = Some(ret);
                return Ok(PortableValue::Immediate(0));
            }
            let out = crate::thread::value_to_portable(heap, ret);
            heap.rc_drop(ret);
            out
        })();
        drop(write_scope);
        drop(guard);
        out
    }));
    crate::env::restore_exit_request(outer_exit);
    crate::collect::swap_static_word_kinds(outer_static_kinds);
    crate::io::flush_open_captures();
    if redirected {
        crate::io::set_output_redirect(prev_output);
        crate::io::set_shared_print_redirect(prev_shared_print);
        crate::io::set_shared_stdout_redirect(prev_shared_stdout);
        crate::io::set_shared_stderr_redirect(prev_shared_stderr);
    }
    crate::io::restore_captures(prev_captures);
    drop(job_scope);
    // The job's heap goes with its result to the joiner, or the result is
    // shared from it after all.
    let done = rt.finish_isolate();
    let result = match (result, kept) {
        (Ok(Ok(_)), Some(ret)) => Ok(hand_over(done, ret)),
        (r, _) => {
            if let Some(done) = done {
                crate::memory::let_go_of_heap(done);
            }
            r
        }
    };
    let mut stored = match result {
        Ok(Ok(pv)) => Ok(pv),
        Ok(Err(tag)) => Err(tag),
        Err(_) => Err(ThreadErrorTag::JoinFailed),
    };
    if state.cancelled() {
        // Stopped part way: whatever it left is no result (#2442).
        stored = Err(ThreadErrorTag::JoinFailed);
        panic_message = None;
    } else if speculative && stored.is_err() {
        // Its fork-join failed: the arms or chunks after it will not be
        // used. Before the result is stored, so before the fork-join goes
        // on past its join.
        state.cancel_later();
    }
    // The next job on this runtime starts with no budget.
    rt.fuel = u64::MAX;
    rt.step_budget_hit = false;
    state.store_result_with_panic(stored, panic_message);
    reactor.job_done();
    rt.native = None;
    rt.output = None;
}

/// Whether `ret`, a job's result, may leave with the job's heap
/// ([`hand_over`]): an object of the heap's own that no other heap names,
/// in a heap that shares none. What [`Heap::adoptable`] checks once the
/// job is done decides.
fn adopt_candidate(heap: &Heap, ret: Value) -> bool {
    heap.shares_objects()
        && heap.xlive() == 0
        && !crate::thread::is_immediate_value(heap, ret)
        && heap.owns_slot(ret.bits())
        && heap
            .find_object_by_addr(ret.bits())
            .is_some_and(|o| !o.is_xheap())
}

/// The result of a done job whose heap is `done`: the heap itself, taken
/// over by the joiner's ([`PortableValue::Adopted`]), or the result shared
/// from it ([`crate::thread::value_to_portable`]) when it cannot be.
fn hand_over(done: Option<Heap>, ret: Value) -> Result<PortableValue, ThreadErrorTag> {
    let Some(mut done) = done else {
        return Err(ThreadErrorTag::JoinFailed);
    };
    done.promote_young();
    if done.adoptable() {
        return Ok(PortableValue::Adopted(crate::thread::Adoption::new(
            ret, done,
        )));
    }
    let out = crate::thread::value_to_portable(&done, ret);
    done.rc_drop(ret);
    crate::memory::let_go_of_heap(done);
    out
}
