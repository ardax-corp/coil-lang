# Memory: reference counts and the cycle collector

Coil frees objects by reference count. The compiler inserts the count operations into MIR and
elides most of them; a cycle collector runs only for the objects that can close a cycle. Nothing
traces the heap and nothing moves. This replaced the tracing collector (mark, lazy sweep, nursery,
evacuation; the old notes were `gc-incremental.md` and `gc-evacuation.md`, in git history) on
`feature/native` in coil-lang#2889. The plan and its decisions are in the project files
(`gc-free/rc-plan.md`, `gc-free/dropping-the-gc.md`).

## The count

Every heap object starts with a `GcHeader` (`machine/src/memory/heap.rs`): kind, flags,
generation and a 32-bit `count`. The count is the number of places that own the object:

- heap words the runtime and native code store (fields, elements, captures, enum payloads, a
  coroutine's arguments before it starts, task records, FFI roots, statics);
- frames' words, which the compiler counts with `RcInc` / `RcDec` (`Heap::rc_retain` /
  `Heap::rc_drop` at run time).

`COUNT_IMMORTAL` (the saturated value) marks an object that never dies: interned strings, unit
variants, `()`, the comptime snapshot's objects and statics' constant data. Increments saturate
below it, so a count can stick but never wrap.

An object is freed when its count reaches zero (`machine/src/memory/rc.rs`): its children are
decremented in turn by the same rules (`rc_dec_children`, which reads each word's kind; a scalar
word or a leaf object is skipped), its weak handles clear, and its slot goes back to its size
class. A class with `fn drop()` or a suspended closeable generator is not freed on the spot: it goes
on `rc_due` and the next safepoint runs the `drop` (or the close) and then frees it. In a program
with a `drop`, a body that decrements a frame's word (`RcDec`) also polls before it returns
(`drop_polls` in `coil-native`, the MIR interpreter's `Return`), so a frame's last owner runs the
`drop` at the end of its function, not at whatever safepoint comes next (#3209). Those bodies count
as moving arrays and collecting; a program without a `drop` polls nowhere.

## Who owns what: the insertion pass

`compiler/src/mir/rc_insert.rs` runs on MIR after the optimizer, so every engine (native, the MIR
interpreter, wasm) runs the same counted bodies. Its module doc is the reference; in short:

- each value that may hold an object is a *root* or an *alias* of one (a cast, the untagging of a
  niche word, a store's destination);
- a parameter is *borrowed*: the caller keeps it alive across the call;
- a call's result is *owned* (a body returns its result owned), a φ is owned, and any other root (an
  allocation, a load, a host call's result) is incremented where it is defined;
- an owned root is decremented after its last use, or on the edge where it dies, and on every way
  out including panics (unwind homes) and `break` / `continue`; a `return` moves it to the caller.
- a tail call leaves the caller nothing to release after it, so it enters a twin of its callee,
  `name$own` (`owning_tail_twins`), that owns its parameters: an argument that dies at the call
  moves in, one that lives on is incremented. The twin keeps no unwind homes, so the engines still
  reuse the frame. Coroutine bodies own their parameters the same way.
- a direct call whose argument dies at the call enters the twin too, when the callee *consumes*
  that parameter (matches it or reads its payload, and allocates an enum or an object): the
  argument moves in instead of living on in the caller until after the call. Runtime entries,
  call folding and indirect calls keep the borrowed body.
- a host call to a *leaf* native (`LEAF` in its `common/src/host.rs` row, `common::HostReach`)
  cannot panic, collect, run code or overwrite or release a reference it can reach: it needs no
  unwind homes for what the frame owns, ends no borrow of a load and splits no inc / dec pair. Any
  other host call is treated as one that may do all of that. The runtime takes no count snapshot of
  a leaf's arguments either (`host_writes_words`): a leaf that appends copies (`vec_extend_range`,
  `vec_fill`) counts them itself (`Heap::rc_count_appended`).

Owned stores (`rc_reuse::take_stored`, after the insertion pass): a push, field store or element
store of a word the frame decrements right after it, with nothing between that reads the word,
hands the container the frame's owner (`owned` on `ArrayPush`, `HeapFieldStore`, `StoreIndex`).
The store counts nothing for the word and the decrement goes. Only a word counted by its type
moves (a heap word or a niche word), which every store counts; the runtime helpers still count
it, so the backend's slow paths release the frame's owner after them. The word's home is cleared
after the store as before, so a store that panics leaves the word to the cleanup pad.

Reuse in place (`compiler/src/mir/rc_reuse.rs`, after the insertion pass): a decrement of an enum
the body matched on, or of an instance whose fields it read, and an enum or object allocation after
it (in its block, or on every way out of it) become `RcReuse` and `AllocAt`. An enum's and an
instance's slots are one layout, so either takes the other's. When the decrement takes the last
owner of a young enum with a payload or a young instance (no `drop`, no weak handle, no pin),
`Heap::rc_take_slot` releases its words and leaves a placeholder in the slot (`Heap::hold_slot`: an
instance of no class with no fields, count one, counted live), and the allocation writes the new
object over it; otherwise it is the plain decrement and the allocation takes a fresh slot. Payload
words or fields incremented on their way out just before the decrement (`moved`) keep the old
object's owner when the slot is kept, so a rebuilt node changes no count of the children it carries
over. A slot kept across an op that may unwind (a call, a panic, an allocation) waits in a frame
home, cleared at its allocation, and the cleanup pad releases the placeholder, so an unwound frame
leaves nothing behind (a body with a tail call keeps no homes and leaks it, as it leaks its other
words). Native code reads the count first: an object someone else still owns loses this owner in
place, and a last owner goes to `coil_native_rc_take`, which reads the typed word by its header
with no slot search. `COIL_RC_REUSE=0` turns the pass off.

The same pass lets an enum allocation take the frame's owner of a payload word the frame
decrements right after it (a call's result built into a node, `Cons(v, f(rest))`): `AllocAt`'s
`owned` mask, with or without a slot. The allocation does not count that word and the decrement
goes, when nothing between the two reads the word or may release the new object.

Elision: numbers are never counted (constants, arithmetic, φs of them, a word a number store
writes, scalar array elements), and an inc / dec pair of one word in a block cancels when nothing
between them can release an object. `hir/early_free.rs` frees whole fresh graphs before MIR
exists, so many objects never reach a count operation at all. A local's free goes right after the
last statement that names it, unless its type may hold a `drop` class or enum, a `Stream`, a
coroutine or a function value: those keep their free at the end of the scope, so a `drop` runs, a
descriptor closes and a generator's `defer`s run where the scope ends.

Host natives follow the same convention: they take borrowed arguments and return owned results.
Runtime stores (`set_field`, `Vec` / `HashMap` natives, the key index, string builders) increment
the word they store and decrement the word they overwrite.

## Why frames are no roots

Every word a frame uses is owned by a count, the frame's own or that of a holder that outlives the
use. So the cycle collector needs nothing from frames: an object a frame names already has an
owner outside the heap in its count. This is what let stack maps, root records, the native
`for_each_frame_root` walk and ambiguous-word pinning go. Native code still compares
`NativeCtx::gc_epoch` around calls that may run code and reloads array views when it moved
(`epoch_mark` / `epoch_check` in `coil-native`).

## Copy-on-write from the count

Value types (structs, `Vec`, `HashMap`, strings) copy on write. A share still sets the header's
`shared` flag, but the count ends its stickiness: a write copies only when the object is marked
shared *and* its count is above one (`Heap::cow_is_shared`). The count alone is not enough: a
`use (mut b)` capture holds a count without sharing a value. Pins (`CowPin`) stay a flag. See [cow-calls.md](cow-calls.md) and [view-classes.md](view-classes.md).

## Identity handles and finalizers

- `gc::Weak` is cleared when its target's last owner goes (the heap's weak list).
- `gc::Root` is a strong handle (one count) until `unroot`.
- `fn drop()` runs when the count reaches zero, or at the end of the owning scope; it runs once
  (`claim_finalizer`).
- `gc::collect()` runs the due drops and then the cycle collector.

## Coroutines and tasks

An unstarted coroutine owns its arguments. Once started, its saved words belong to its frame, so
`rc_dec_children` skips them. Never-started generators and tasks are freed by counts (task records
own a count; the scheduler's released list is drained at safepoints).

## Auto-par and threads

Every thread runs on a heap of its own: a user `thread::spawn`, and since B2.4 each auto-par
loop chunk and call-fork arm (`thread_spawn_shared` is `thread_spawn` with the job marked
speculative). A value crosses between them by pointer, not as a copy
([send-sync.md](send-sync.md), "Thread heaps that share objects"):

- The marking walk (`share_root` in `machine/src/thread.rs`) sets `FLAG_SHARED` and `FLAG_XHEAP`
  on every object the value reaches and stops at one marked before. A marked object is counted
  atomically by every thread, its owner's too, and is never written in place while another
  thread may name it.
- The word carries one owner across; the receiving heap takes it over at its next release point
  (`Heap::rc_owe`).
- The last owner of another heap's object hands it to that heap (`remote_free`), which frees it
  at its next safepoint, so a `drop` runs on the thread that owns the object.
- A job's result is taken over with the job's whole heap when it can be (#2927): once the job is
  done, its young objects are made old and, if no other heap names any of its objects and it
  keeps no weak handles or objects due a `drop`, and its live objects fill at least a quarter of
  its chunks (a small kept result would pin a chunk per size class), its chunks join the joiner's heap
  (`Heap::absorb`, `Slab::absorb`) and the result crosses as `PortableValue::Adopted`. Nothing is
  walked or marked: the result is the joiner's own, counted and freed as any of its objects. A
  heap that took over job heaps hands as many of its empty chunks back to the stock
  (`Slab::give_back_empty_chunks`), so new jobs do not map fresh ones. Otherwise the result is
  shared by the marking walk above.
- A heap whose thread ends while others still name its objects stays alive as an orphan until
  they are gone (`memory/orphans.rs`). `join` copies a shared result into the joiner's heap and
  gives the shared word up (`own_joined_result`), so a kept result does not keep its thread's heap.
- A marked object of a heap's own whose one owner is back on that heap loses `FLAG_XHEAP` on its
  next write (`Heap::cow_reclaim`) and is written in place again.

A fork's body only reads what it is handed, so its arguments and the spawner's statics are taken
as they came, with no copy of their top (`SpawnArg::Read`). Native code of a program that starts
a thread or forks (`Plan::shares` in `coil-native`) tests the header's `FLAG_XHEAP` in every
inline count op and sends a marked object to the runtime; a program that does neither emits the
plain header update.

The steal epoch, in which a fork's jobs shared the spawner's heap, is gone (B3.1). Debug and
`rc-check` builds check that a job writes no object another thread's heap owns
([shared-heap-guard.md](shared-heap-guard.md)).

## Cycles

A write to a shared value copies it, so only an identity object can close a cycle: a `shared` or
`drop` class whose type graph reaches back to itself, or one holding a function or a coroutine. The
compiler registers those classes (`Heap::register_cyclic_type`). `machine/src/memory/cycles.rs` is a
synchronous trial-deletion collector (Bacon and Rajan) that starts only from objects of those
classes: each object's count less the owners other heap objects account for is what owns it from
outside the heap; an object with such an owner, a runtime root (statics, handles, tasks, FFI) or
a kind counts cannot free is live, and so is everything it reaches. The trial counts live in a side
table, so the headers are never touched.

A generator suspended at a `yield` holds words on its own stack. Before each yield the body names
its frame's homes and a mask of the ones that own a count (`MirFunc::counted_homes`: the homes its
cleanup pad loads and releases) in `NativeCtx::gen_homes` / `gen_mask`; `coil_native_yield` hands
them to the resumer, which keeps them on the coroutine (`ObjCoroutine::frame`) until the next
resume or close. The collector reads those words as the generator's children. A garbage cycle
through such a generator is not freed directly: the generator is closed, as a `drop` is run,
which releases its frame's words, and the counts free the rest. A frame with a counted home past
the 64th names nothing, and its generator stays live with what it reaches.

It runs from a safepoint when the live bytes pass a threshold (`Heap::cycles_due`; the threshold
after a run is the live bytes times the growth factor, at least 1 MiB, at most the heap cap), and
on `gc::collect`. A program with no cyclic class pays nothing.

## The allocator

`machine/src/memory/slab.rs`: 64 KiB chunks per `(slot size, align)` class, free lists per class,
and a 4096-entry recent-chunk cache for address lookups (`find_object_by_addr`). Most objects are
bump-allocated in *young* chunks (instances, payload enums, tuples, arrays, closures); native code
allocates and frees there inline (`memory/inline.rs` describes the layout native code reads). A
freed young slot goes on its class's intrusive free list. `promote_young` (`memory/nursery.rs`)
moves the young chunks to the old space where nothing may allocate young (the frozen arena of
`thread::Shared`). The name is historical: nothing is collected young.

A dropped heap (a finished job's, or an orphan once it is reaped) gives its chunks and its chunk
directory's levels back to a bounded process-wide stock (`mod reuse` in `slab.rs`: 256 chunks,
32 levels), which the next heap takes from before it maps new ones. A heap that took job heaps
over gives its empty chunks to the same stock (a retired chunk leaves its table's directories and
slot walk for good). A job's heap lives only as
long as the job, and an unmap stops every thread to flush its TLB.

Chunks stay mapped. Freed slots are reused; once the slab's resident bytes run more than
`RELEASE_SLACK` (32 MiB) past twice the live bytes, `Heap::release_chunks_if_due` gives the pages
of every empty chunk back to the OS (`Slab::release_empty_chunks`, `madvise(MADV_DONTNEED)`, unix
only). It runs after a release or an early free of at least 4096 objects and after a cycle pass,
and only once the heap moved by the slack since the last one, so a steady program never rescans.
A chunk is empty when its free slots (free lists, a nursery class's freed slots and the rest of
its bump chunk) are all of its slots. A released chunk reads as zeros, so its headers are
poisoned, and it is carved again before a new chunk is mapped.

A free never looks its chunk up: `Heap::dealloc` takes the slot's class from the object's kind
(`Layout::new::<GcData<T>>()`, the class every allocation path takes a slot of) and pushes the slot
on that class's list (`Slab::free_in_class`). Small 8-aligned classes find their list through a
direct index (`Slab::small`), on alloc too. The release scan's per-slot chunk lookup reuses the
last chunk it found, since a free list runs through a few chunks in order. A nursery class's
freed slots form a list linked through the slots, in the order they were freed, so walking it
misses the cache on most slots after scattered frees: the scan walks each such list once,
keeping each slot and its chunk, and takes the slots of the chunks that go off the list by
rewriting only the links next to them (#3291).

Releasing an array frees its leaf elements in place (`rc_release_elements`) instead of queuing
one worklist entry per element, so a large array of plain objects frees without a transient
buffer the size of the array. A string at count zero that no weak handle names and the intern
table never took is freed in one test (`rc_free_plain_string`), there and in `rc_release`: no
leaf, releasable or weak-list checks of the general path. A pointer-word array's young inline
strings at count one free with one header-word test (kind, nursery bit, no weak handle, count)
and one tag test (`rc_free_young_string`), the same tests native code makes.

Strings are young too (`ObjString::NURSERY`; an interned one is old, `intern_ref`), in a size
class fixed for every heap (`make_inline_classes`). Native code's inline decrement that takes a
typed word's last owner calls the module's generated `coil_rc_last`, which frees a string in place when the heap's free gate (`Heap::free_gate`: inline
allocation open, counts kept and freeing, no host-side zero pending) is open: a young inline
string, or a view of a shared buffer some other string still holds (its decrement of the
buffer's count does not reach zero), has its header poisoned, leaves `alloc_bytes` and
`live_count`, and goes on the string class's nursery free list, which the runtime's young
allocation pops (`StringFree`, `machine::native::string_free`, probed from real strings and
covered by `layout_fingerprint`). Anything else, and a view that held its buffer's last
reference (the decrement is undone), calls the runtime with flag 3 (`coil_native_rc`), which takes
the word as a slot start without a slot search. Nursery classes find their cursor through a direct
index (`Slab::young_small`), as old ones do.

The `region` hooks (host ids 177/178) are no-ops kept so later ids do not move.

## Checks

- **rc-check build** (`coil-test` built with `--features rc-check`, CI's opt-in `harness rc-check` cell
  (label `ci:extended`, or nightly), `--cell rc-check`): the cycle collector runs at every safepoint, and before each run
  `Heap::rc_check` verifies that no pointer word names a freed slot and that each object's count is
  at least the number of heap words that own it. A failure names the object and its holders.
- **`COIL_RC_LEAKS=1`**: at exit the heap prints what is still allocated that no static reaches
  (`coil rc-leaks: N objects, B bytes (kinds)`); `tests/rc_leaks_cli.rs`.
- Debug builds and `COIL_MIR_VERIFY=1` check the count ops like any other MIR op.

## Known gaps

- A cycle through a suspended generator whose frame has a counted home past the 64th leaks.
- A frame that unwinds through a panic past code without unwind homes, and a coroutine abandoned
  before it finishes, can leave objects to the leak report.
