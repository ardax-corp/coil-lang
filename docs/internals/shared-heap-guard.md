# Owner write check

A runtime check behind the thread heaps of
[send-sync.md](send-sync.md) ("Thread heaps that share objects (B2)"), for
debug and `rc-check` builds. Release builds are unchanged. It replaces the
steal epoch's write guard (#1892), which went with the epoch in B3.1.

## Why

Each thread and each auto-par job runs on a heap of its own, and values
cross between them by pointer: the sender marks what it hands over
(`FLAG_XHEAP`, `FLAG_SHARED`) and the receiver reads it in place. A write
to such an object must copy it first (`Heap::cow_unique`), unless its own
heap is its only owner again (`Heap::cow_reclaim`). Object headers are
`Cell`s, `ObjArray::may_hold_refs` is a plain byte store, and payload writes
go through `&mut T` taken from a shared `Gc<T>`, so nothing at run time
stops a missed copy from writing another thread's object: that is a silent
data race. The check turns it into an abort in every debug build and in the
`rc-check` CI harness.

## Invariant

While a thread runs a reactor job (a `thread::spawn` body, an auto-par fork
or chunk) on a published heap, every heap object it **writes** belongs to
that heap, or to no published heap (a heap of a thread that shares
nothing). An object another published heap owns (an argument, a static, a
message, a lock's value, a join result that crossed by pointer) is
read-only to it until a copy makes it its own.

## Mutation paths

Every payload write in the runtime goes through
`impl AsMut<T> for GcData<T>` (`Gc::as_mut` through `DerefMut`, and
`Gc::payload_mut`), so one check there covers all of them. Native code's
in-place element stores are the one shape that does not write through it
each time: see *What it does not catch*. The interpreter runs the same
`coil_native_*` helpers. The paths a job can reach:

| Path | Where |
|---|---|
| Element store | `coil_native_store_index` → `ObjArray::store_indexed` (`heap.rs`, sets `may_hold_refs` via `note()`); in place through a view from `coil_native_view` with `for_store` |
| Vector lanes | `machine/src/lanes.rs` (`vstore_lanes`, `vpush_lanes`) |
| Array push | `coil_native_array_push` |
| Field store | `coil_native_set_field` (`set_slot`) |
| Allocation (fresh object) | `coil_native_alloc` |
| `Vec` natives (`reserve`, `clear`, `pop`, `insert`, `remove`) | `machine/src/vec_ops.rs` |
| Finalizer claim (`fn drop`) | `Runtime::claim_finalizer` (`machine/src/collect.rs`) |
| Coroutine state | `machine/src/gen_fiber.rs` (`with_mut`) |
| Stream / FFI / library writes | `machine/src/io.rs`, `machine/src/ffi/call.rs` |

State outside the payload is not a payload write and is outside the check;
it is atomic or set the same way by every thread:

| State | How it is kept safe |
|---|---|
| Reference counts | atomic for a marked object (`FLAG_XHEAP`, `GcHeader::inc_shared` / `dec_shared`); its last owner on another heap goes on the owner's remote-free list |
| Chunk directory, `published_owner` | atomics (`slab.rs`, `mod global`) |
| `ObjString` hash | `AtomicU64`, relaxed: two threads store the same value |
| String append in place (`alloc_concat`) | atomic claim of the shared buffer's tail (`strbuf.rs` `try_append_at`) |
| Header flags byte (`FLAG_SHARED`) | a share sets the same bit on every thread, so a lost update loses nothing |
| Header `marked` / `fresh` bits | written only by the owning heap's cycle collector, which treats a marked object as live |

## The check

Behind `cfg(any(debug_assertions, feature = "rc-check"))` only:

1. **Job scope.** `OwnerWriteScope` sets a thread-local heap id for the
   length of one reactor job: `worker::run_on` enters it with the job
   runtime's own heap (`Heap::heap_id`, 0 when it is not published, which
   turns the check off); `run_help_job` sets 0 around a help-stolen job
   (its helper runtime may not be the waiting job's, and it resets its own
   heap afterwards). Dropping the scope restores the outer job's value, so
   a join that help-steals inside a job is covered.
2. **Check.** `GcData::as_mut` looks the object's address up in the chunk
   directory (`published_owner`) when the thread-local id is non-zero. An
   owner that is another heap prints the address and both ids and **aborts
   the process**. A panic would be caught by the job's `catch_unwind` and
   turned into a failed join (an auto-par fork would rerun sequentially
   with the right answer), so the bug would stay invisible. The machine
   crate's own unit tests panic instead, so a test can expect it
   (`owner_write_check_rejects_another_heaps_object`).

The root thread is never inside a scope: it writes objects it owns, and
what comes back to it by pointer is marked, so its writes copy first.

### Cost

- Debug / `rc-check`: one thread-local read per payload write, and inside a
  job one directory lookup. No change to objects, headers or collection.
- Release: nothing. The thread-local and the check are compiled out;
  `OwnerWriteScope` is a zero-sized type with no `Drop`.

It is off in release because the check sits on the hottest store paths
(`store_indexed`, `push`, `set_slot`) where release spends one or two
instructions; copy-on-write is what release relies on, and the check's job
is to make CI fail when a path misses its copy.

### What it does not catch

- A write through a raw pointer or a `Cell` that bypasses `as_mut` (the
  collector's mark bits, `ObjWeak`).
- Each in-place element store of native code on its own. The check runs
  once, when `coil_native_view` takes the view for a body that stores into
  that array.
- A write by the root thread, or by a job on a heap that is not published,
  to another heap's object.
- Reads of an object another thread is writing. With every write to a
  shared object copied first, there is no such read.
