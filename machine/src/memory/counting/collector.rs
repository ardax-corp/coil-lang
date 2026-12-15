//! The counting strategy's collector (memory strategies step 3e): the
//! cycle collector's pass over a host's roots, which the core runtime runs
//! through the program's strategy (`crate::collect`'s `strategy_collect`).

use common::Value;

use crate::collect::{GcHost, for_each_root};

/// The counting strategy's collection: free the garbage cycles counts
/// cannot ([`crate::memory::Heap::cycle_garbage`],
/// reference-count plan step 9). Their `drop`s run first, the objects owned
/// meanwhile; a cycle a `drop` let go of is then freed by its counts, and
/// what is left by a second pass.
pub(crate) fn collect<H: GcHost + ?Sized>(h: &mut H) {
    cycles(h);
    h.rt_mut().heap.cycles_ran();
}

fn cycles<H: GcHost + ?Sized>(h: &mut H) {
    #[cfg(feature = "rc-check")]
    h.rt().heap.rc_check();
    for pass in 0..2 {
        let mut roots = Vec::new();
        for_each_root(h, &mut |addr, _| roots.push(addr));
        let garbage = h.rt().heap.cycle_garbage(&roots);
        if garbage.is_empty() {
            return;
        }
        // A zero action needs no cleanup, one closes a generator,
        // and a drop PC is biased by two so PC zero remains valid.
        let mut drops: Vec<[u64; 2]> = garbage.iter().map(|&o| {
            let action = if crate::memory::Heap::cycle_closes(o) { 1 } else { h.rt().pending_finalizer(o).map_or(0, |pc| u64::from(pc) + 2) };
            [o.addr(), action]
        }).collect();
        if let Some(schedule) = h.rt().heap.slab_code().and_then(|code| code.strategy().cycle_drops) {
            let frame = [pass, drops.as_mut_ptr() as u64];
            // SAFETY: compaction writes at most the input length and
            // finishes before any user code can mutate the heap.
            let n = unsafe { schedule.call(std::ptr::null(), frame.as_ptr() as u64, drops.len() as u64) };
            if n == u64::MAX {
                return;
            }
            drops.truncate(n as usize);
        } else {
            drops.retain(|row| row[1] != 0);
            if pass != 0 && !drops.is_empty() {
                return;
            }
        }
        if drops.is_empty() {
            h.rt_mut().heap.free_cycles(&garbage);
            return;
        }
        let words: Vec<Value> = garbage.iter().map(|o| Value::from(o.addr())).collect();
        for &w in &words {
            h.rt().heap.rc_retain(w);
        }
        // No collection inside the `drop`s: they run on a heap mid-pass.
        let was = std::mem::replace(&mut h.rt_mut().gc_in_progress, true);
        for [addr, action] in drops {
            h.run_pending(Value::from(addr), action.checked_sub(2).map(|pc| pc as u32));
        }
        h.rt_mut().gc_in_progress = was;
        for w in words {
            h.rt_mut().heap.rc_drop(w);
        }
    }
}
