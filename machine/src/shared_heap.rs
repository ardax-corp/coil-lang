//! The shared-heap steal epoch of auto-par forks.
//!
//! Counted-loop chunks and call-fork arms run as stolen jobs on one
//! [`Heap`] and several stacks. The cycle collector does not run during the
//! epoch; a job that would need it aborts to the sequential fallback. What a
//! job is handed was proved `Sync` by the compiler, so every word goes by
//! pointer; a run with a debugger attached spawns isolate jobs instead. See
//! `docs/internals/send-sync.md`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::memory::Heap;

/// One steal epoch: several stacks, one Heap, no in-epoch collect.
pub struct SharedHeapEpoch {
    heap: *mut Heap,
    alloc_lock: Mutex<()>,
    /// Inflight shared jobs (spawn +1, join −1). Epoch ends at 0.
    pub(crate) jobs: AtomicUsize,
    aborted: AtomicBool,
}

unsafe impl Send for SharedHeapEpoch {}
unsafe impl Sync for SharedHeapEpoch {}

impl SharedHeapEpoch {
    pub fn new(heap: *mut Heap) -> Arc<Self> {
        Arc::new(Self {
            heap,
            alloc_lock: Mutex::new(()),
            jobs: AtomicUsize::new(0),
            aborted: AtomicBool::new(false),
        })
    }

    pub fn heap_ptr(&self) -> *mut Heap {
        self.heap
    }

    pub fn alloc_lock(&self) -> &Mutex<()> {
        &self.alloc_lock
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}
