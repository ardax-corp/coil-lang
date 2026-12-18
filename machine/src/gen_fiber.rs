//! Generators whose body is native code, over whatever runs the program
//! (the native driver). The model is in
//! `docs/internals/native.md` ("Generator bodies").
//!
//! A generator whose body compiled (`NativeEntry::generator`) runs that body
//! on a fiber of its own: a resume runs the fiber until the body yields
//! (`coil_native_yield` suspends it) or returns. While it is suspended the
//! generator object owns the fiber (`ObjCoroutine::native`). The fiber's
//! frames own counts for the words they hold, as any frame does; nothing
//! moves, so a resume goes on with them as they were.

use common::Value;

use crate::memory::{CoroState, Object, RefCoroutine};
use crate::runtime::Runtime;

/// What a native generator's resume gave.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(crate) enum GenStep {
    /// It yielded this word.
    Yielded(Value),
    /// Its body returned this word (it is done).
    Returned(Value),
    /// Its body panicked (it is done).
    Panicked(crate::native::NativePanic),
    /// Its task waits inside it: the resume happens again on the wake.
    Waiting,
}

/// What generator fibers need from the host that runs them.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(crate) trait GenHost {
    fn rt(&mut self) -> &mut Runtime;
    /// Stacks of finished generator fibers, for the next ones.
    #[cfg(not(target_family = "wasm"))]
    fn gen_stacks(&mut self) -> &mut Vec<crate::stacks::FiberStack>;
    /// Generators whose native body runs now, innermost last: roots
    /// (pinned) while their fibers run.
    fn gen_running(&mut self) -> &mut Vec<Value>;
    /// The host as native code reaches it.
    fn native_env(&mut self) -> crate::native::NativeEnv;
    /// A fiber runs (`true`) or stopped (`false`): the host's code under
    /// the body runs nested meanwhile.
    fn nest(&mut self, _entered: bool) {}
    /// The wake (word and `RESUME_*`) on its way down to a parked wait.
    fn pending_wake(&mut self) -> Option<&mut Option<(u64, u64)>> {
        None
    }
    /// Whether a task may switch from inside a generator's fiber (the
    /// native driver's tasks can; the runtime's cannot).
    fn switches_in_fibers(&self) -> bool {
        false
    }
}

/// The table grants only access to the exact continuation's home view
/// and a single registration for its cleanup. No count changes on park.
const PARK_TRANSFERS: &[u8; 32] = include_bytes!(concat!(env!("OUT_DIR"), "/park_transfers.bin"));

/// Task loans have their own action bit, separate from generator close.
pub(crate) fn lend_wait(complete: bool, blocked: bool) -> bool {
    let key = (usize::from(complete) << 1) | (usize::from(blocked) << 4);
    PARK_TRANSFERS[key] & 4 != 0
}

fn on_stop(
    homes: crate::native::YieldHomes,
    yielded: bool,
    cleanup: bool,
    registered: bool,
) -> ((u64, u64), bool) {
    // An empty map is known. A missing map never lends a view.
    let complete =
        homes.base != 0 && (homes.base != crate::native::GEN_FRAME_EMPTY || homes.mask == 0);
    let key = usize::from(yielded)
        | (usize::from(complete) << 1)
        | (usize::from(cleanup) << 2)
        | (usize::from(registered) << 3);
    let plan = PARK_TRANSFERS[key];
    let view = if plan & 1 != 0 {
        (homes.base, homes.mask)
    } else {
        (0, 0)
    };
    (view, plan & 2 != 0)
}

fn publish<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    fiber: Box<crate::native::GenFiber>,
    homes: crate::native::YieldHomes,
    yielded: bool,
) {
    let c = gc.payload_mut();
    debug_assert!(c.started && c.native.is_none() && c.frame == (0, 0));
    let (view, arm) = on_stop(homes, yielded, fiber.cleanup, c.closeable);
    // The body owns the arguments now. The driver cannot run a callback
    // between installing the continuation and publishing its homes.
    c.saved_stack.clear();
    c.saved_live_mask = 0;
    c.state = CoroState::Suspended;
    c.native = Some(fiber);
    c.frame = view;
    if arm {
        c.closeable = true;
        let rt = h.rt();
        rt.closeables = true;
        rt.heap.note_closeable(Object::Coroutine(gc));
    }
}

/// Resume and abandonment consume the same continuation. Revoke its
/// collector view before any operation can run or free that frame.
fn withdraw(gc: RefCoroutine) -> Option<Box<crate::native::GenFiber>> {
    let c = gc.payload_mut();
    c.frame = (0, 0);
    c.native.take()
}

/// Mark `coro` done.
pub(crate) fn finish(coro: RefCoroutine) {
    let c = coro.payload_mut();
    c.state = CoroState::Done;
    c.saved_stack.clear();
    c.frame = (0, 0);
}

/// Run `fiber` on with `send` (a close when `closing`): the yield or the
/// body's outcome.
#[cfg(not(target_family = "wasm"))]
fn run_fiber<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    fiber: &mut crate::native::GenFiber,
    send: Option<u64>,
    closing: bool,
) -> corosensei::CoroutineResult<(u64, crate::native::YieldHomes), crate::native::NativeOutcome> {
    h.gen_running().push(Value::from(gc.as_ptr() as u64));
    h.nest(true);
    let saved_limit = crate::stacks::FIBER_STACK_LIMIT.replace(fiber.stack_limit);
    let saved_yielder = crate::native::GEN_YIELDER.replace(fiber.yielder);
    crate::native::GEN_CLOSING.set(closing);
    crate::stacks::fiber_switch_fence(std::ptr::from_mut(h));
    let base = fiber.stack_base;
    crate::conservative::enter(base);
    let out = fiber.coro.as_mut().expect("a generator fiber").resume(send);
    crate::conservative::leave();
    if matches!(out, corosensei::CoroutineResult::Return(_)) {
        crate::conservative::forget(base);
    }
    crate::native::GEN_CLOSING.set(false);
    fiber.yielder = crate::native::GEN_YIELDER.replace(saved_yielder);
    crate::stacks::FIBER_STACK_LIMIT.set(saved_limit);
    h.nest(false);
    h.gen_running().pop();
    out
}

/// Resume generator `gc` with `send` when its body runs natively: `None`
/// when the host's other engine runs it (no native body, started there,
/// or the body bailed before its first yield).
pub(crate) fn step<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    send: Option<u64>,
) -> Option<GenStep> {
    if crate::native::parks() {
        return step_parked(h, gc, send);
    }
    #[cfg(not(target_family = "wasm"))]
    return step_fiber(h, gc, send);
    #[cfg(target_family = "wasm")]
    None
}

/// Run `gc`'s body on from `call`, or from the start.
fn run_parked<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    go: impl FnOnce(&crate::native::NativeEnv) -> crate::native::NativeOutcome,
) -> crate::native::NativeOutcome {
    h.gen_running().push(Value::from(gc.as_ptr() as u64));
    h.nest(true);
    let env = h.native_env();
    let out = go(&env);
    h.nest(false);
    h.gen_running().pop();
    out
}

/// [`step`] where generators park: a resume runs the body until a yield
/// leaves its frames on the heap.
fn step_parked<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    send: Option<u64>,
) -> Option<GenStep> {
    let parked = withdraw(gc).and_then(|mut f| f.call.take());
    let outcome = match parked {
        Some(call) => {
            let wake = h.pending_wake().and_then(|w| {
                if call.kind == crate::native::PARK_WAIT {
                    w.take()
                } else {
                    *w
                }
            });
            let (word, how) = match (call.kind, wake) {
                (crate::native::PARK_YIELD, _) => (
                    send.unwrap_or_default(),
                    if send.is_some() {
                        crate::native::RESUME_VALUE
                    } else {
                        crate::native::RESUME_MISSING
                    },
                ),
                (crate::native::PARK_WAIT, Some(wake)) => wake,
                (_, Some(_)) => (0, crate::native::RESUME_RETRY),
                (_, None) => {
                    // Its task waits in it: this resume is someone else's.
                    gc.payload_mut().native = Some(Box::new(crate::native::GenFiber::parked(call)));
                    return None;
                }
            };
            run_parked(h, gc, |env| call.resume(word, how, env))
        }
        None => {
            let coro = gc.as_ref();
            if coro.started || coro.state != CoroState::Suspended {
                return None;
            }
            let table = h.rt().native.as_deref_mut()?;
            // A `gen fn` with no `yield` is a plain body: it runs the same way,
            // so a wait in it parks with its task.
            let entry = table.lookup(coro.resume_ip)?;
            if coro.saved_stack.len() < entry.reads as usize {
                return None;
            }
            table.hits += 1;
            let mut words = vec![0u64; entry.arity as usize];
            for (w, v) in words.iter_mut().zip(coro.saved_stack.iter()) {
                *w = v.bits();
            }
            // The body owns its arguments from here on, as a fiber's does.
            gc.payload_mut().started = true;
            run_parked(h, gc, |env| crate::native::call(&entry, &words, env))
        }
    };
    match outcome {
        crate::native::NativeOutcome::Parked(mut call, word) => {
            let waiting = call.kind != crate::native::PARK_YIELD;
            let homes = std::mem::take(&mut call.homes);
            publish(
                h,
                gc,
                Box::new(crate::native::GenFiber::parked(call)),
                homes,
                !waiting,
            );
            Some(if waiting {
                GenStep::Waiting
            } else {
                GenStep::Yielded(Value::from(word))
            })
        }
        crate::native::NativeOutcome::Done(r) => {
            finish(gc);
            Some(GenStep::Returned(Value::from(r.lo)))
        }
        crate::native::NativeOutcome::Panicked(p) => {
            finish(gc);
            Some(GenStep::Panicked(p))
        }
    }
}

/// [`close`] where generators park.
fn close_parked<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
) -> Option<Vec<crate::native::NativePad>> {
    let parked = withdraw(gc).and_then(|mut f| f.call.take());
    let Some(call) = parked else {
        finish(gc);
        return None;
    };
    if !call.cleanup() {
        finish(gc);
        return None;
    }
    let out = run_parked(h, gc, |env| {
        call.resume(0, crate::native::RESUME_CLOSE, env)
    });
    finish(gc);
    match out {
        crate::native::NativeOutcome::Panicked(p) if !p.pads.is_empty() => Some(p.pads),
        _ => None,
    }
}

#[cfg(not(target_family = "wasm"))]
fn step_fiber<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
    send: Option<u64>,
) -> Option<GenStep> {
    let mut fiber = match withdraw(gc) {
        Some(f) => f,
        None => new_fiber(h, gc)?,
    };
    gc.payload_mut().started = true;
    match run_fiber(h, gc, &mut fiber, send, false) {
        corosensei::CoroutineResult::Yield((v, homes)) => {
            publish(h, gc, fiber, homes, true);
            Some(GenStep::Yielded(Value::from(v)))
        }
        corosensei::CoroutineResult::Return(outcome) => {
            recycle(h, &mut fiber);
            match outcome {
                crate::native::NativeOutcome::Done(r) => {
                    finish(gc);
                    Some(GenStep::Returned(Value::from(r.lo)))
                }
                crate::native::NativeOutcome::Panicked(p) => {
                    finish(gc);
                    Some(GenStep::Panicked(p))
                }
                // Fibers switch: nothing parks on one.
                crate::native::NativeOutcome::Parked(..) => {
                    unreachable!("a parked call on a fiber")
                }
            }
        }
    }
}

/// A fiber for unstarted generator `gc`, when its body compiled.
#[cfg(not(target_family = "wasm"))]
fn new_fiber<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
) -> Option<Box<crate::native::GenFiber>> {
    let coro = gc.as_ref();
    if coro.started || coro.state != CoroState::Suspended {
        return None;
    }
    let switches = h.rt().sched.is_some() && !h.switches_in_fibers();
    let rt = h.rt();
    let table = rt.native.as_deref_mut()?;
    let entry = table.lookup(coro.resume_ip).filter(|e| e.generator)?;
    // Its runtime code could not switch tasks from a fiber of its own.
    if entry.suspends && switches {
        return None;
    }
    let n = coro.saved_stack.len();
    if n < entry.reads as usize {
        return None;
    }
    table.hits += 1;
    let mut words = vec![0u64; entry.arity as usize];
    for (w, v) in words.iter_mut().zip(coro.saved_stack.iter()) {
        *w = v.bits();
    }
    let stack = match h.gen_stacks().pop() {
        Some(s) => s,
        None => crate::stacks::FiberStack::new(
            &h.rt().native.as_ref()?.code,
            crate::stacks::GEN_STACK_BYTES,
        )?,
    };
    use corosensei::stack::Stack as _;
    let stack_limit = stack.limit().get() + 64 * 1024;
    let stack_base = stack.base().get();
    let env = h.native_env();
    let coro = crate::native::GenCoro::with_stack(stack, move |yielder, _first| {
        crate::native::GEN_YIELDER.set(std::ptr::from_ref(yielder).cast());
        crate::native::call(&entry, &words, &env)
    });
    let cleanup = entry.cleanup;
    Some(Box::new(crate::native::GenFiber {
        coro: Some(coro),
        stack_limit,
        stack_base,
        yielder: std::ptr::null(),
        call: None,
        cleanup,
    }))
}

/// Close suspended generator `gc`, whose body runs natively: resume its
/// fiber to unwind from the yield it waits at. The armed `defer`s it
/// collected are the host's to run (`None`: there are none). The
/// generator is done either way.
pub(crate) fn close<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
) -> Option<Vec<crate::native::NativePad>> {
    if crate::native::parks() {
        return close_parked(h, gc);
    }
    #[cfg(not(target_family = "wasm"))]
    return close_fiber(h, gc);
    #[cfg(target_family = "wasm")]
    None
}

#[cfg(not(target_family = "wasm"))]
fn close_fiber<H: GenHost + ?Sized>(
    h: &mut H,
    gc: RefCoroutine,
) -> Option<Vec<crate::native::NativePad>> {
    let Some(mut fiber) = withdraw(gc) else {
        finish(gc);
        return None;
    };
    if !fiber.cleanup {
        // Nothing to unwind: its stack is dropped with it.
        finish(gc);
        return None;
    }
    let out = run_fiber(h, gc, &mut fiber, None, true);
    finish(gc);
    let pads = match out {
        corosensei::CoroutineResult::Return(crate::native::NativeOutcome::Panicked(p)) => {
            recycle(h, &mut fiber);
            p.pads
        }
        // A body cannot yield or return from its unwind; drop the rest.
        corosensei::CoroutineResult::Return(_) => {
            recycle(h, &mut fiber);
            Vec::new()
        }
        corosensei::CoroutineResult::Yield(_) => Vec::new(),
    };
    (!pads.is_empty()).then_some(pads)
}

/// Keep a finished generator fiber's stack for the next fiber.
#[cfg(not(target_family = "wasm"))]
fn recycle<H: GenHost + ?Sized>(h: &mut H, fiber: &mut crate::native::GenFiber) {
    if let Some(coro) = fiber.coro.take() {
        let stacks = h.gen_stacks();
        if stacks.len() < 8 {
            stacks.push(coro.into_stack());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{GEN_FRAME_EMPTY, NativeCtx, YieldHomes};

    #[test]
    fn parked_homes_belong_to_one_stop_and_registration_is_independent() {
        let slots = [0u64; 2];
        let base = slots.as_ptr() as u64;
        let mut ctx = NativeCtx::new(0);
        ctx.gen_homes = base;
        ctx.gen_mask = 3;
        let first = YieldHomes::take(&mut ctx);
        assert_eq!((ctx.gen_homes, ctx.gen_mask), (0, 0));
        assert_eq!(on_stop(first, true, true, false), ((base, 3), true));
        // A later suspension without a complete map cannot reuse it.
        assert_eq!(
            on_stop(YieldHomes::take(&mut ctx), true, true, true),
            ((0, 0), false)
        );
        assert_eq!(
            on_stop(YieldHomes::default(), true, true, false),
            ((0, 0), true)
        );
        ctx.gen_homes = GEN_FRAME_EMPTY;
        assert_eq!(
            on_stop(YieldHomes::take(&mut ctx), true, false, false),
            ((GEN_FRAME_EMPTY, 0), false)
        );
        // A task wait does not lend a generator frame to the collector.
        ctx.gen_homes = base;
        ctx.gen_mask = 1;
        assert_eq!(
            on_stop(YieldHomes::take(&mut ctx), false, true, false),
            ((0, 0), true)
        );
    }
}
