# Memory: strategies, reference counts and the collectors

The compiler selects a program's strategy from `#[allocator(Name)]` on the
entry module's `fn main` or `--memory`. Both must agree when used together.
`#[memory(Name)]` remains valid. The archive records the qualified type,
the ownership policy and the heap options. Ownership operations in existing
code therefore keep the same meaning when a program is loaded.
See [memory-strategy.md](memory-strategy.md) for the original decisions, and
[coil-runtime-aot.md](coil-runtime-aot.md) for the runtime (`rt.coil`), which holds the heap.

| Strategy | `--memory` | What is counted | What frees the rest | Collector |
|----------|------------|-----------------|---------------------|-----------|
| `Counting` (default) | `rc` | every object | its count reaching zero, early frees, reuse in place | cycle collector, for the classes that can close a cycle |
| `Arena` | `arena` | resource objects only | its heap's end (a thread, a fork), or a region's end | none |
| `MarkSweep` | `gc` | resource objects only | the tracing collector's sweep, or its heap's end | mark and sweep, conservative stacks |
| `NoFree` | `none` | nothing | its heap's end | none (experimental) |

A *resource object* is an instance of a class with a `drop`, a coroutine, a stream or a handle:
it keeps its count under Counting, Arena and MarkSweep, so its `drop` runs when its last counted
owner goes, at the end of its scope as under `Counting`.

## Choosing and configuring a user strategy

[The Batch example](../../examples/memory_policy.coil) registers a class with
`#[memory_strategy(batch)]` and implements `mem::Strategy`. The compiler
checks the five public static `#[no_alloc]` methods below. Each must return a
compile-time boolean. A combination must match a supported policy.
Registration alone does not replace the runtime's object layout or release code.

Run `coil --allow-memory --memory batch examples/memory_policy.coil` with
the standard library on the module path. It prints `two`. With only the flag
and no entry-point attribute it prints `one` from the field's default.

- A loaded module registers its key program-wide. `--memory policy::Batch`
  can select the class by its qualified name. Use `--allow-memory=policy`
  to limit access to the defining module and its children. This grant
  allows raw pointer operations, so review the module first.
- `#[allocator(Batch, size = 2)]` replaces the initializer of the static
  field `Batch::size` before type checking. The key must match a field
  of the same literal type (`int`, `float`, `string` or `bool`). Runtime
  expressions, duplicate settings and unknown keys fail compilation.
- Unbound names configure the heap. `capacity` limits bytes per heap at
  safepoints, subject to any stricter host limit. Arena also accepts
  `arena_size` for that limit. Collectors support `gc_threshold` in bytes
  and `growth_factor` of at least two. Counting accepts `max_depth` for
  trial deletion. It preserves objects beyond that depth. All these
  settings take positive integers.
- In Spool, `[memory]` with `strategy = "policy::Batch"` and
  `allow = ["policy"]` passes the selection and grant separately.
  At a debugger stop, `info memory` reports the class, key and policy.

### Optional low-level hooks

In an inherent `impl Batch`, define a method as
`#[no_alloc] pub static fn`. All arguments and results are `int` words
except the result of `free_stack`, which returns unit. The selected
class replaces the corresponding built-in entry before MIR capture.
Unspecified entries keep the built-in implementation. Only a trusted
module granted memory access may supply these methods.

| Method and arguments | Contract |
| --- | --- |
| `alloc(class, slot, size, type_id)` | Inline allocation. Return a counted slot or zero for the runtime path. Preserve the accounting and finalizer checks in `mem_rc.coil`. |
| `take_young(cursor, slot)` | Take an uncounted slot from a nursery cursor. The caller accounts for it. Zero requests a refill. |
| `refill(class, slot)` | Move a spare chunk into use and return its first slot. |
| `free_young(head, addr)` | Link a poisoned nursery slot to its class. Return zero. |
| `alloc_old`, `free`, `next_slot`, `scan` | Accepted, and never called: the heap has no old space and gives no pages back. The build warns. |
| `alloc_bytes(size, align)`, `realloc_bytes(addr, sizes)`, `free_bytes(addr, size)` | Implement all three. Sizes include the ownership prefix. Resize receives the old and new sizes in adjacent words. Return zero on allocation failure and keep the original live on failed resize. Release returns zero. |
| `stack(size)`, `free_stack(addr, size)` | Implement both for native stacks. Include the low guard page, keep it inaccessible, and release the entire mapping. |

A custom `take_young` owns the nursery cursor. Without an explicit
`alloc`, both generated code and the runtime request a slot through
`take_young` before refill. If you also supply `alloc`, it gets the first
attempt. Return zero to delegate to the runtime. In the runtime call
`size` is zero and `type_id` is -1 because the caller handles byte
accounting and type checks. A successful `alloc` still counts one live
object. A successful `take_young` leaves all accounting to the caller.

With a custom `free_young`, Counting routes last-owner release through
the runtime so the inline string and tree paths cannot bypass the method.
These hooks apply to physical slot operations. A refill supplies its first
slot directly. In-place reuse, region allocation, and bulk reclamation
do not imply individual nursery hook calls.

Use raw loads, stores, bit operations, comparisons and wrapping arithmetic.
The compiler folds references to the selected class's literal integer and
boolean fields in these methods. Hooks run outside the ordinary call frame.
They cannot access runtime statics, allocate managed objects or call
arbitrary functions. Byte hooks may use `mem::host` or the buffer mapping
provider. Stack hooks use `mem::os`. See the
[host buffer example](../../tests/mem/custom_bytes.coil).

Cursor, table and scratch addresses are borrowed only during a call.
Never keep them in a field. A returned slot must belong to the requested
class and be writable for its entire size. Keep the header and free-link
layout compatible with the other hooks. Buffers and stacks can outlive
the allocating thread. Their release methods must work on another thread.
Raw hook implementations can corrupt the heap if they violate these
contracts. The compiler checks signatures and operations, and cannot
prove pointer validity.

Hooks are bodies of the program. The backend defines each, and the runtime is
compiled with the calls of the ones a strategy brings
([coil-runtime-aot.md](coil-runtime-aot.md#a-strategys-own-hooks)), so another
program pays nothing. Native code and wasm run the same hooks. Compile-time
evaluation uses the built-in strategy.

## The contract

**Capabilities.** `common::MemoryStrategy` answers what the passes ask; nothing else in the
compiler names a strategy:

| Capability | True for | What reads it |
|------------|----------|---------------|
| `counts` | `Counting`, `Arena`, `MarkSweep` | count insertion (`rc_insert`), the runtime's count ops |
| `counts_all` | `Counting` | reuse in place (`RcReuse`), copy-on-write's count test |
| `frees` | `Counting` | early frees free (else they run only `drop`s); a finished job's heap is absorbed |
| `collects` | `Counting`, `MarkSweep` | allocation pressure and `gc::collect` run the collector |
| `traces` | `MarkSweep` | objects are born with the traced mark; the tracing collector runs |

**Events.** The compiler lowers ownership to MIR ops every engine runs: `Alloc` / `AllocAt`,
`RcInc` / `RcDec`, `FreeEarly`, `Cow*`, the heap stores, `RcReuse`, safepoints. Which of them a
body carries depends on the capabilities above.

**Hooks.** A strategy's fast paths are Coil: the embedded modules `mem_rc`, `mem_arena`, `mem_gc`
and `mem_region` (`compiler/src/prelude/mem_*.coil`), `#[no_alloc]` ([no-alloc.md](no-alloc.md)),
over `mem::raw` (loads, stores, `layout(which)` for the runtime's offsets, which native code folds
to a constant) and the strategy's slow paths (`mem::counting::count_shared` / `release_last`,
`counters`, `bumps`). Native code emits a hook's MIR in place of each count op and allocation it
lowers (`Lower::emit_hook`), so the analyses keep reading the MIR ops. `coil-wasm` calls
the runtime for some of the same events.

**Born header.** An object's first header word depends on the strategy (`born` in
`rt.coil`, `Plan::born_count` / `Plan::born_traced` in native images): a count of one under `Counting`;
under `Arena` and `MarkSweep` the immortal count for every kind but a resource, so no count op
touches it, and under `MarkSweep` the `TRACED` byte too, which tells the sweep it is the
collector's to free.

**Runtime.** `rt.coil` has one heap for every strategy ("The allocator" below), the cycle
collector (`cycles`), the tracing collector (`trace`) and the regions. A program links only what
its strategy and types need.

## Regions

`#[memory(Arena)] region { … }` in a `Counting` program (or a bare `region { }`, which names the
program's strategy) places the region's objects in chunks of its own. The compiler picks them at
compile time from the escape facts (`HirFlags::REGION`: an allocation whose value reaches no
escaping or returned sink and no local read after the region; `MirFunc::region_allocs`); native
code bumps them through the `mem_region` hook with the immortal count. A region's end releases
what they hold of the heap's counted objects and keeps
the chunks for the next region. Control may not leave a region past its end (`return`, `raise`, `?`, `yield`,
`defer`, `break`: E0416). A region outside the entry module that names a strategy needs
`--allow-memory=MODULE` (E0414).

## The tracing collector

Under `MarkSweep`, `gc::collect` and allocation pressure mark from the roots, then free the
objects the collector owns that stayed without a mark. What they hold of counted objects is given
back first, so a resource only garbage held is dropped right after. The roots are:

- the statics;
- every object the collector never frees: a counted resource, a constant, one C code holds;
- word by word, every stack a thread or a fiber waits on and the registers it had
  (`coil_rt_save`): a word that points at or into an object keeps it, so a dead local of a frame
  that still runs can keep what it named until the frame returns;
- the runtime's own blocks (`RUNTIME_TRACE_ALLOC`).

Threads share the heap, so it runs while the others stand still
([coil-runtime-aot.md](coil-runtime-aot.md)). A wasm program has its roots on the shadow stack
([wasm.md](wasm.md), "The tracing collector's roots").

# The counting strategy

The rest of this page is the default strategy: every object counted, and the cycle collector.

## The count

Every heap object starts with a header (`common::rt_layout`): kind, flags, the tracing collector's `traced` mark and a 32-bit `count`. The count is the number of
places that own the object:

- heap words the runtime and native code store (fields, elements, captures, enum payloads, a
  coroutine's arguments before it starts, task records, FFI roots, statics);
- frames' words, which the compiler counts with `RcInc` / `RcDec` (`coil_native_rc` where
  native code does not do it in place).

`COUNT_IMMORTAL` (the saturated value) marks an object that never dies: interned strings, unit
variants, `()`, the comptime snapshot's objects and statics' constant data. Increments saturate
below it, so a count can stick but never wrap.

An object is freed when its count reaches zero (`release` in `rt.coil`): its children are
decremented in turn by the same rules (each word's kind says whether it names one), its weak handles clear, and its slot goes back to its size
class. A class with `fn drop()` or a suspended closeable generator is not freed on the spot: it goes
on a list of due drops and the next safepoint runs the `drop` (or the close) and then frees it. In a program
with a `drop`, an op that may let go of a last owner (`MirInst::may_release`: `RcDec`, `RcReuse`, a
store of a reference over the word it replaces, a host native that is neither pure nor a leaf, such
as `vec_clear`) polls right after it, and a body holding one also polls before it returns
(`drop_polls` and `release_poll` in `coil-native`). The
helpers flag a due `drop` in the context's `gc_due`, so a replaced element's or a cleared vector's `drop` runs at that op, not at whatever
safepoint comes next (#3209, #3524, #3536). The poll waits past the count bookkeeping right after
the op (`MirInst::defers_release_poll`), so a word a host call returned has its owner first. Those
bodies count as moving arrays and collecting; a strategy's hooks never poll, and a program without
a `drop` polls nowhere.

## Who owns what: the insertion pass

`compiler/src/mir/rc_insert.rs` runs on MIR after the optimizer, so both backends compile the same counted bodies. Its module doc is the reference; in short:

- each value that may hold an object is a *root* or an *alias* of one (a cast, the untagging of a
  niche word, a store's destination);
- a parameter is *borrowed*: the caller keeps it alive across the call;
- a call's result is *owned* (a body returns its result owned), a φ is owned, and any other root (an
  allocation, a load, a host call's result) is incremented where it is defined;
- an owned root is decremented after its last use, or on the edge where it dies, and on every way
  out including panics (unwind homes) and `break` / `continue`; a `return` moves it to the caller.
- a tail call leaves the caller nothing to release after it, so it enters a twin of its callee,
  `name$own` (`owning_tail_twins`), that owns its parameters: an argument that dies at the call
  moves in, one that lives on is incremented. The twin keeps no unwind homes, so the frame is
  still reused. Coroutine bodies own their parameters the same way.
- a direct call whose argument dies at the call enters the twin too, when the callee *consumes*
  that parameter (matches it or reads its payload, and allocates an enum or an object): the
  argument moves in instead of living on in the caller until after the call. Runtime entries,
  call folding and indirect calls keep the borrowed body.
- a host call to a *leaf* native (`LEAF` in its `common/src/host.rs` row, `common::HostReach`)
  cannot panic, collect, run code or overwrite or release a reference it can reach: it needs no
  unwind homes for what the frame owns, ends no borrow of a load and splits no inc / dec pair. Any
  other host call is treated as one that may do all of that.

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
the runtime (`take`) releases its words and leaves a placeholder in the slot (an
instance of no class with no fields, count one), and the allocation writes the new
object over it; otherwise it is the plain decrement and the allocation takes a fresh slot. Payload
words or fields incremented on their way out just before the decrement (`moved`) keep the old
object's owner when the slot is kept, so a rebuilt node changes no count of the children it carries
over. A slot kept across an op that may unwind (a call, a panic, an allocation) waits in a frame
home, cleared at its allocation, and the cleanup pad releases the placeholder, so an unwound frame
leaves nothing behind (a body with a tail call keeps no homes and leaks it, as it leaks its other
words). Native code reads the count first: an object someone else still owns loses this owner in
place, and a last owner goes to `coil_native_rc_take`. `COIL_RC_REUSE=0` turns the pass off.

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
descriptor closes and a generator's `defer`s run where the scope ends. A local that is a stream or
a generator gets that free at `-O 0` too (`keep_closing`).

Host natives follow the same convention: they take borrowed arguments and return owned results.
Runtime stores (`set_field`, `Vec` / `HashMap` natives, the key index, string builders) increment
the word they store and decrement the word they overwrite.

## Why frames are no roots

Every word a frame uses is owned by a count, the frame's own or that of a holder that outlives the
use. So the cycle collector needs nothing from frames: an object a frame names already has an
owner outside the heap in its count. Native code still compares
`NativeCtx::gc_epoch` around calls that may run code and reloads array views when it moved
(`epoch_mark` / `epoch_check` in `coil-native`).

## Copy-on-write from the count

Value types (structs, `Vec`, `HashMap`, strings) copy on write. A share still sets the header's
`shared` flag, but the count ends its stickiness: a write copies only when the object is marked
shared *and* its count is above one. The count alone is not enough: a
`use (mut b)` capture holds a count without sharing a value. Pins (`CowPin`) stay a flag. See [cow-calls.md](cow-calls.md) and [view-classes.md](view-classes.md).

## Identity handles and finalizers

- `gc::Weak` is cleared when its target's last owner goes.
- `gc::Root` is a strong handle (one count) until `unroot`.
- `fn drop()` runs when the count reaches zero, or at the end of the owning scope; it runs once.
- `gc::collect()` runs the due drops and then the cycle collector.

At the program's end the `drop`s of what is still alive run, then their objects go. The order is
that of the heap: independent `drop`s have no language-level order.

## Coroutines and tasks

An unstarted coroutine owns its arguments. Once started, its saved words belong to its frame, so
freeing it skips them. Never-started generators and tasks are freed by counts (task records
own a count).

## Auto-par and threads

Threads share one heap region, and each allocates from cursors of its own
([coil-runtime-aot.md](coil-runtime-aot.md)). A value crosses to a thread, a channel or a fork by
pointer, once `FLAG_SHARED` and `FLAG_XHEAP` are set on every object it reaches: such an object is
counted atomically by every thread and copied before a write
([send-sync.md](send-sync.md)). A value with an object that is written in place crosses as a copy.

A fork's body only reads what it is handed, so its arguments and the spawner's statics are taken
as they came. Native code of a program that starts a thread or forks (`Plan::shares` in
`coil-native`) tests the header's `FLAG_XHEAP` in every inline count op and sends a marked object to
the runtime; a program that does neither emits the plain header update.

## Cycles

A write to a shared value copies it, so only an identity object can close a cycle: a `shared` or
`drop` class whose type graph reaches back to itself, or one holding a function or a coroutine. The
compiler marks those types (`TYPE_CYCLIC` in the program's class tables), and the classes whose
fields can reach one (`TYPE_HOLDS`).

Counting uses synchronous trial deletion (Bacon and Rajan), `cycles` in `rt.coil`. A cycle turns
into garbage when the last owner outside it lets go, so a collection starts from the objects that
lost an owner since the last one and still have one. A count that goes down to such a value sets a
mark in the object's header (`GEN_MARKED`, a bit of the generation byte), in the `release` hook, the
runtime (`cy_mark`) and wasm code alike. A store that moves the frame's owner into an object counts
nothing, but may put the last owner of a cycle inside it (`x.next = x`, `x` dead after): it marks
the stored object. A program with no cyclic type marks nothing (`mem::raw::cyclic()` is a constant
of the program), nor does a count of a new object whose class holds none.

The collection reads each object's header for the mark, takes it off, and passes by the objects
whose class cannot hold a cycle. With no object left there is no walk: a graph that only lives on
costs a look at its headers (#3728). `gc::collect()`, a walk with a depth limit (`max_depth`) and one
with a strategy's `cycle_keep` or `cycle_walk` start from every live object of a cyclic type
instead. When garbage stays for a reason that is no count (a generator whose frame cannot be read,
a pinned object, a `drop` another thread must run), the walk puts the marks back, so the next one
looks again.

From each of those objects it walks what that object reaches and takes the owners it finds off a
copy of each count. One with owners left has one outside the heap (a frame, a static, the runtime), so
it lives with all it reaches, as does what lies past the depth limit (`max_depth`). The rest own
only each other: their `drop`s run first, with the whole set still owned, a suspended generator
among them is closed, and what is still garbage after that is freed. The pass uses scratch space
linear in the objects it walks and the links between them, and changes no count. It passes by
strings and objects of a class that holds no cycle: they go when their owner does. Without a depth
limit it reads each object once: it records the links it finds (`cy_links`) and marks what lives by
those.

The words of a generator suspended at a `yield` are on its own stack. Before each yield the body
names its frame's homes and a mask of the ones that own a count (`MirFunc::counted_homes`), which
the collector reads as the generator's children. A frame with a counted home past the 64th names
nothing, and its generator stays live with what it reaches.

A collection starts at a safepoint once the thread allocated its room (below), and on
`gc::collect`. A program with no cyclic type links none of this.

A selected class with Counting's capabilities may supply
`#[no_alloc] pub static fn cycle_keep(int owners, int incoming) -> bool`.
See [FanIn](../../examples/collector/policy.coil) and its
[entry point](../../examples/collector/main.coil). The usual defining-module
memory grant still applies. The compiler folds literal class settings and
checks the installed MIR for an acyclic scalar computation. It refuses
raw loads, stores, host services and calls other than wrapping arithmetic.
This is a retention policy for Counting. It cannot change ownership
lowering, run finalizers, force reclamation or request a tracing pass.

With the predicate, the runtime counts for each candidate the owners it has inside the walk, and
asks with its count and that number: true keeps it and what it reaches, false changes nothing.
The predicate sees no address.

Counting can additionally run a strategy-authored depth-first walk.
See [LongCycles](../../examples/graph_collector/policy.coil) and its
[driver](../../examples/graph_collector/main.coil). The compiler applies
the same acyclic scalar restrictions to
`#[no_alloc] pub static fn cycle_walk(int previous, int reply) -> int`.
Starting with (0, 0), each call returns zero to stop or a command. The
next call sees that command verbatim and the cursor's scalar reply.
Only the low three command bits reach the trusted `mem::slab::cycle_cursor`.
The other bits are private strategy state.

| Low bits | Cursor operation |
| --- | --- |
| 1 | Next unseen start at depth zero, otherwise next outgoing target. Reply 0 for unseen, positive active depth, -1 finished, -2 exhausted. |
| 2 | Enter the selected unseen vertex. Reply with the new one-based depth. |
| 3 | Leave the top vertex, pruning any remaining edges. Reply with the new depth. |
| 4 | Add the selected vertex to the live seeds. Reply with the current depth. |
| 5 | Roots at depth zero selects the next unseen seed. Reply 0 for a selection or -2 when exhausted. |

Only a successful Next or Roots leaves a selection. Every Enter consumes one
unseen vertex, so the stack fits in two words per candidate (index and
edge cursor). The trusted cursor initializes both words on every push
before publishing the depth. No scratch pointers survive a collection or cross a finalizer callback.
The cursor derives all indices from validated rows and edges. User code
cannot rewrite a label, cursor, count or existing mark. A full walk needs
at most V + E successful advances, V + 1 exhausted advances, V pops and
V + E selections acted on. The runtime enforces that bound (4V + 2E + 1)
even for a policy that repeatedly asks for the end of a list. A protocol
error (private reply -3) or budget exhaustion retains the whole batch.
The stock first command is zero, which skips the walk. A new snapshot after callbacks
starts a fresh walk.

### Closed live sets

A first command of exactly 5 selects classification for this snapshot.
Other walks continue to add retention seeds before the usual Counting
pass. Only a classifier can issue Roots. See [RootDfs](../../examples/closed_collector/policy.coil)
and its [driver](../../examples/closed_collector/main.coil). The driver
keeps one ring reachable through a live owner and discards two others.

Before classification the trusted incoming pass counts every internal
edge, including repeats. The runtime adds every row whose strong count
differs from that total to the required seeds. This includes outside
owners. Explicit roots, depth frontiers, protected objects and predicate
marks remain required. Roots shares the start cursor with Next and skips
unseeded rows without visiting them. A skipped row may be reached later
through an outgoing edge. The strategy follows Next from entered rows,
finishes vertices with Leave and submits the set of finished vertices
by returning zero.

The runtime rejects a proposal with an open frame, an omitted seed or an
edge from the proposed live set to its complement. Rejection retains the
whole batch. The closure check proves by induction that every descendant
of every required seed is live. A valid proposal may retain additional
closed components. It replaces queue propagation for this snapshot only.
The check takes linear time and borrows the depth labels. No host address
or mutable metadata is passed to the strategy. Counting ownership,
safepoints, callbacks and physical reclamation are unchanged.

### Collection threshold

After a collection a thread may allocate as many bytes as let the heap grow by the
`growth_factor` option (at least two; 2 by default), and no fewer than the `gc_threshold` option
(`gc_room` in `rt.coil`). A heap with a `capacity` looks again before it is reached.

Counting frees what no cycle holds, so its garbage shows as growth. A thread that spent its room
first measures the heap (`cycles_early`): until it holds that much more than the last collection
left, or than the least seen since, no walk is made and the thread gets the rest as room, at least
a quarter. `gc::collect` always collects, and so does a heap with a `capacity`.

## The allocator

The heap is one region of reserved addresses, carved into 64 KiB chunks of one size class each
([coil-runtime-aot.md](coil-runtime-aot.md)). The chunk table says a chunk's slot size, so any
address gives the object it lies in with no search. Each thread has a cursor per class
(`NativeCtx`): native code bumps it, or pops the class's list of freed slots, in place, and asks
the runtime when both are spent. The layout it writes and reads is in `common::rt_layout`.

A freed slot goes on the list of the thread that freed it. Slots are reused; a chunk keeps its
class, and no pages go back to the OS while the program runs.

The last owner's decrement of a typed word calls the module's generated `coil_rc_last`, which
frees a string in place: an inline one, or a view of a shared buffer some other string still
holds. Anything else calls the runtime (`coil_native_rc`). An instance whose fields the object's
class tables know (`coil_rt_classes`) is freed in place too.

### Heap buffers

Arrays, map cells, large strings and class fields past the inline slots have their storage in a
block of its own, from the C library's `malloc` or, in a library for a C host, from
[the host's callbacks](embedding.md#supplying-byte-storage-from-c). A strategy's `alloc_bytes`,
`realloc_bytes` and `free_bytes` replace it for the whole runtime. An array is three words:
pointer, length and capacity.

## Checks

- **`COIL_RT_COUNT_CHECK=1`** (CI's opt-in `harness rc-check` cells): the runtime is compiled with
  a check at the program's end (`COUNT_CHECK` in `rt.coil`): a live object whose count is 0 or
  past its range is reported, and the program fails. Cycles are collected every 64 KiB, so a
  count that is too low shows as an object freed while in use. Each of those collections also walks
  from every object of a cyclic type and fails when that finds garbage the marks missed. The `rc-check-gc` and
  `rc-check-arena` cells run the corpus under those strategies.
- **`COIL_RC_LEAKS=1`** (the `leak-smoke` cell): at exit the program prints what is still allocated
  that no static reaches (`coil rc-leaks: N objects, B bytes (kinds)`; under another strategy than
  `Counting` the line names it, `coil rc-leaks (gc): …`, and only counted objects can be left);
  `tests/rc_leaks_cli.rs`.
- **`coil debug`**: `info memory` shows the strategy, the live objects by kind and by what frees
  them, the collections run and the regions open ([debugger.md](debugger.md)).
- Debug builds and `COIL_MIR_VERIFY=1` check the count ops like any other MIR op.
- The `memory-arena` and `memory-gc` cells of opt-in CI run every corpus under those strategies; a
  file about counting says why it is left out on its `// @skip memory-arena|memory-gc <why>` line.

## Known gaps

- A cycle through a suspended generator whose frame has a counted home past the 64th leaks.
- A frame that unwinds through a panic past code without unwind homes, and a coroutine abandoned
  before it finishes, can leave objects to the leak report.
- Under `Arena`, a resource held by an uncounted object drops at its heap's end, not at its
  owner's scope end.
- Under `MarkSweep`, a resource in a cycle through traced objects stays until its heap ends (the
  collector never frees a counted object nor what it holds), and a weak handle clears only when a
  collection frees its target.
