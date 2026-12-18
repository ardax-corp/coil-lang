//! The counting strategy's collector (memory strategies step 3e): the
//! cycle collector's pass over a host's roots, which the core runtime runs
//! through the program's strategy (`crate::collect`'s `strategy_collect`).

use crate::collect::GcHost;

/// The counting strategy's collection: free the garbage cycles counts
/// cannot ([`crate::memory::Heap::cycle_batch`],
/// reference-count plan step 9). Their `drop`s run first, the objects owned
/// meanwhile; a cycle a `drop` let go of is then freed by its counts, and
/// what is left by a second pass. Each pass takes its roots from a root
/// snapshot ([`crate::roots::cycle_roots`]); one that keeps every object
/// ends the collection.
pub(crate) fn collect<H: GcHost + ?Sized>(h: &mut H) {
    cycles(h);
    h.rt_mut().heap.cycles_ran();
}

fn cycles<H: GcHost + ?Sized>(h: &mut H) {
    #[cfg(feature = "rc-check")]
    h.rt().heap.rc_check();
    for pass in 0..2 {
        let Some(roots) = crate::roots::cycle_roots(h) else {
            return;
        };
        let batch = h.rt().heap.cycle_batch(&roots);
        let garbage = batch.garbage;
        if garbage.is_empty() {
            return;
        }
        if matches!(batch.cleanup.as_deref(), Some([])) {
            h.rt_mut().heap.free_cycles(&garbage);
            return;
        }
        // A zero action needs no cleanup, one closes a generator,
        // and a drop PC is biased by two so PC zero remains valid.
        // Merge the certified subset with the address-ordered garbage.
        // Keep zero rows for the existing cycle_drops hook ABI. Only
        // Boolean classifiers lack a disposition, so use the folded Coil
        // release key and the observed suspended-frame fact for them.
        let mut selected = batch
            .cleanup
            .as_deref()
            .map(|rows| rows.iter().copied().peekable());
        let mut drops = Vec::with_capacity(garbage.len());
        for &o in &garbage {
            let due = match &mut selected {
                Some(rows) => rows.next_if_eq(&o.addr()).is_some(),
                None => crate::memory::Heap::cycle_closes(o) || h.rt().heap.release_pending(o),
            };
            let action = if !due {
                0
            } else if crate::memory::Heap::cycle_closes(o) {
                1
            } else {
                // Registration and claim must still agree. A missing
                // binding invalidates the batch before any mutation.
                let Some(pc) = h.rt().pending_finalizer(o) else {
                    return;
                };
                u64::from(pc) + 2
            };
            drops.push([o.addr(), action]);
        }
        if selected.is_some_and(|mut rows| rows.next().is_some()) {
            return;
        }
        let schedule = h
            .rt()
            .heap
            .slab_code()
            .and_then(|code| code.strategy().cycle_drops)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::cycle_drops,
            ));
        let frame = [pass, drops.as_mut_ptr() as u64];
        // SAFETY: compaction writes at most the input length and
        // finishes before any user code can mutate the heap.
        let n =
            unsafe { schedule.call(std::ptr::null(), frame.as_ptr() as u64, drops.len() as u64) };
        if n == u64::MAX {
            return;
        }
        drops.truncate(n as usize);
        if drops.is_empty() {
            h.rt_mut().heap.free_cycles(&garbage);
            return;
        }
        let owners: Vec<u64> = garbage.iter().map(|o| o.addr()).collect();
        crate::collect::run_cleanup(h, &owners, Some(&drops));
    }
}
