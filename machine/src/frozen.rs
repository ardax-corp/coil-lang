//! The frozen arena behind `thread::Shared<T>`: one process-wide heap that
//! holds deep copies of `Sync` values, which every thread reads in place.
//!
//! [`freeze`] copies a value's graph into the arena (the walk a `spawn`
//! argument takes, [`crate::thread::value_to_portable`]) and marks every
//! object there immortal and shared: no thread ever changes a count in the
//! arena, and a write through any name copies out first, as a write to a
//! shared value does anywhere. The arena lives as long as the program: a
//! thread heap may hold a word into it that it never counted, so no point
//! is safe to free it at.
//!
//! The arena heap is published ([`Heap::publish`]): its chunks sit in the
//! process-wide chunk directory, which a thread heap's lookups
//! ([`Heap::find_object_by_addr`] and the typed `*_at` reads) fall back
//! to, so an arena object reads like one of the heap's own; the count
//! paths do not (an arena object is immortal anyway).

use std::sync::{Mutex, OnceLock};

use common::Value;

use crate::memory::Heap;
use crate::thread::{ThreadErrorTag, portable_to_value};

/// The arena: allocated once, leaked, and only written under [`ARENA`]'s
/// lock. Readers on any thread go through [`arena_ref`], which the slab's
/// chunk directory supports alongside the one writer.
struct Arena {
    heap: *mut Heap,
    /// The arena heap's id in the process-wide chunk directory.
    id: crate::memory::HeapId,
    write: Mutex<()>,
}

// SAFETY: the heap is written only under `write`; reads go through the
// slab's chunk directory, which takes one writer and concurrent readers.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

static ARENA: OnceLock<Arena> = OnceLock::new();

fn arena() -> &'static Arena {
    ARENA.get_or_init(|| {
        let heap: *mut Heap = Box::into_raw(Box::default());
        // SAFETY: just leaked, and not yet visible to any other thread.
        let id = unsafe { (*heap).publish() };
        Arena { heap, id, write: Mutex::new(()) }
    })
}

/// Copy `v`'s graph into the arena and return its word there. A value that
/// is no object (an `int`, a unit variant) or already frozen comes back as
/// it is. `Err` for a value the cross-thread copy refuses (a function, a
/// stream); the type checker's `Sync` bound rules those out.
pub fn freeze(src: &Heap, v: Value) -> Result<Value, ThreadErrorTag> {
    if contains(v.bits()) || src.find_object_by_addr(v.bits()).is_none() {
        return Ok(v);
    }
    // A copy even when `src` shares objects with threads: the caller's own
    // object, marked shared, is no frozen value (#3661).
    let portable = crate::thread::value_to_portable_copy(src, v)?;
    let a = arena();
    let _write = a.write.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the one writer, under `write`.
    let heap = unsafe { &mut *a.heap };
    let frozen = portable_to_value(heap, portable)?;
    // Nothing in the arena is ever collected or moved: old, immortal, and
    // shared, so a write anywhere copies out of it.
    heap.promote_young();
    let mut stack = vec![frozen.bits()];
    while let Some(addr) = stack.pop() {
        let Some(obj) = heap.find_object_by_addr(addr) else {
            continue;
        };
        if obj.rc_count() == crate::memory::COUNT_IMMORTAL && obj.is_shared() {
            continue;
        }
        obj.rc_set_immortal();
        obj.set_shared();
        obj.for_each_reference(heap, &mut |child, _| stack.push(child));
    }
    Ok(frozen)
}

/// The arena's unit variant of `tag` (B2.3): a heap that shares objects
/// with other threads takes its unit variants from here
/// ([`Heap::publish_for_threads`]), so a value naming one never ties a
/// thread heap's life to it.
pub fn unit_enum(tag: u32) -> crate::memory::Object {
    let a = arena();
    let _write = a.write.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the one writer, under `write`.
    let heap = unsafe { &mut *a.heap };
    let obj = heap.immortal_unit_enum(tag);
    // Old like the rest of the arena: nothing moves or frees it.
    heap.promote_young();
    obj.set_shared();
    obj
}

/// The arena's interned copy of the program string `data`: a heap that
/// shares objects with other threads takes its constants from here, so a
/// value naming one crosses by pointer whichever heap made it.
pub fn program_string(data: &str) -> crate::memory::Object {
    let a = arena();
    let _write = a.write.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the one writer, under `write`.
    let heap = unsafe { &mut *a.heap };
    let obj = crate::memory::Object::String(heap.intern_str(data));
    heap.promote_young();
    obj.rc_set_immortal();
    obj.set_shared();
    #[cfg(feature = "string-audit")]
    eprintln!("cache-policy published");
    obj
}

/// `prelude::thread::freeze(v) -> T`: [`freeze`] as a host native. A value
/// the copy refuses panics; the type checker's `Sync` bound on
/// `Shared::new` leaves none.
pub fn host_freeze(heap: &mut Heap, args: &[Value]) -> Result<Value, String> {
    let v = args.first().copied().unwrap_or(Value::from(0i64));
    freeze(heap, v).map_err(|e| format!("thread::Shared::new: the value cannot be shared ({e:?})"))
}

fn host_freeze_value(heap: &mut Heap, args: &[Value]) -> Value {
    host_freeze(heap, args).unwrap_or_else(|e| panic!("{e}"))
}

/// HostInvoke wiring for [`host_freeze`] (archive 8.21), last.
pub const FREEZE_WIRING: &[(&str, usize, crate::HostValueFn)] = &[(common::THREAD_FREEZE_NATIVE, 1, host_freeze_value)];

/// Whether `addr` is an object slot in the arena.
#[inline]
pub fn contains(addr: u64) -> bool {
    ARENA.get().is_some_and(|a| crate::memory::published_owner(addr) == Some(a.id))
}

/// The arena object at `addr`, if there is one.
#[cfg(test)]
fn find(addr: u64) -> Option<crate::memory::Object> {
    // SAFETY: an arena slot; the arena is never freed.
    contains(addr).then(|| unsafe { crate::memory::Object::from_header(addr) }).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{ObjArray, Object};

    #[test]
    fn frozen_graph_is_immortal_shared_and_readable_from_threads() {
        let mut heap = Heap::default();
        let s = heap.alloc_string("leaf".to_string());
        let leaf = Value::from(s.as_ptr() as *mut u8 as u64);
        let (arr, _) = heap.alloc(ObjArray::from_values(vec![leaf, Value::from(7u64 << 1)], &heap), Object::Array);
        let frozen = freeze(&heap, Value::from(arr.addr())).expect("freeze");
        assert_ne!(frozen.bits(), arr.addr());
        assert!(contains(frozen.bits()));
        assert!(!contains(arr.addr()));
        // Freezing a frozen word is the word.
        assert_eq!(freeze(&heap, frozen).unwrap().bits(), frozen.bits());
        let Some(Object::Array(a)) = find(frozen.bits()) else {
            panic!("frozen array")
        };
        assert_eq!(a.as_ref().len(), 2);
        let first = a.as_ref().iter().next().unwrap();
        let Some(Object::String(fs)) = find(first.bits()) else {
            panic!("frozen string")
        };
        assert_eq!(Object::String(fs).rc_count(), crate::memory::COUNT_IMMORTAL);
        // Another heap reads it through its own lookups.
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let w = frozen.bits();
                std::thread::spawn(move || {
                    let local = Heap::default();
                    let Some(Object::Array(a)) = local.find_object_by_addr(w) else {
                        return 0;
                    };
                    let first = a.as_ref().iter().next().unwrap();
                    local.str_at(first.bits()).map_or(0, |s| s.as_ref().data.len())
                })
            })
            .collect();
        for r in readers {
            assert_eq!(r.join().unwrap(), 4);
        }
    }

    /// Once the heap shares objects with threads (after the first spawn),
    /// `freeze` still copies into the arena: it does not hand back the
    /// caller's own object marked shared (#3661).
    #[test]
    fn freeze_after_the_first_spawn_still_copies() {
        let mut heap = Heap::default();
        let _ = heap.publish_for_threads();
        let s = heap.alloc_string("leaf".to_string());
        let leaf = Value::from(s.as_ptr() as *mut u8 as u64);
        let (arr, _) = heap.alloc(ObjArray::from_values(vec![leaf], &heap), Object::Array);
        let frozen = freeze(&heap, Value::from(arr.addr())).expect("freeze");
        assert_ne!(frozen.bits(), arr.addr());
        assert!(contains(frozen.bits()));
        assert_ne!(arr.rc_count(), crate::memory::COUNT_IMMORTAL);
    }
}
