# Send and Sync

Two marker traits say which values may cross threads. The compiler works
both out from a type's parts; nobody implements them.

- `Send`: a value of the type may be handed to another thread. `spawn`'s
  argument, the value the spawned function returns, a spawned closure's
  `use` captures, a value `send` / `try_send` puts on a channel and a value
  `mutex` / `rwlock` puts in a lock must be `Send`.
- `Sync`: several threads may read one value of the type through a shared
  pointer at the same time, none writing it.

The rules live in `compiler/src/typechecking/infer/send_sync.rs`
(`Checker::thread_safety`):

| Type | `Send` / `Sync` |
|------|-----------------|
| numbers, `bool`, `byte`, `string`, `()`, scalar enums, FFI integers | both |
| tuple, record, array, `Vec`, `HashMap`, `Option`, `Result`, enum, value class | what all its parts are (a recursive enum is what its other parts are) |
| `Mutex<T>`, `RwLock<T>`, `Sender<T>`, `Receiver<T>` | both when `T` is `Send` |
| `shared`, `view` or `drop` class | both only when every field is `readonly` (or the class is `shared readonly class`) and `Sync`, or is a lock or a channel end |
| `Stream`, coroutine, `Thread`, library, `gc::Weak`, `gc::Root`, FFI pointer | neither |
| function value | neither by type alone. See function jobs below |

A mutable `shared` / `view` / `drop` instance is one identity: two threads
holding it would race on its fields. It used to be deep-copied into the
thread, which silently lost its identity; it is now a compile error. Hold
the state in a `Mutex` instead, or make every field `readonly`.

## Function jobs

`send(tx, double)`, `try_send(tx, double)` and `spawn(worker, double)`
accept a direct reference to a non-generic, fixed-arity top-level function.
A worker can also name it in a `use` capture. The checker verifies the
resolved declaration and the binding frame at the transfer site. A local
with the same name and type can be a closure, so the signature alone is
insufficient.

A fixed-arity lambda may have no captures or take sendable captures by
value. A borrowed capture (`use (mut x)`) would need the original thread's
storage and is refused. When inferring a local initialized with a lambda,
the checker records the types of its captures before binding the local.
It checks them only on transfer, so a closure that stays on its thread
can still capture a thread-local value. The usual requirement checks
propagate a captured type parameter's `Send` obligation to its callers.

Aliases and nested closures refer to the earlier binding's evidence.
A write invalidates it even if the transfer textually precedes the write,
since a loop can execute the transfer again. Shadowing creates a new
binding. A plain function parameter or field does not identify a closure's
environment. Function types alone still fail `T: Send` and `T: Sync`.
A channel carrying functions can cross threads because each send checks
the job at the transfer site.

The channel and spawn arguments use `PortableValue::Function`. The two
threads run the same program, so the entry identifies the same body.
The encoder walks the captures with the surrounding value's cycle
detector, preserving scalar bits and sharing host handles. The receiver
reconstructs the environment in order and allocates its own function
object. Partial applications, rest functions and dictionary-bearing
functions are rejected.

## Bounds

`T: Send` and `T: Sync` may bound a function's, an impl's or a class's type
parameter:

```coil
fn on_thread<T: Send>(T x) -> Result<T, ThreadError> {
    let t = spawn(fn (T v) => v, x)?;
    return join(t);
}
```

They are not dictionary traits: a marker bound adds no constraint to the
scheme, no dictionary parameter and no instance lookup
(`Checker::marker_bound`, filtered wherever binder bounds become
`Constraint`s). It becomes a requirement on its type variable instead
(below), so each instantiation with a type that is not `Send` is an error at
the call, and inside the body the parameter counts as `Send` (spawning it
adds nothing new). `Send` is also the prelude's method-less trait that
`#[derive(Send)]` implements; that impl adds nothing, since the property is
structural. A module's own `trait Send` keeps the name for itself. `Sync`
is not registered as a trait: only a bound names it.

A bound is optional: a generic that spawns its `T` without declaring
`T: Send` gets the requirement inferred.

## The requirement engine

`compiler/src/typechecking/infer/requirements.rs` (`ParamRequirements`)
serves every property an operand must have when the checker cannot tell at
the operation, because the operand's type is a type parameter: `Send` /
`Sync` here, and `Prop::Weakable` for `gc::weak` (`weak_check.rs`, #1670).

- Each operation records a *use*: its operand's type, the property, the
  enclosing function and the call's range.
- Each scheme instantiation records its bound-variable → fresh-variable
  mapping; a generic trait instance selected for a goal records its head's.
- A forward stub's parameters are aliased to the body's.
- A declared bound is a requirement on its parameter from the start.

Once substitution is closed (`run_pending_requirement_checks`, at the end
of each module), each use is checked: a type that fails is reported at the
operation; the type variables it leaves (a `T` itself, the `T` of a
`Vec<T>`, the `T` of a `Mutex<T>` as `Send` whatever the lock needs) become
requirements on those variables. Then, to a fixed point, every
instantiation that maps a required variable checks what it maps it to: a
type that fails is reported at the instantiating call (E0119, naming the
part of the type that is not `Send` and why, with a label at the operation
or bound the requirement comes from when it is in the same module); type
variables it leaves carry the requirement on to the caller's own
parameters. Requirements stay across modules, since a later module
instantiates an earlier one's generics.

A requirement on a parameter of an enclosing scope (an `impl`'s `T`, met
in one method) is tied to that method's scheme, so other methods of the
impl do not carry it; a declared bound holds for every scheme that
quantifies the parameter.

The runtime still refuses a value it cannot copy to another thread
(`NotSendable` in `machine/src/thread.rs`); the checks above make that
unreachable for checked programs.

## Auto-par forks

What a fork hands its jobs must be `Sync`. Loop forks admit an `int` word
and a `Vec`, an array or a string the loop body only reads
(`Scan::shared_readable`); the chunks read it through the one pointer.
Since B2.4 each job runs on a heap of its own, as a user thread does (see
below): `thread_spawn_shared` is `thread_spawn` with the job marked
speculative. The steal epoch, in which the jobs shared the spawner's heap,
is gone (B3.1).

## Shared

`thread::Shared<T: Sync>` lets user threads read one value without each
copying it. It is a `readonly class` of one private field in the embedded
`thread_locks` module (`compiler/src/prelude/thread_locks.coil`, reached by
`use thread::Shared` through `macros::forward_thread_uses`), so its own
`Send` and `Sync` follow from `T` by the structural rules above, and the
`T: Sync` bound on the class and its `impl` is checked where `Shared::new`
is called. `get` returns `readonly T`.

`Shared::new` calls `prelude::thread::freeze` (host native **229**
`thread_freeze`, archive 8.21; `machine/src/frozen.rs`). It copies the
value's graph once, with the walk a `spawn` argument takes
(`value_to_portable` and `portable_to_value`), into the frozen arena: one
`Heap` for the whole process, leaked, and written only under its lock. Every
object there is old, immortal and marked shared, so no thread ever changes
a count in it, and a write through any name would copy out first. The field
of the handle holds the arena word.

- **Reads.** The arena heap is published in the process-wide chunk
  directory (below). `Heap::find_object_by_addr` falls back to that
  directory when the address is not a slot of the heap's own slab, and
  `fn_at`, `str_at`, `array_at` and `may_be_ref` take the published span
  too, so equality, hashing, printing and indexing read an arena object
  like one of the heap's own. Native code reads fields through the pointer
  as always.
- **Counts.** Native count ops and the runtime's typed count paths test the
  heap's own span; an arena object may lie inside it (chunks are mapped one
  by one), and then its header says immortal, which every count op checks
  first. The cycle collector and `rc_check` skip immortal objects.
- **Crossing threads.** `encode_value` passes an arena word through as an
  immediate, so a `Shared` crosses `spawn` and channels as its one field.
- **Lifetime.** The arena is never freed: a thread heap may hold an
  uncounted word into it at any time. A program that freezes in a loop
  grows it; `Shared` is for values made once and read many times.

The copy keeps the `spawn` walk's limits: a value whose graph closes a cycle
is refused (`NotSendable`, a panic in `Shared::new`); one that reaches an
object twice (a DAG) gets a copy per name.

## Atomic

`thread::Atomic` is an `int` that every thread holding it reads and writes
in place, for counters, flags and a shared work index. It is a
`readonly class` of one private field in `thread_locks`, next to `Shared`,
so `use thread::Atomic` reaches it the same way. Its field is a
`Mutex<int>` handle, which is `Send` and `Sync` whatever it holds, so
`Atomic` is both by the structural rules, and it crosses `spawn`, `use`
captures and channels as the handle does: by the `Arc` under it, never by
a copy of the cell.

The cell is not the lock's guarded value: `MutexInner` carries words
beside it (`MutexInner::cells`, empty for a lock), which the lock never
takes; an `Atomic` has one.
`Atomic::new` calls `prelude::thread::atomic_new` (host native **233**,
archive 8.32; `machine/src/atomics.rs`), which makes a fresh lock with the
cell set. `load`, `store`, `add`, `swap` and `compare_exchange` are natives
234 to 238. Every operation is sequentially consistent; `add` wraps on
overflow and returns the value before, and `compare_exchange` returns
`Ok(expected)` when it stored, else `Err` with the value it found.

The natives carry `THREAD` effects, so no pass moves, merges or drops a
call. A later step lowers them to inline atomics in native code (#3006).

## SharedBuffer

`thread::SharedBuffer<T>` is a fixed number of `int`, `float`, `float32` or
`byte` elements that every thread holding it reads and writes in place, so
workers can fill disjoint parts of one buffer and the spawner reads the
results after `join`, with no copy. It sits in `thread_locks` beside
`Atomic`: a `readonly class` of a `Mutex<int>` handle and the length, so
it is `Send` and `Sync` and crosses threads as the handle does.

The elements are the handle's cells (`MutexInner::with_cells`): one word
per `int` or `float` (a `float` by its bits), bytes packed eight to a word,
read through an `AtomicU8` view, and `float32`s packed two to a word as their
`f32` bits, through an `AtomicU32` view (#3204). `T` is bounded by the
prelude trait `BufferElement`, which `int`, `float`, `byte` and `float32`
implement; its static `element_kind()` (`0`, `1`, `2`, `3`) is the last
argument of every native
(**239** to **244**, archive 8.33; `machine/src/atomics.rs`), and any other
`T` is an E0119 "No instance" error where the buffer is made or used. The
bound is on the `impl`, not the class: a class bound naming a prelude trait
is resolved in the using module, where `BufferElement` is not in scope.

Every element read and write is a relaxed atomic load or store: a plain
load or store on x86-64 and arm64, yet two threads racing on one element
leave one of the two values and a reader never sees a torn one. Races are
the program's to avoid; `join` and `Atomic` order threads. The methods
check every index and range and panic outside it; the natives trust them.
`get`, `set` and `fill` pass the element as its word, so their HostInvoke
edges take an `f64` where `T` is `float` or `float32`
(`host_allow::buffer_element`); a `float32` widens from and narrows to its
`f32` in the cells. Native code reads and writes the elements in place, and
loads the cells address with `readonly` and `can_move` flags, since it never
changes while the buffer lives, so a loop loads it once.

## Thread heaps that share objects (B2)

The plan (option B, step B2) keeps a heap per thread and lets threads name
each other's objects instead of copying them. In place so far:

- **Process-wide chunk directory** (B2.1, `machine/src/memory/slab/mod.rs`,
  `mod global`). `Heap::publish` gives a heap an id (1 to 254) and puts each
  of its chunks, then and later, in one radix keyed by `addr >> 16`, each
  bucket two words `(id << 56) | chunk entry`, written by compare-and-swap.
  `published_owner(addr)` says which published heap has an object slot
  there; `published_may_contain` is its cheap reject (a span that only
  grows, and a flag no program that never publishes sets). A slab's drop
  takes its chunks out and frees its id. A published heap must outlive
  every thread that may still hold a word into it.
- **Atomic counts for shared objects** (B2.2). `FLAG_XHEAP` in the header
  flags marks an object another thread's heap may name. Every thread, its
  owner's too, counts such an object atomically (`Heap::rc_inc_obj`,
  `rc_dec_obj`). A thread that takes the last owner of another heap's
  object hands it to that heap (`remote_free`, a list per heap id); the
  owner frees it at its next safepoint (`Heap::drain_remote_frees`), so a
  `drop` it owes runs on its own thread. Its words are released there, and
  what they name is counted the same way. The cycle collector treats such
  an object as live. Native code tests the flag only in a program that
  calls `thread_spawn` (`Plan::shares` in `coil-native`): there an inline
  count op sends a flagged object to the runtime, and the object test
  takes words in the published span too. Other programs pay nothing.
- **Values by pointer** (B2.3, `share_root` in `machine/src/thread.rs`).
  A heap that spawns a thread, and every thread's own heap, is published
  with `Heap::publish_for_threads`. From then on a spawn argument or
  capture, a channel send, a lock's value and a join result cross as
  `PortableValue::Shared`: the walk marks every object the value reaches
  `FLAG_SHARED` and `FLAG_XHEAP`, stopping at objects marked before, and
  the word carries one owner (`SharedWord`: a clone counts another, a drop
  gives it up). The receiving heap takes that owner over at its next
  runtime `RcDec` (`Heap::rc_owe`), by when its code has counted the word.
  A value is copied as before when it reaches an object that cannot be
  shared: an identity class (one with a `drop`), a pinned object, a
  function or stream. Constants cross in place (B3.2): a heap that shares
  objects takes its program strings and unit variants from the frozen
  arena (`frozen::program_string`, `frozen::unit_enum`), and the main
  heap's own constants from before its first spawn are named in place,
  unmarked, as it outlives every thread it joins
  (`Heap::constant_for_threads`). Statics stay each thread's own copy, so
  `PortableValue` remains the path of statics and identity classes.
- **Writes.** A marked object is never written in place, whatever its
  count (`cow_is_shared`), so nothing unmarked ever hangs under one and
  the walk may stop at it. A callee writes its parameters in place, since
  its callers make them unique first; the runtime does the same for the
  calls it makes with a crossed value (a thread's entry and captures, a
  lock's callback) by copying its top (`portable_to_arg`). An interned
  table never takes a marked string (`intern_ref` copies it), and a
  `gc::weak` handle to a marked object holds an owner instead of being
  cleared.
- **Auto-par on thread heaps** (B2.4). A fork's arguments and the
  spawner's statics cross as marked words and are taken as they came
  (`SpawnArg::Read`), with no copy of their top: the fork's body only
  reads them. A tree a fork builds comes back by pointer. Native code of
  a program that forks makes the shared-object tests (`Plan::shares`)
  and no longer the epoch's (`Plan::forks`, removed in B3.1). A marked object of the
  spawner's own heap whose one owner is the spawner again loses
  `FLAG_XHEAP` on its next write and is written in place
  (`Heap::cow_reclaim`): every word that crossed carried an owner, so no
  other thread names it. A job's heap lives as long as the job, so a
  dropped heap gives its chunks and its directory levels back to a
  bounded stock the next heap takes from (`slab/reuse.rs`),
  instead of an unmap and a fresh map per job.
- **Counting worker statics.** Each published `SharedWord` owns one
  count, even when several slots name one object. A compiler fork can
  install that count directly in a fresh read-only static. The worker
  resolves the word on its published heap and checks for a counted
  cross-heap string, scalar array or immutable boxed scalar tuple.
  An array must be shared and unpinned, with packed bytes, single
  precision floats or single scalar words with an explicit scalar
  stamp and no pointer lanes. The count keeps its buffer alive.
  A read-only static can also carry the owner of a string array
  after the same check of every current edge described for
  fork arguments below. Each slot takes one transport count. The
  array owns its buffer and every string occurrence until the source
  heap retires it. A repeated alias adds no extra child count.
  Direct read-only static arrays can use the same checked walk as
  tuple fields below. Only the root count moves. Each inner array
  keeps its own buffer and one owner per child occurrence.
  Other reference arrays keep decode and retain. Ordinary writable
  worker statics still use the isolate copy path.
  For a tuple the published object must be shared and unpinned, have
  the product tag and a zero finalizer key, and store three to sixteen
  words. Each word must have an explicit scalar stamp or a pointer
  stamp resolving to a string or a same-heap array tree with string
  leaves. The read-only fork borrows the graph while the sender waits
  for join. Each nonempty array must be shared, counted, unpinned and
  stamped for one pointer lane. Recheck its current slots on every
  handoff. An iterative walk accepts completed aliases at the same
  depth and requires all leaves at a common depth. A back edge, missing
  proof or scratch reservation failure keeps decode and retain.
  Only the tuple count moves into each worker slot. Every container owns
  its buffer and each child occurrence, even for repeated aliases.
  Writable workers and fork arguments keep their existing contracts.
  The first four words fit inline. Wider tuples own their spill buffer. The
  transport count keeps the tuple and that buffer alive together.
  Only the source heap retires the buffer after the last owner goes.
  Rebinding a static replaces its slot and leaves the counted tuple
  intact. Two-int statics use two scalar slots. A missing stamp or a
  word beyond the sixteen packed kinds keeps the decode and retain path.
  A pure fork snapshots these statics even when its body never reads
  them. This proof covers static installation only.
  The build-folded Coil plan in
  `machine/src/memory/counting/tagged_transfer.coil` chooses carry
  when the incoming and installed owners name the same object. This
  saves a retain and a deferred decrement per installed token. The
  token stays live through lookup and is consumed at the store. A
  cancelled job that never installs it drops the token as usual.
  `Runtime::finish_isolate` releases each installed slot on teardown.
  The last remote decrement still hands the slot to the owning heap
  under the existing atomic and queue protocol. No raw address is
  saved beyond its token's lifetime for later admission.
  Other payloads and strategies keep their decode and retain rules.
- **Counting fork arguments.** A compiler-generated speculative job
  within the host argument limit may carry read-only strings, packed
  bytes, packed single-precision arrays, scalar word arrays and
  short arrays of counted string pointers with
  one plan. Rust validates the slot and supplies the old and new owner
  facts. Coil selects carry for the same object. Rust applies the
  selected count operations. The job
  queue transports an owning `SharedWord`. Its count keeps the slot
  and its published heap alive through the directory lookup and
  prevents reuse during the call.
  This protocol has no separate numeric epoch. The receiving heap
  resolves the exact slot, checks that it belongs elsewhere and
  validates the marked object before borrowing it. An array must be
  shared and unpinned. Packed bytes have `ArrayData::Bytes` storage.
  Single-precision arrays require `ArrayData::Singles`, an owned
  `RawBuf<f32>` with no pointer slots. The worker reads this storage
  directly. It neither unpacks it nor transfers buffer ownership.
  A scalar word array must have `ArrayData::Words` storage, stride one,
  a zero tag mask and an explicit `WORD_SCALAR` stamp. This layout
  occurs in both fixed arrays and vectors. An empty array or a hint
  that no references have been seen cannot establish the stamp.
  These three storage formats have no child references.
  A fourth case admits nonempty arrays of plain `WORD_POINTER` words
  with stride one, no tag mask and traced references. Each handoff
  checks the pinned slice in one pass with constant scratch space.
  Every word must resolve to
  an exact shared, unpinned string. A counted string must be live,
  unsaturated and marked cross-heap on the array's published heap.
  An immortal string must belong to the process-wide frozen arena and
  be untraced. It needs no count and outlives every worker. An immortal
  count on any other heap cannot establish this lifetime. The compiler supplies the
  read-only argument contract. The worker checks each current slot
  under the argument token. A joined caller can write a unique local
  without a runtime copy-on-write check, leaving its root marked.
  That mark alone cannot certify the new children. Each slot
  owns its counted child even when several slots name the same string. The
  token keeps that immutable array alive after the sender drops its
  frame. Only the root count travels. A last remote drop queues the
  array at home, where retirement releases each child occurrence.
  The worker borrows the counted array. It never takes a raw buffer
  or changes the pool responsible for freeing it. A later caller write
  follows ordinary copy-on-write rules.
  `WorkerArgs` keeps one token per carried argument index and exposes
  the values to the entry only after all decoding and retains succeed.
  Cancellation before entry, partial decode and unwind drop each token.
  Normal completion and a Coil panic consume each at its index in the release loop,
  preserving pending-release drains. Aliased arguments each arrive
  with their own count, so no token is deduplicated. Unpublished
  destinations and unsupported shapes keep the existing decode and
  retain protocol. Ordinary channel messages have no compiler fork
  argument contract.

  | Outside the fork policy | Missing transfer evidence or decision | Required host work |
  | --- | --- | --- |
  | Other pointer arrays | Unknown words, constants, mixed homes, deeper graphs and finalizers lack this direct leaf proof. Larger arrays exceed the scan budget. | Trace and count actual owned slots, route last releases home. |
  | Tagged lanes | A tracer can identify active owners from the stride, mask and tag. Carry would also need proof that the exact layout remains stable through entry and all reads, including any conversion to boxed words. | Preserve lane selection and count changes during representation conversion. |
  | Mutable spawns | Determine which owner survives after a possible top-level copy in `portable_to_arg`. | Enforce copy-on-write and keep the original alive across decoding. |
  | Adopted results | `hand_over` chooses whole-heap adoption or sharing after checking eligibility. | Check heap isolation, take the completed heap once under lock, absorb it and account for the result. |
  | Foreign callbacks | Callback statics lack the compiler's read-only fork guarantee. A carry needs an explicit lifetime through callback return and cancellation. | Preserve ABI, synchronized registration and callback lifetime. |

- **Heaps that outlive their thread** (`machine/src/memory/orphans.rs`).
  Each heap id counts its marked objects that are alive. A job whose heap
  still has some when it ends leaves it as an orphan; what other threads
  hand it is freed at any thread's next safepoint (`reap_orphans`), and the
  orphan goes once none is left. A `drop` an orphan's object owes never
  runs, so such an object keeps its orphan. A thread's result is the usual
  survivor: `join` copies it into the joiner's heap and drops the shared
  word (`own_joined_result` in `thread.rs`, #3122), so a program that keeps
  many threads' results keeps no orphans for them. An auto-par chunk's
  result, used up at once, stays shared.
