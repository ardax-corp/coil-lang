//! `#[realtime]` functions: code such as an audio callback that must never
//! pause at a moment it did not choose (docs/internals/realtime.md).
//!
//! The compiler starts such a function with `realtime_enter(name)` and a
//! `defer` that calls `realtime_exit(token)`. While one runs on a thread,
//! that thread's heap watches ([`Heap::set_watch`]):
//!
//! - native code allocates through the runtime, so every object is counted;
//! - automatic cycle collection waits ([`Heap::set_auto_cycles`]);
//! - auto-par runs its loops on this thread (`thread_par_room` says no
//!   room), never waiting on the shared worker pool;
//! - a host call that may block or do IO is noted ([`note_host`]).
//!
//! On exit the runtime compares the heap's counts with the entry's and
//! reports on stderr, from a function's second call on a thread (the first
//! may warm up) and once per function and kind for the whole process,
//! what the call did that a realtime function should not: allocate, free,
//! grow an array, run a collection, or block. Nothing else changes: the
//! code runs as it would without the attribute.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Mutex;

use common::{EffectFlags, Value};

use crate::memory::Heap;

/// One `#[realtime]` call running on this thread.
struct Frame {
    /// The function's name (a program string the call keeps alive).
    name: Value,
    allocs: u64,
    live: usize,
    grows: u64,
    cycles: u64,
    /// The heap's automatic cycle collection before the call.
    auto_cycles: bool,
    /// The first host call that may block, and how many there were.
    blocked: Option<&'static str>,
    blocks: u32,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    /// The functions (by name word) whose first call on this thread is
    /// done: a first call may warm up (a program string, a static made on
    /// first use, the frame stack above), so only later ones report.
    static WARM: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
}

/// (function, kind) pairs already reported, process-wide.
static REPORTED: Mutex<Option<HashSet<(String, &'static str)>>> = Mutex::new(None);

/// Whether a host native's effects make it unfit for a realtime call: it
/// may park, wait on another thread, do IO, collect or run another program.
fn blocking(effects: EffectFlags) -> bool {
    [
        EffectFlags::SUSPEND,
        EffectFlags::ATTACH_PARK,
        EffectFlags::READ,
        EffectFlags::WRITE,
        EffectFlags::NET,
        EffectFlags::EXEC,
        EffectFlags::GC,
    ]
    .iter()
    .any(|&b| effects.contains(b))
}

/// A host call `id` made while this thread's heap watches: note it when it
/// may block. `thread::Atomic` / `SharedBuffer` cells are fine (one atomic
/// load or store); other thread natives (spawn, join, channels, locks) wait.
pub fn note_host(id: usize) {
    let Some(native) = common::HOST_NATIVES.get(id) else {
        return;
    };
    let cells =
        usize::from(common::THREAD_ATOMIC_NEW_ID)..=usize::from(common::THREAD_BUFFER_COPY_FROM_ID);
    let thread = native.effects.contains(EffectFlags::THREAD) && !cells.contains(&id);
    let sleep = id == usize::from(common::CLOCK_SLEEP_MS_ID);
    if !(thread || sleep || blocking(native.effects)) || id == usize::from(common::REALTIME_EXIT_ID)
    {
        return;
    }
    FRAMES.with(|f| {
        if let Some(top) = f.borrow_mut().last_mut() {
            top.blocks = top.blocks.saturating_add(1);
            top.blocked.get_or_insert(native.name);
        }
    });
}

/// `realtime_enter(name) -> int`: start watching; the token `realtime_exit`
/// takes.
pub fn host_realtime_enter(heap: &mut Heap, args: &[Value]) -> Value {
    let name = args.first().copied().unwrap_or_default();
    let (allocs, live, grows, cycles) = heap.watch_counts();
    let auto_cycles = heap.auto_cycles();
    heap.set_auto_cycles(false);
    heap.set_watch(true);
    let depth = FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        if f.capacity() == 0 {
            // Once per thread, so later calls do not allocate.
            f.reserve(16);
        }
        f.push(Frame {
            name,
            allocs,
            live,
            grows,
            cycles,
            auto_cycles,
            blocked: None,
            blocks: 0,
        });
        f.len() - 1
    });
    Value::from(depth as i64)
}

/// `realtime_exit(token)`: stop watching for the call `token` names (and
/// any a panic left above it), and report what it did.
pub fn host_realtime_exit(heap: &mut Heap, args: &[Value]) -> Value {
    let token = args.first().map_or(0, |v| v.as_int()).max(0) as usize;
    let (allocs, live, grows, cycles) = heap.watch_counts();
    let frames: Vec<Frame> = FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        if token < f.len() {
            f.drain(token..).collect()
        } else {
            Vec::new()
        }
    });
    // The outermost of the frames taken is the call that returns.
    if let Some(frame) = frames.into_iter().next() {
        let warm = WARM.with(|w| !w.borrow_mut().insert(frame.name.raw() as u64));
        let made = allocs.saturating_sub(frame.allocs);
        let net = live as i64 - frame.live as i64;
        let freed = (made as i64 - net).max(0) as u64;
        let grown = grows.saturating_sub(frame.grows);
        let collected = cycles.saturating_sub(frame.cycles);
        let mut found: Vec<(&'static str, String)> = Vec::new();
        if made > 0 {
            found.push((
                "allocated",
                format!("allocated {made} object{}", plural(made)),
            ));
        }
        if freed > 0 {
            found.push(("freed", format!("freed {freed} object{}", plural(freed))));
        }
        if grown > 0 {
            found.push((
                "grew",
                format!("grew array storage {grown} time{}", plural(grown)),
            ));
        }
        if collected > 0 {
            found.push((
                "collected",
                format!(
                    "ran the cycle collector {collected} time{}",
                    plural(collected)
                ),
            ));
        }
        if let Some(first) = frame.blocked {
            found.push((
                "blocked",
                format!(
                    "made {} host call{} that may block or do IO (first: `{first}`)",
                    frame.blocks,
                    plural(u64::from(frame.blocks))
                ),
            ));
        }
        if warm && !found.is_empty() {
            report(heap, frame.name, found);
        }
        heap.set_auto_cycles(frame.auto_cycles);
    }
    let outer = FRAMES.with(|f| !f.borrow().is_empty());
    if !outer {
        heap.set_watch(false);
    }
    Value::default()
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Print what a call did, once per function and kind for the process.
fn report(heap: &Heap, name: Value, found: Vec<(&'static str, String)>) {
    let name = crate::io::value_as_string(heap, name).unwrap_or_else(|_| "?".to_string());
    let mut reported = REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = reported.get_or_insert_with(HashSet::new);
    let fresh: Vec<String> = found
        .into_iter()
        .filter(|(kind, _)| seen.insert((name.clone(), kind)))
        .map(|(_, text)| text)
        .collect();
    drop(reported);
    if !fresh.is_empty() {
        eprintln!(
            "coil: realtime fn `{name}` {} in one call (reported once)",
            fresh.join(", ")
        );
    }
}

/// The host wiring of the two natives, after `gc_set_auto_collect`
/// (archive 8.43).
pub const REALTIME_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::REALTIME_ENTER_NATIVE, 1, host_realtime_enter),
    (common::REALTIME_EXIT_NATIVE, 1, host_realtime_exit),
];
