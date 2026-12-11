//! Heaps that outlive their thread (B2.3 of `docs/internals/send-sync.md`).
//!
//! A thread heap whose job ends while other heaps still name some of its
//! objects ([`FLAG_XHEAP`](super::FLAG_XHEAP), counted per heap id) cannot
//! go: its chunks hold those objects. It becomes an orphan instead, kept
//! here. The last owner of one of its objects going on another thread hands
//! it over as for a live heap ([`super::remote_free`]); any thread's next
//! safepoint then frees what was handed over ([`reap_orphans`]), and an
//! orphan with no such object left alive goes. A `drop` such an object
//! owes is not run there: no program runs on an orphan, so that object and
//! its heap stay.

use std::sync::Mutex;

use super::Heap;

/// An orphan heap: only [`ORPHANS`]' lock reaches it.
struct Orphan(Box<Heap>);

// SAFETY: an orphan is touched only under [`ORPHANS`]' lock, by one thread
// at a time, and nothing else holds a reference into its state.
unsafe impl Send for Orphan {}

static ORPHANS: Mutex<Vec<Orphan>> = Mutex::new(Vec::new());

/// Keep `heap`, whose thread is done, while other heaps name objects of it;
/// drop it when none do.
pub fn adopt_orphan(mut heap: Heap) {
    heap.drain_remote_frees();
    if heap.xlive() == 0 {
        return;
    }
    heap.set_orphaned(true);
    ORPHANS.lock().unwrap_or_else(|e| e.into_inner()).push(Orphan(Box::new(heap)));
    // Something may have been handed over before it was marked.
    reap_orphans_now();
}

/// A done job's heap: kept as an orphan while objects of it other threads
/// name are alive (B2.3); otherwise it goes here.
pub fn let_go_of_heap(done: Heap) {
    if done.xlive() > 0 || done.slab_remote_frees_due() {
        adopt_orphan(done);
    }
}

/// Free what other threads handed the orphans, and drop an orphan once no
/// other heap names any object of it. Cheap when nothing was handed over.
#[inline]
pub fn reap_orphans() {
    if super::slab::take_orphan_due() {
        reap_orphans_now();
    }
}

fn reap_orphans_now() {
    // Another thread reaping: it sees what is due when it is done (the
    // mark was set again by any later hand-over).
    let Ok(mut list) = ORPHANS.try_lock() else { return };
    list.retain_mut(|Orphan(heap)| {
        heap.drain_remote_frees();
        heap.xlive() > 0
    });
}

/// How many orphan heaps there are (tests).
#[cfg(test)]
pub(crate) fn orphan_count() -> usize {
    ORPHANS.lock().unwrap_or_else(|e| e.into_inner()).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{ObjString, Object};

    /// A heap adopted while another heap still names one of its objects
    /// lives on until that owner goes, then is reaped.
    #[test]
    fn an_orphan_goes_once_its_last_shared_object_is_freed() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.publish_for_threads();
        let (s, _) = heap.alloc(ObjString::from("kept"), Object::String);
        s.rc_set_count(1);
        s.set_shared();
        s.set_xheap();
        heap.xlive_add(1);
        let addr = s.addr();
        let before = orphan_count();
        adopt_orphan(heap);
        assert_eq!(orphan_count(), before + 1, "another heap still names the string");
        // That owner goes on another thread, which hands the string over.
        std::thread::spawn(move || {
            // SAFETY: the owner held keeps the string alive.
            let o = unsafe { Object::from_header(addr) }.unwrap();
            assert!(o.rc_dec_atomic());
            assert!(crate::memory::remote_free(addr));
        })
        .join()
        .unwrap();
        reap_orphans();
        assert_eq!(orphan_count(), before, "the orphan is gone");
        assert_eq!(crate::memory::published_owner(addr), None);
    }
}
