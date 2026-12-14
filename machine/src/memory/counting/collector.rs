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
        // A `drop` to run, or a suspended generator to close (`None`).
        let drops: Vec<(Value, Option<u32>)> = garbage
            .iter()
            .filter_map(|&o| {
                let pc = if crate::memory::Heap::cycle_closes(o) { None } else { Some(h.rt().pending_finalizer(o)?) };
                Some((Value::from(o.addr()), pc))
            })
            .collect();
        if drops.is_empty() {
            h.rt_mut().heap.free_cycles(&garbage);
            return;
        }
        if pass == 1 {
            // A `drop` made more garbage that owes one: the next collect.
            return;
        }
        let words: Vec<Value> = garbage.iter().map(|o| Value::from(o.addr())).collect();
        for &w in &words {
            h.rt().heap.rc_retain(w);
        }
        // No collection inside the `drop`s: they run on a heap mid-pass.
        let was = std::mem::replace(&mut h.rt_mut().gc_in_progress, true);
        for (val, pc) in drops {
            h.run_pending(val, pc);
        }
        h.rt_mut().gc_in_progress = was;
        for w in words {
            h.rt_mut().heap.rc_drop(w);
        }
    }
}
