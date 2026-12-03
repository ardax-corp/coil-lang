//! `thread::Atomic` (archive 8.32): an `int` cell that every thread reads
//! and writes in place, with sequentially consistent ordering. The cell is
//! the atomic of a `Mutex<int>` handle's shared inner
//! ([`crate::thread::MutexInner::atomic`]), so it crosses `spawn`,
//! channels and captures as the handle does, and lives while any thread
//! holds it. `compiler/src/prelude/thread_locks.coil` wraps it in the
//! `Atomic` class. See `docs/internals/send-sync.md`, "Atomic".

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use common::Value;

use crate::memory::{Heap, Object, ObjThreadMutex};
use crate::thread::MutexInner;

/// The cell under `cell`'s handle. Only the prelude's `Atomic` makes these
/// calls, always with its own handle.
fn cell(heap: &Heap, cell: Value) -> &AtomicI64 {
    match heap.find_object_by_addr(cell.bits()) {
        // SAFETY: the caller's argument keeps the handle, and so its
        // inner, alive for the call.
        Some(Object::Mutex(gc)) => unsafe { &*(gc.as_ref().inner.atomic() as *const AtomicI64) },
        _ => panic!("thread::Atomic: not an atomic cell"),
    }
}

/// `atomic_new(v)`: a new cell holding `v`.
pub fn host_atomic_new(heap: &mut Heap, args: &[Value]) -> Value {
    let inner = Arc::new(MutexInner::new_atomic(args[0].as_int()));
    let (obj, _) = heap.alloc(ObjThreadMutex { inner }, Object::Mutex);
    Value::from(obj.addr())
}

/// `atomic_load(c)`: the cell's value.
pub fn host_atomic_load(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cell(heap, args[0]).load(Ordering::SeqCst))
}

/// `atomic_store(c, v)`.
pub fn host_atomic_store(heap: &mut Heap, args: &[Value]) -> Value {
    cell(heap, args[0]).store(args[1].as_int(), Ordering::SeqCst);
    Value::from(0i64)
}

/// `atomic_add(c, v)`: add `v`, wrapping; the value before.
pub fn host_atomic_add(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cell(heap, args[0]).fetch_add(args[1].as_int(), Ordering::SeqCst))
}

/// `atomic_swap(c, v)`: the value before.
pub fn host_atomic_swap(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cell(heap, args[0]).swap(args[1].as_int(), Ordering::SeqCst))
}

/// `atomic_cas(c, expected, new)`: the value seen; the store happened when
/// it is `expected`.
pub fn host_atomic_cas(heap: &mut Heap, args: &[Value]) -> Value {
    let (expected, new) = (args[1].as_int(), args[2].as_int());
    let seen = cell(heap, args[0])
        .compare_exchange(expected, new, Ordering::SeqCst, Ordering::SeqCst)
        .unwrap_or_else(|v| v);
    Value::from(seen)
}

/// HostInvoke wiring for the cell, after `#[owned]` extern strings.
pub const ATOMICS_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::THREAD_ATOMIC_NEW_NATIVE, 1, host_atomic_new),
    (common::THREAD_ATOMIC_LOAD_NATIVE, 1, host_atomic_load),
    (common::THREAD_ATOMIC_STORE_NATIVE, 2, host_atomic_store),
    (common::THREAD_ATOMIC_ADD_NATIVE, 2, host_atomic_add),
    (common::THREAD_ATOMIC_SWAP_NATIVE, 2, host_atomic_swap),
    (common::THREAD_ATOMIC_CAS_NATIVE, 3, host_atomic_cas),
];
