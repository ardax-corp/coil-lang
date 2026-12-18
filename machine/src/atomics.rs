//! `thread::Atomic` (archive 8.32) and `thread::SharedBuffer` (8.33):
//! words every thread reads and writes in place. They are the cells of a
//! `Mutex<int>` handle's shared inner ([`crate::thread::MutexInner::cells`]),
//! so they cross `spawn`, channels and captures as the handle does, and
//! live while any thread holds it. `compiler/src/prelude/thread_locks.coil`
//! wraps them in the two classes, which check every index before a call
//! here. See `docs/internals/send-sync.md`, "Atomic" and "SharedBuffer".
//!
//! An `Atomic` is one word, sequentially consistent. A buffer's elements
//! are relaxed atomic loads and stores: plain loads and stores on x86-64
//! and arm64, yet a race is never undefined behaviour.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use common::Value;

use crate::memory::{Heap, ObjArray, ObjThreadMutex, Object};
use crate::thread::MutexInner;

/// A buffer element kind, as the prelude's `BufferElement::element_kind`
/// gives it: `int` and `float` are one word each (a `float` by its bits),
/// `byte` one byte, packed eight to a word, and `float32` its `f32` bits,
/// two to a word. A `float32` crosses here as its `f64` word.
const KIND_BYTE: i64 = 2;
const KIND_FLOAT32: i64 = 3;

/// The words under `cell`'s handle. Only the prelude's classes make these
/// calls, always with their own handle.
fn cells(heap: &Heap, cell: Value) -> &[AtomicU64] {
    match heap.find_object_by_addr(cell.bits()) {
        // SAFETY: the caller's argument keeps the handle, and so its
        // inner, alive for the call.
        Some(Object::Mutex(gc)) => unsafe { &*(gc.as_ref().inner.cells() as *const [AtomicU64]) },
        _ => panic!("thread: not an atomic cell or a shared buffer"),
    }
}

/// The words of a byte buffer as bytes.
fn as_bytes(words: &[AtomicU64]) -> &[AtomicU8] {
    // SAFETY: `AtomicU8` has the size and alignment of `u8`, and the bytes
    // of the words stay inside their allocation.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<AtomicU8>(), words.len() * 8) }
}

/// The words of a `float32` buffer as `f32` bits.
fn as_singles(words: &[AtomicU64]) -> &[AtomicU32] {
    // SAFETY: `AtomicU32` has the size of `u32` and an alignment the
    // words' meets, and the halves of the words stay inside their
    // allocation.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<AtomicU32>(), words.len() * 2) }
}

/// The `f32` bits of a `float32`'s `f64` word.
fn single_bits(word: u64) -> u32 {
    (f64::from_bits(word) as f32).to_bits()
}

/// The `f64` word of a `float32` from its `f32` bits.
fn single_word(bits: u32) -> Value {
    Value::from(f64::from(f32::from_bits(bits)))
}

fn new_cells(heap: &mut Heap, words: usize) -> Value {
    let inner = Arc::new(MutexInner::with_cells(words));
    let (obj, _) = heap.alloc(ObjThreadMutex::new(inner), Object::Mutex);
    Value::from(obj.addr())
}

/// `atomic_new(v)`: a new cell holding `v`.
pub fn host_atomic_new(heap: &mut Heap, args: &[Value]) -> Value {
    let cell = new_cells(heap, 1);
    cells(heap, cell)[0].store(args[0].as_int() as u64, Ordering::SeqCst);
    cell
}

/// `atomic_load(c)`: the cell's value.
pub fn host_atomic_load(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cells(heap, args[0])[0].load(Ordering::SeqCst) as i64)
}

/// `atomic_store(c, v)`.
pub fn host_atomic_store(heap: &mut Heap, args: &[Value]) -> Value {
    cells(heap, args[0])[0].store(args[1].as_int() as u64, Ordering::SeqCst);
    Value::from(0i64)
}

/// `atomic_add(c, v)`: add `v`, wrapping; the value before.
pub fn host_atomic_add(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cells(heap, args[0])[0].fetch_add(args[1].as_int() as u64, Ordering::SeqCst) as i64)
}

/// `atomic_swap(c, v)`: the value before.
pub fn host_atomic_swap(heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(cells(heap, args[0])[0].swap(args[1].as_int() as u64, Ordering::SeqCst) as i64)
}

/// `atomic_cas(c, expected, new)`: the value seen; the store happened when
/// it is `expected`.
pub fn host_atomic_cas(heap: &mut Heap, args: &[Value]) -> Value {
    let (expected, new) = (args[1].as_int() as u64, args[2].as_int() as u64);
    let seen = cells(heap, args[0])[0]
        .compare_exchange(expected, new, Ordering::SeqCst, Ordering::SeqCst)
        .unwrap_or_else(|v| v);
    Value::from(seen as i64)
}

/// `buffer_new(n, kind)`: `n` zeroed elements of `kind`. The prelude
/// checks `n >= 0`.
pub fn host_buffer_new(heap: &mut Heap, args: &[Value]) -> Value {
    let n = usize::try_from(args[0].as_int()).unwrap_or(0);
    let words = match args[1].as_int() {
        KIND_BYTE => n.div_ceil(8),
        KIND_FLOAT32 => n.div_ceil(2),
        _ => n,
    };
    new_cells(heap, words)
}

/// `buffer_get(b, i, kind)`: element `i`, a relaxed load.
pub fn host_buffer_get(heap: &mut Heap, args: &[Value]) -> Value {
    let (words, i) = (cells(heap, args[0]), args[1].as_int() as usize);
    match args[2].as_int() {
        KIND_BYTE => Value::from(i64::from(as_bytes(words)[i].load(Ordering::Relaxed))),
        KIND_FLOAT32 => single_word(as_singles(words)[i].load(Ordering::Relaxed)),
        _ => Value::from(words[i].load(Ordering::Relaxed)),
    }
}

/// `buffer_set(b, i, v, kind)`: a relaxed store of `v` at element `i`.
pub fn host_buffer_set(heap: &mut Heap, args: &[Value]) -> Value {
    let (words, i, v) = (
        cells(heap, args[0]),
        args[1].as_int() as usize,
        args[2].bits(),
    );
    match args[3].as_int() {
        KIND_BYTE => as_bytes(words)[i].store(v as u8, Ordering::Relaxed),
        KIND_FLOAT32 => as_singles(words)[i].store(single_bits(v), Ordering::Relaxed),
        _ => words[i].store(v, Ordering::Relaxed),
    }
    Value::from(0i64)
}

/// `buffer_fill(b, n, v, kind)`: `v` in each of the `n` elements.
pub fn host_buffer_fill(heap: &mut Heap, args: &[Value]) -> Value {
    let (words, n, v) = (
        cells(heap, args[0]),
        args[1].as_int() as usize,
        args[2].bits(),
    );
    match args[3].as_int() {
        KIND_BYTE => as_bytes(words)[..n]
            .iter()
            .for_each(|b| b.store(v as u8, Ordering::Relaxed)),
        KIND_FLOAT32 => {
            let bits = single_bits(v);
            as_singles(words)[..n]
                .iter()
                .for_each(|s| s.store(bits, Ordering::Relaxed));
        }
        _ => words[..n]
            .iter()
            .for_each(|w| w.store(v, Ordering::Relaxed)),
    }
    Value::from(0i64)
}

/// `buffer_to_vec(b, n, kind)`: a new `Vec` of the first `n` elements.
pub fn host_buffer_to_vec(heap: &mut Heap, args: &[Value]) -> Value {
    let (n, kind) = (args[1].as_int() as usize, args[2].as_int());
    let array = {
        let words = cells(heap, args[0]);
        if kind == KIND_BYTE {
            ObjArray::from_bytes(
                as_bytes(words)[..n]
                    .iter()
                    .map(|b| b.load(Ordering::Relaxed))
                    .collect(),
            )
        } else if kind == KIND_FLOAT32 {
            ObjArray::from_singles(
                as_singles(words)[..n]
                    .iter()
                    .map(|s| f32::from_bits(s.load(Ordering::Relaxed)))
                    .collect(),
            )
        } else {
            let elements = words[..n]
                .iter()
                .map(|w| Value::from(w.load(Ordering::Relaxed)))
                .collect();
            ObjArray::new(elements).of_kind(common::WORD_SCALAR)
        }
    };
    let (obj, _) = heap.alloc(array, Object::Array);
    Value::from(obj.addr())
}

/// `buffer_copy_from(b, src, at, kind)`: `src`'s elements stored from
/// element `at` on. The prelude checks the range.
pub fn host_buffer_copy_from(heap: &mut Heap, args: &[Value]) -> Value {
    let (at, kind) = (args[2].as_int() as usize, args[3].as_int());
    let words = cells(heap, args[0]);
    let Some(src) = heap.array_at(args[1].bits()) else {
        panic!("thread::SharedBuffer: not a Vec");
    };
    let src = src.as_ref();
    if kind == KIND_BYTE {
        let bytes = as_bytes(words);
        match src.bytes() {
            Some(s) => s
                .iter()
                .enumerate()
                .for_each(|(k, &b)| bytes[at + k].store(b, Ordering::Relaxed)),
            None => src
                .words()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .for_each(|(k, v)| {
                    bytes[at + k].store(v.as_int() as u8, Ordering::Relaxed);
                }),
        }
    } else if kind == KIND_FLOAT32 {
        let singles = as_singles(words);
        match src.singles() {
            Some(s) => s
                .iter()
                .enumerate()
                .for_each(|(k, &x)| singles[at + k].store(x.to_bits(), Ordering::Relaxed)),
            None => src
                .iter()
                .enumerate()
                .for_each(|(k, v)| singles[at + k].store(single_bits(v.bits()), Ordering::Relaxed)),
        }
    } else {
        if src.lanes() != 1 {
            panic!("thread::SharedBuffer: not a Vec of words");
        }
        src.iter()
            .enumerate()
            .for_each(|(k, v)| words[at + k].store(v.bits(), Ordering::Relaxed));
    }
    Value::from(0i64)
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

/// HostInvoke wiring for the shared buffer, after the atomic cell.
pub const BUFFER_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::THREAD_BUFFER_NEW_NATIVE, 2, host_buffer_new),
    (common::THREAD_BUFFER_GET_NATIVE, 3, host_buffer_get),
    (common::THREAD_BUFFER_SET_NATIVE, 4, host_buffer_set),
    (common::THREAD_BUFFER_FILL_NATIVE, 4, host_buffer_fill),
    (common::THREAD_BUFFER_TO_VEC_NATIVE, 3, host_buffer_to_vec),
    (
        common::THREAD_BUFFER_COPY_FROM_NATIVE,
        4,
        host_buffer_copy_from,
    ),
];
