# Memory in Coil (plan)

Work on `feature/memory-strategy`, after steps 0 to 6 of
[memory-strategy.md](memory-strategy.md). Dimitar's ask (2026-12-15):

1. expose the allocator API to userland;
2. drop the slab, the heap's allocation and the stacks implemented in Rust, in
   favour of the same machinery written in Coil and compiled by Cranelift, so
   that Coil manages its own memory;
3. expose `mem::Strategy` so a program can define its own strategy (allocator
   and memory handling), not only pick one of the built-in four, marked with an
   attribute as `Result` is (`#[lang(result)]`).

Each step below is one PR into `feature/memory-strategy`, gated by local
verification, with callgrind numbers on the realistic suite.

## Where memory lives today (feature tip 35cf2e6)

| Piece | Rust today | Lines |
|-------|------------|------:|
| Fast paths: count changes, young bump, region bump | already Coil (`mem_rc`, `mem_arena`, `mem_gc`, `mem_region`) over `mem::raw` | 490 |
| Slab: 64 KiB chunks, size classes, bump and free lists, chunk directory (address lookups), page release, the chunk stock across heaps, absorb, region chunks, published spans | `memory/slab.rs` | 2,100 |
| Object allocation and free in the runtime: `Heap::alloc*`, `dealloc_gc`, accounting, born headers | `memory/heap.rs` (part of 6,570) | ~600 |
| Release of a last owner: children decrements by kind, the worklist, drops due, weak lists | `memory/counting/rc.rs` | 1,720 |
| Collectors: trial deletion, mark-sweep, conservative scan | `counting/cycles.rs`, `tracing.rs`, `conservative.rs` | ~800 |
| Object buffers: array storage, long strings, shared string buffers, map tables, wide payloads | Rust `Vec` / `String` through the system `malloc` | n/a |
| Stacks: task, generator and deep stacks | `corosensei::DefaultStack` (`mmap` + guard page) | small |

### What it costs now

Share of instructions (callgrind, packaged AOT, `-O aggressive --auto-par off`,
the dashboard's small inputs) spent in the Rust memory code, by group:

| Bench | Release and free (Rust) | Allocation (Rust) | Slab upkeep | `malloc` / `free` (buffers) | Total |
|-------|------:|------:|------:|------:|------:|
| binary_trees | 44.9% | 0.0% | 0.0% | 0.0% | 45.0% |
| hashmap | 3.0% | 1.6% | 0.1% | 0.6% | 5.3% |
| strings | 6.1% + 4.0% `coil_rc_last` | 8.4% | 0.2% | 9.9% | 28.6% |
| word_freq | 5.1% + 2.4% | 6.7% | 0.0% | 0.3% | 14.6% |
| object_walk | 39.5% | 0.0% | 0.1% | 0.3% | 39.9% |
| json_walk | 17.8% | 3.2% | 3.8% | 4.4% | 29.4% |
| csv_group | 14.1% | 6.9% | 4.3% | 8.0% | 33.7% |
| logparse | 11.7% | 4.7% | 0.9% | 9.8% | 29.0% |

So the allocation fast path is already Coil and cheap; what Rust still does,
and does generically, is **freeing**: `rc_release_worklist` alone is 44% of
binary_trees, 16% of object_walk and 14% of json_walk. It dispatches on each
object's kind at run time and pushes every child on a worklist, where the
compiler knows each type's layout statically. That is the part where moving
to Coil can *gain* (type-specialised release code, as Rust's drop glue is),
not only cost. The buffers' `malloc` is the second-largest piece (up to 10%).

## Design

**One contract, two halves.** A strategy is a Coil type that implements the
built-in trait `mem::Strategy` (marked `#[lang(memory_strategy)]` in the
embedded `mem` module, as `Result` is `#[lang(result)]`; the checker verifies
its shape). Its methods are `static fn`, `#[no_alloc]`, over `mem::raw` and
`mem::os`:

- *capabilities*: `static fn counts() -> bool`, `counts_all`, `frees`,
  `collects`, `traces`. They must fold to constants; the compiler reads them
  where it reads `common::MemoryStrategy` today, so the passes need no
  strategy names.
- *fast paths* (emitted in place by native code, as the hooks are now):
  `retain(int)`, `release(int)`, `alloc(class, slot, size, type_id) -> int`.
- *slow paths* (called): `refill(class) -> int`, `free(addr, class)`,
  `alloc_bytes(size, align) -> int`, `realloc_bytes`, `free_bytes`,
  `stack(size) -> int`, `free_stack`, `heap_start` / `heap_end`
  (thread and fork heaps), `collect()`.
- *walks* the runtime needs: `owns(addr) -> bool`, `slot_containing(addr)`,
  `next_slot(cursor)` (leak report, sweep, conservative scan, rc-check).

The built-in `Counting`, `Arena`, `MarkSweep` and `NoFree` become ordinary
`impl mem::Strategy` types in embedded Coil modules. A program picks one with
`#[memory(Name)]` on `fn main` as today, and `Name` may now be its own type
(a user strategy needs `--allow-memory`, since it uses `mem::raw`).

The embedded module is `mem::slab`. The MIR archive keeps the original
`mem_slab::` names for reserved entries, including strategy overrides.
The decoder restores the source names before dispatch. The reserved PCs,
`coil_strategy_*` symbols and build-only `coil_bootstrap_*` symbols are unchanged.

**The slab is Coil.** `mem/slab.coil` holds the chunk table, the size classes,
the bump cursors and free lists in memory it maps itself (`mem::os::map`), in
a layout the runtime reads through `common::memory_layout` as the hooks do
now. The Rust `Slab` goes; `coil_set_chunk_allocator` (embedding) feeds
`mem::os::map`.

**The runtime calls the strategy.** Rust code that allocates (host natives:
strings, `Vec` growth, maps, the interpreter) calls the strategy's entry
points through a table of function pointers the program installs before its
first heap exists (`StrategyTable`, one per program, in `NativeCtx` and
`Heap`). Native code calls them directly. The core runtime keeps the object
layouts and the OS page calls; nothing else of memory.

**Release is compiled.** The compiler emits a release body per class and enum
(`T$release`, `#[no_alloc]`: decrement each counted field, free the slot), so
a last owner's release in native code is a call to the type's own code, not
the generic worklist. A word of unknown type (a generic slot, a host
result) goes through `mem_rc::release_any`, which dispatches on the header's
kind and type id to the same bodies. Deep structures keep an explicit
worklist in the strategy's state, so a long list does not recurse.

**Buffers are the strategy's.** Array storage, long strings, shared string
buffers and map tables move from Rust `Vec`/`String` to raw buffers the
strategy allocates (`alloc_bytes` and friends; a `RawBuf` type in `machine`
replaces the `Vec` fields). The runtime's own bookkeeping (intern tables,
side lists, the compiler) stays on the system allocator.

**Stacks are the strategy's.** Task, generator and deep stacks come from
`stack(size)` (mapped pages and a guard page, `mem::os::protect`), through
corosensei's `Stack` trait.

**Collectors.** The cycle collector, the tracing collector and the
conservative scan stay runtime services a strategy calls
(`mem::counting::collect_cycles`, `mem::tracing::collect`) in this plan; they
read the slab only through the walks above. Porting them to Coil is a later,
separate step (they need stack and register access).

## Engines without native code

The MIR interpreter (comptime, `coil debug`, `--engine mir`) and wasm have no
Cranelift code of the program. Decision 1 below (decided): the strategy's
module is JIT-compiled where Cranelift runs (the compiler process for
comptime and `coil debug`, the runner for `--engine mir`), so every engine on
a native host runs the same Coil allocator; on wasm32 the strategy's MIR
runs in the interpreter until the wasm emitter (#3167) compiles it.

## Steps

7. **OS pages and the strategy table.** `mem::os::{map, unmap, release,
   protect, page_size}` natives (honouring the embedding's chunk
   allocator); `StrategyTable` (function pointers to compiled Coil entry
   points, C ABI wrappers that set the context register), installed before
   the first heap; JIT-compiling the strategy for the interpreter engines.
   Prototype gate: the runtime's string and array allocations through the
   table on the realistic suite; report the cost before going on.
   - 7a. Done: `mem::os` (host natives 290 to 294, archive 8.68,
     `machine/src/os_pages.rs`): `map`, `unmap`, `release`, `protect`,
     `page_size`, gated as `mem::raw` and allowed in `#[no_alloc]` bodies;
     the embedding's chunk allocator moved there, and the slab maps its
     chunks through it. Windows maps with `VirtualAlloc`, as the slab's
     chunks now do too (they were `alloc_zeroed`).
   - On Linux x86-64 and AArch64 with glibc or musl (LP64), the private
     bootstrap object links `machine/src/memory/bytes_unix64.coil` and
     `machine/src/memory/pages_unix64.coil` with the mapping flags and
     release operation in `pages_linux.coil`. It reads the target page
     size from libc. The runtime caches it and passes the alignment mask
     to protection and release, including for 16 and 64 KiB pages. It takes
     a block from the stock exchange or a miss, clears dirty blocks, reuses
     clean directory levels without faulting them in and calls libc for
     fresh mappings, protection, discard and unmap. Partial releases or
     failed advice use an exact zero fill. The same object selects a byte
     pool class from the padded length on allocation and free. Only system
     mappings qualify for the pool's one spare above 32 KiB.
     The target gate applies to the runtime library, including the native
     interpreter and JIT hosts. User FFI grants and the hook ABI are unchanged.
     Rust still freezes the provider at first use, dispatches embedding
     callbacks, reports fatal allocation failures, holds the pool lock and
     keeps the owner word alive. It owns the slab's tables, directory
     registration, heap transfer and release scan orchestration. Stack
     mappings bypass the embedding provider as before.
   - Desktop memory is on by default for macOS x86-64 and arm64 and
     Windows x86-64 GNU. All three link the active-call and wait records.
     The Mac targets use shared Unix bytes, pages and buffer classes with
     `pages_darwin.coil`. Partial ranges are cleared locally. Whole pages
     use the Darwin adapter for `MADV_ZERO`, explicit clearing on failure
     and the final `MADV_DONTNEED` hint. Windows GNU uses the process heap
     via `bytes_windows64.coil`. Its page mapping, unmapping and release
     are Coil too (`pages_windows64.coil`, #3382): one reservation
     committed whole, released by decommitting and committing again, with
     a range that is not whole pages zeroed in place so its neighbours
     keep their bytes. Page size (`GetSystemInfo`) and protection
     (`VirtualProtect`) are Coil as well: the host hands each a scratch
     buffer for the out-parameter and the entry reads the answer back
     (`load32`, the one memory read a linked system entry may make).
     Stacks and backing classes stay in Rust. Installed embedding
     allocators still take priority.
   - To restore the previous desktop allocator and lifetime paths, build
     with `COIL_DESKTOP_MEMORY=0 cargo build --release -p coil -p coil-rt`.
     Unset or `1` selects the default. Other values fail the build. This is
     a build setting, not a runtime switch. Use the same setting for the
     CLI, runtime archive and every cross kit, even with a Linux build
     host. The fallback has a distinct build ID. Kits reject mismatches.
     Mixing loose archives (including `COIL_RT_LIB`) or separately linked
     objects from different modes is unsupported and may go undetected.
     The desktop archive contains the matching `coil targets --build-id`.
     Linux and WASI provider choices are unchanged. Windows x64 MSVC
     retains its previous lifetime path and its separate experimental
     bytes-only setting `COIL_TEST_WINDOWS_BYTES=1`.
   - After a default native release build, run
     `python3 scripts/native_check.py path/to/coil-stdlib/src` to check
     packaged root parity, snapshot fallback and cleanup.
   - 7b. Done: the backend compiles the program's `alloc` hook a second
     time as `coil_strategy_alloc(ctx, class, slot) -> addr` (C convention,
     context in an argument, carried through the JIT, code image and AOT
     entry tables as a pseudo entry), and `Heap::alloc` takes the runtime's
     young slots from it, so native code and the runtime allocate through
     the same Coil code. The interpreter engines keep the Rust slab until
     7c. Cost (callgrind, packaged AOT `-O aggressive`, against 35cf2e6):
     hashmap +1.2%, strings +3.3%, word_freq +3.1%, json_walk +0.5%,
     csv_group +0.9%, logparse +1.5%, binary_trees and object_walk 0%: an
     indirect call where an inline bump was, paid back by step 8.
   - 7c. Done: `coil_native::strategy_entry` JIT-compiles a program's
     hooks alone (once a strategy per process) for the engines that
     interpret: `--engine mir` (`coil` and `coil test`) and `coil debug`
     push its entry onto the interpreter's, so their runtimes allocate
     through the same Coil `alloc`. Compile-time code and wasm32 keep the
     Rust slab until step 9, which moves the slab itself: there the
     strategy's MIR runs on the interpreter (the decision of 2026-12-15).
8. **Release glue.** Per-type `T$release` bodies, `release_any`, the
   counting strategy's `release_last` in Coil calling them; drops due, weak
   lists and shared objects stay calls into the runtime's services.
   Expected gain on binary_trees, object_walk and json_walk.
   - 8a. Done: strings and plain enums. A last owner's release goes to the
     strategy's `last` hook (`mem_rc::last`, compiled as `coil_rc_last`):
     a young string (inline, or a shared view whose buffer it drops a
     reference to) is freed in Coil onto its class's free list; a young
     enum whose payload words all have known kinds goes to `mem_rc::tree`
     (`coil_rc_tree`, apart so that `last` saves no registers for a loop),
     which walks the tree with a worklist linked through the freed
     objects' count and type words and frees every plain enum whose count
     reaches zero. Anything else goes to the runtime through
     `mem::counting::release_word` (native 295); `release_tree` (296) is
     the call into `tree`. Layout entries 18 to 39 name the offsets and
     header words these read (archive 8.69). Callgrind against 7b: binary_trees
     -9.0%, every other bench within +0.3%.
   - 8b. Done: class instances. The heap keeps a plain class table (per
     type index, the packed word kinds of a class with at most four
     fields, every field's kind known and no `drop`; else `0`), and
     `last` and `tree` free a young instance of such a class as they
     free a plain enum: `last` writes the kinds into the dead object's
     store, so `tree` reads every listed object's kinds the same way.
     `tree` visits only a store's pointer words. Layout entries 40 to 47
     (archive 8.70). A generic class, a wide one, one with `drop` or a
     weak handle's target still goes to the runtime. Arrays of
     instances (`object_walk`) are released by the runtime until step
     10 moves arrays' storage.
9. **The slab in Coil.** `mem/slab.coil`: chunks, classes, bump and free
   lists, chunk directory, page release, the stock, absorb, region chunks,
   published spans; the walks; `slab.rs` deleted. `Heap::alloc*` and
   `dealloc_gc` call the table. One PR per sub-step, each leaving every
   engine working; until 9f the engines without native code (comptime,
   wasm32) run the Rust twin of each moved path over the same data, so the
   two never disagree on a structure.
   - 9a. Done: the nursery refill. A nursery class's chunks in use and
     its spare chunks are lists linked through the slab table's chunk
     records (`#[repr(C)]`, which never move), headed in the class's
     cursor (`Bump::used`, `Bump::spare`); the Rust `Vec`s went.
     `mem::slab::refill(class, slot)` (the new embedded `mem::slab` module)
     moves the class's next spare chunk to the head of its used list and
     points the cursor past its first slot; native code compiles it as a
     second strategy entry, `coil_strategy_refill` (pseudo pc
     `STRATEGY_REFILL_PC`, carried through the JIT, code image and AOT
     tables as `coil_strategy_alloc` is; `StrategyTable { alloc, refill }`
     replaces the heap's lone `alloc` pointer). The runtime calls it once a
     class's chunk and freed slots are spent; with no spare chunk it adds
     one (released, from the stock, or mapped) and calls again. Native
     code never emits `refill` in place, so a spent chunk still reaches the
     runtime's allocation path and its safepoints. Layout entries 48 to 53
     (40 to 47 are 8b's), archive 8.71 (8.70 is 8b's). No new natives.
   - 9b. The chunk table and directory in Coil memory. The table's
     segments and the two-level directory live in pages `mem::slab` maps
     (`mem::os::map`); `mem::slab::add_chunk` writes a record and its
     directory buckets and widens the `[lo, hi)` span, and `refill` maps a
     fresh chunk itself (so it returns 0 only when the OS has none).
     Lookups (`chunk_for`, `owns`, `contains_slot`, `slot_containing`, the
     recent-chunk cache) read the Coil table: from Rust through the
     layout entries, from hooks through `mem::slab::chunk_of(addr)`.
   - 9c. The old space: free lists per size class (the small-class index,
     the class list), carving a chunk into a class's list, `alloc` and
     `free` for old slots, as strategy entries `alloc_old(class)` and
     `free(addr, class)`; `Heap::alloc`'s old path, `dealloc_gc` and the
     sweep call them. The free lists become intrusive (linked through the
     freed slot, as the nursery's are), which removes their `Vec`s.
   - 9d. Page release, the stock and absorb: the scan for empty chunks
     (`release_empty_chunks`, `give_back_empty_chunks`), `mem::os::release`
     of their pages, the process-wide chunk stock as a Coil list under
     `cas64`, and `absorb` (a job heap's chunks taken over) as a Coil walk
     that relinks records; the directory levels' reuse goes with them.
   - 9e. Regions, publishing and the walks: region chunks (`region_refill`,
     open and close, the saved cursors), the process-wide published
     directory, heap ids, remote frees and orphans' lists, and the walks
     the runtime needs (`next_slot`, `young_spans`, `region_spans`) as
     Coil entries over the table.
   - 9f. The bootstrap fallback now runs Coil (#3392, #3393). The
     build compiles the embedded slab bodies into target objects with
     the same entry ABI on native and wasm32. A bare heap needs neither
     a program archive nor a runtime JIT. When a compatible older program
     lacks an individual hook, dispatch uses the linked Coil entry, not a
     second Rust implementation. Interpreter paths can also use the
     program's interpreted entries when supplied.
   - Slab release (#3382). The host in `machine/src/memory/slab/`
     walks freed slots while it owns the pages and resolves slot membership.
     The following helpers are linked by `machine/build.rs` and have
     no program hook IDs or archive entries.
     - `stock_limits` initializes retention once per process. Keep at
       most 256 chunks and 32 directory levels. Check for returns after
       adopting at least 64 chunks.
     - `adoptable` runs after the worker stops and promotes the nursery.
       The worker validates the result slot before shutdown. The host
       samples capabilities, sharing, remote frees, nursery and per-object
       state into `AdoptionFacts`. Coil requires both capabilities, no
       blockers and live bytes covering at least a quarter of resident
       slab bytes.
     - `adoption_counts` plans the previous batch's return budget and
       the new adopted chunk, allocated byte and live object totals. The
       host attempts returns before transferring the incoming slab and
       commits the totals afterwards. Publication, directory edits and
       ownership of backing allocations stay with the host.
     - `stock_budget` bounds the scan by the requested chunk count and
       the room in a locked snapshot. Inconsistent counts grant no room.
       The snapshot reserves nothing. The existing `stock` hook rechecks
       capacity on each push. Released lists transferred with a heap
       remain local, retain their order and have no stock limit.
     - `release_push` and `release_take` keep the released chunks in
       Coil lists through the chunk records: class heads linked through
       `CHUNK_CLASS_LINK` from the slab's one `released` word, each
       class's records newest first through `CHUNK_LINK`. Old, nursery and
       region refills share `release_take` after local slots and any
       spares run out. The host verifies the record and class before
       committing the transition.
     - `region_chunk` keeps an open region's chunks of a class in a list
       headed by the region cursor's `used` word, marking each record
       (`CHUNK_REGION`). `region_switch` saves the heads with the cursors,
       `region_spans` walks the lists and `region_close` pops each chunk
       onto its class's spares.
     - `adopt_list` moves an absorbed slab's released lists and nursery
       spares onto ours: by the other table's record index it finds our
       record for each chunk, links them in the same order and puts each
       class's list in front of ours. The host still copies the records
       into its table and gives the absorbed heap's id back.
     - `chunk_register` keeps the directory every heap shares: its leaves
       (mapped on first use, never unmapped), both entries of each 64 KiB
       bucket a chunk covers and the published span, which only grows
       (`lo` starts at -1, so an unpublished process rejects every address
       with the span alone). `slot_owner` answers which published heap
       has a whole slot at an address (`CHUNK_SLOT_MAGIC` is the slot
       size's reciprocal), checking a record's start before its shape.
       The host keeps the root array and the span as statics. The program
       `publish` entry keeps its place in the strategy ABI but is unused.
     - `chunk_transition` in `machine/src/memory/slab/lifecycle.coil`
       changes the state byte in each chunk's record (`CHUNK_STATE`;
       `prepare_scan` reads it there) and returns the updated
       inactive count. Both released and retired records leave the slot
       walk. Released records remain owned and may be carved again.
       Retired records permanently leave publication, transfer and drop,
       even if another heap reuses their address before publication.
     - `detach_level` consumes the one-based slots recorded by `add_chunk`.
       After the last reader and tag unlink, the host supplies each slot
       and finally zero for the root. Only a successful detachment returns
       an address to the stock. Repeated teardown returns nothing.
     - `free_rows` walks a free list in bounded batches: it finds each
       slot's chunk through the table's directory, writes `[slot, chunk]`
       rows and counts the slot to its chunk. The release scan uses it for
       every old and nursery free list. `count_free_slots` adds the
       nursery cursors' unallocated tails.
     - `prepare_scan` walks all nursery spare lists once per scan, checks
       each index and marks the tally directly. Inactive records override
       spare markers. The existing `scan` hook then selects chunks one
       segment at a time under the two budgets.
     - `prune_nursery_chunks` unlinks selected records from used and
       spare lists while the records are stable.
     - `filter_free_slots` preserves survivor order and returns only
       changed links. Old classes use bounded batches, carrying the
       first survivor, tail and pending gap. Nursery classes reuse
       their snapshot so no freed slot is read twice (#3291).
     Rust commits links and cursor resets before publishing a chunk to
     the stock or releasing pages. It retains global registration and cache invalidation,
     allocation provenance, mapping and embedding callbacks, locking,
     remote queue synchronization and heap transfer. Missing program
     hooks for directory operations, class lookup, carve, allocation,
     free, queue operations, publication, transfer splicing, scan and
     page release already dispatch to linked Coil. A bare heap cannot
     invoke a program-owned byte allocator. Direct platform calls from
     Coil remain outside this step (#3378). Page discard via
     `release_empty_chunks` is Unix-only. Stock retirement is separate.

10. **Buffers.** `alloc_bytes` / `realloc_bytes` / `free_bytes`; `RawBuf`
    replaces `Vec<Value>`, `Vec<u8>`, `String` and the map table's storage
    in heap objects.
    - String `+` (#3414): the runtime in Coil concatenates in Coil
      (`concat` in `rt.coil`). The Rust runtime's `StrData::concat` keeps
      only the object: the tail claim (a CAS on the buffer's claimed
      length, then the copy) and the copies into an inline, owned or grown
      result run in `string_join` in `machine/src/memory/string_storage.coil`,
      linked like the other private planners on native and wasm32. Host
      native 269 stays the entry until those engines allocate string
      objects from Coil.
11. **Stacks.** `stack` / `free_stack` through corosensei's `Stack` trait.
    - The built-ins share Coil hooks for guarded task, generator and deep
      stacks. Pools keep the owning program alive through the last unmap.
      A failed guard releases the mapping. Windows commits pages on demand.
12. **`mem::Strategy` public.** The `#[lang(memory_strategy)]` trait, the
    original proposal, became a public `mem::Strategy` trait with separate
    registration and selection. Register a concrete class with
    `#[memory_strategy(batch)]` for `--memory batch` across the program.
    Select it on the entry point with `#[allocator(Batch)]`. Check the
    impl shape (E0416), fold the capabilities at compile time, and record
    the qualified strategy type in the archive.
    - 12a. The public trait exposes the five policy capabilities. A selected
      impl must fold to a policy the runtime supports. The archive keeps the
      qualified type alongside that policy. See `examples/memory_policy.coil`.
      On `main`, `#[allocator(Batch, size = 2)]` binds a literal to
      the class's typed static field before type checking. Fields can be
      `int`, `float`, `bool` or `string`. With only `--memory batch`, the
      declared defaults apply. The selected class's module needs
      `--allow-memory`. Existing `#[memory(Type)]` remains valid.
      Names without a matching field configure the underlying heap.
      `capacity` (also `arena_size` for Arena) caps allocated bytes per heap
      at safepoints. A stricter host limit still applies. Collectors accept
      `gc_threshold` in bytes and an integer `growth_factor` of at least two.
      Counting's `max_depth` bounds trial deletion, retaining the frontier
      without truncating live tracing. These options require positive integers.
    - 12b. Byte hooks can call `mem::host::{alloc, resize, free}` under
      `#[no_alloc]`. Embeddings can install the three C callbacks together
      with `coil_set_buffer_allocator` before use (see [embedding.md](embedding.md)).
      The built-in strategies use them for heap buffers when installed.
      The compiler now binds optional [low-level methods](memory.md#optional-low-level-hooks)
      to the selected program's reserved entries. Custom nursery methods
      take precedence over built-in cursor and free-list shortcuts.
      Native MIR and the debugger use the JIT table. The WASI runner and
      test harness bind the same restricted MIR as interpreted packages.
      An interpreter-only native host can also run guarded stack hooks
      through the restricted OS page services. WASI parks frames and has
      no native stack mappings. Compiled WASI bodies call the runtime
      for custom strategies even for fixed-size nursery objects.
      A compile-time isolate
      uses its own embedded strategy and sandbox permissions. A runtime
      grant does not authorize running the application allocator inside
      the compiler. Arbitrary extern calls remain outside the hook ABI.
13. **Docs and tooling.** memory.md, the website's memory page, spool's
    `[memory] strategy` naming a type, `info memory` for user strategies.

Estimate: 7: 4-6 d, 8: 6-9 d, 9: 8-12 d, 10: 8-12 d, 11: 2-3 d, 12: 6-9 d,
13: 2-3 d; 36-54 days.

## Decisions

| # | Question | Recommendation |
|---|----------|----------------|
| 1 | Engines without native code | **Decided 2026-12-15:** JIT the strategy where Cranelift runs; wasm32 interprets it until the wasm emitter compiles it. One allocator, no Rust fallback. |
| 2 | Rust's own allocations (runtime bookkeeping, compiler) | Stay on the system allocator; only what Coil code can reach (objects, their buffers, stacks) is the strategy's. |
| 3 | Collectors | Stay runtime services the strategy calls; port later. |
| 4 | Marker spelling | `#[lang(memory_strategy)] trait Strategy` in the embedded `mem` module; user types `impl mem::Strategy`; `#[memory(T)]` names one. |

## Collector follow-up

14. **Counting cycle collection.** Move trial deletion and live tracing to
    Coil independently of the stable C ABI work in #3378 and #3381.
    - 14a. At a safepoint the runtime builds a candidate table from counted
      edges and explicit roots. Protect pinned and cross-heap objects and
      keep the frontier when `max_depth` bounds discovery.
    - 14b. Run `mem::slab::cycle_pass` on native and interpreter engines.
      Subtract every internal edge, then trace from outside owners and
      protected rows without a depth limit. Keep all trial state off the
      object headers.
    - 14c. Recheck after finalizers and generator closes. Test duplicate
      edges, retained cycles, resurrection, allocation pressure and the
      depth boundary. Compare the classifications in debug builds.

The [Linux AOT lifetime driver](memory.md#linux-aot-lifetime-driver)
uses the linked Coil bootstrap for typed frame capture, suspension
generations, finalizer claims and cleanup sequencing. Runtime services
still supply scheduler and heap facts, execute callbacks and perform
physical release. Counting uses
precise roots and counted owners. MarkSweep's conservative stack and
register scan is a separate collector.
