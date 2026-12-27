# Memory strategies (plan)

> **Status: historical.** The Rust runtime this page describes (the `machine` crate) and the MIR
> interpreter are gone; programs run on the runtime written in Coil
> ([coil-runtime-aot.md](coil-runtime-aot.md)). The decisions hold; what the steps say of Rust code does
> not. The strategies as they are: [memory.md](memory.md).

Work on `feature/memory-strategy`. A program's memory management becomes a
*strategy* chosen at compile time: the compiler emits ownership events and type
metadata, and the strategy decides what each event costs. The strategy owns the
allocator, the counts, any collector and the roots; the core runtime keeps no
memory code beyond OS memory and the object layouts. The assessment and its
measurements are in the project's "Pluggable global memory strategy for Coil" doc.

## Decisions (2026-12-13)

| # | Decision | Answer |
|---|----------|--------|
| 0 | Architecture | The strategy owns all memory; the compiler emits events and metadata |
| 1 | Scope | The contract, counting as the default, an arena and a tracing GC |
| 2 | Fast paths | Written in Coil (raw memory intrinsics, checked `#[no_alloc]`), inlined; no per-backend fallback |
| 3 | Registration | Program strategy only from the entry module or `coil.toml`; a library's own `#[memory(X)] region { }` needs a grant (`--allow-memory <package>`) |
| 4 | `drop` | Resource types (`drop` classes, streams, coroutines) keep counts under every strategy |
| 5 | Arena frees | At a region's end and when its heap (thread, fork) ends; no `reset()` |
| 6 | GC roots | Conservative scan of thread and fiber stacks first |
| 7 | Archives | Record the strategy, refuse a mismatch |
| 8 | Mixing | Program strategy plus `#[memory(X)] region { }` blocks only |

## Events

| Event | MIR today |
|-------|-----------|
| `alloc(shape)` | `Alloc`, `AllocAt` |
| `retain` / `release` | `RcInc` / `RcDec` |
| `last_use` / `scope_end` | `FreeEarly` |
| `share` / `unique` | `Cow`, `CowIndex`, `CowPin` |
| `store(holder, w)` | `HeapFieldStore`, `StoreIndex`, `ArrayPush` |
| `reuse(dying, shape)` | `RcReuse` |
| `safepoint` | polls, `GcBarrier` |

## Steps

Each step is one PR into `feature/memory-strategy`, gated by local verification;
the default build stays identical to `main` until a program picks another strategy.

0. **Strategy selection and capabilities.** `--memory rc|none` (default `rc`);
   capabilities (`counts`, `frees`) switch count insertion, reuse and early
   frees; the runtime takes the strategy from the program; the archive records it
   and a mismatch is refused. `none` is the experimental arena without frees.
   Done: `common::MemoryStrategy`, archive 8.60. Under `none` the compiler
   emits no count operations or reuse and always frees early (a scope's end is
   where a `drop` runs); every heap that runs the program's code takes the
   strategy, keeps no counts and frees nothing; copy-on-write keeps the sticky
   shared flag. Known limits until step 4: a `drop` object that leaves its
   scope (returned, stored, matched out) runs its `drop` at exit, since
   decision 4's counts for resource types are not there yet; and heaps are not
   given back when they end, so a program that forks many heaps (auto-par)
   can run out of heap ids.
1. Raw memory intrinsics and the `#[no_alloc]` checker.
   Raw memory done (archive 8.61): the virtual module `mem::raw` has
   `load8` / `load16` / `load32` / `load64`, `store8` to `store64`, `cas64`,
   `fetch_add64` (sequentially consistent, on an aligned word) and `copy`
   (`memmove`), each on an address held as an `int`. They are host natives
   270 to 280 (`machine/src/raw_mem.rs` for the interpreter); native code
   lowers all but `copy` to the instruction (`Lower::lower_raw_mem`). A
   module that names `mem::raw` needs `--allow-memory` (every module) or
   `--allow-memory=MODULE` (that module and the modules under it), the grant
   of decision 3, outside `--allow-all`. Memory comes from `extern "c"`
   (`mmap`, `malloc`) under `--allow-libc`.
   The `#[no_alloc]` check is done too ([no-alloc.md](no-alloc.md)): a
   function marked with it, and every function it calls, must be free of
   the events above for the build's strategy, or the compile fails with
   E0415. The user documentation for both comes with step 6.
2. `mem::Strategy` trait, `#[memory(...)]` registration, `coil.toml` key via
   spool, `region { }` with `#[memory(X)]`, library grants; runtime natives
   through a strategy table.
   Registration done: `#[memory(Counting)]` or `#[memory(NoFree)]` on the
   entry module's `fn main` chooses the program's strategy (Dimitar,
   2026-12-13: the same argument form as a region's). `--memory` may name the
   same strategy, not another; another module's `fn main`, any other
   function, or a name the build does not know is refused (E0416). The
   pipeline reads it after discovery (`Pipeline::choose_program_memory`),
   before anything lowers. The names are the built-in strategies' until
   step 3 makes them `mem::Strategy` types a program imports.
   Regions done: `region { … }` parses as a statement and may carry
   `#[memory(X)]` (any other attribute is E0119). Attribute expansion
   (`attrs::lower_regions`) records each named strategy with its span and
   replaces the region with its block, so every later stage sees a plain
   block. `Compiler::check_regions` refuses a name the build does not know
   and, until the arena (step 4) lets a second strategy run beside the
   program's, any strategy but the program's (E0416). A region that names
   its strategy outside the entry module needs `--allow-memory=MODULE` (or
   the bare flag), else E0414; a bare `region { }` names nothing and needs
   no grant.
3. Counting as `mem::rc::Counting`: fast paths in Coil, inlined, matching the
   hand-written native code; `rc.rs`, `cycles.rs`, `slab.rs` move to the
   strategy's library.
   Sub-steps, each a PR into the feature branch; the hand-written paths stay
   the default until the Coil hooks match them on callgrind (flagships with
   `--fold-calls off`, the realistic suite, and a hit bench per hook):
   - 3a. Count hooks. Done: `retain` / `release` are written in Coil in
     the embedded module `mem_rc` (`compiler/src/prelude/mem_rc.coil`,
     `#[no_alloc]`) over `mem::raw`, the new `mem::raw::heap()` and
     `shares()`, and the counting strategy's slow paths
     `mem::counting::count_shared` / `release_last` (host natives 280 to
     283, archive 8.62). The header and heap layout was written into the
     source from `common::memory_layout`, which the runtime asserted
     against its own offsets (since 3d the hooks ask `layout`). Every module takes the module in; the hooks are kept through the tree shake, captured for
     native code and then dropped from the program. Native code emits a
     hook's MIR in place of each `RcInc` / `RcDec` it counted inline
     before (`Lower::emit_hook`), so the MIR every analysis reads keeps
     its count ops: the emitter takes constants, integer bit operations
     and compares, `mem::raw` loads and stores, `prelude::num`'s wrapping
     adds and the strategy natives, folds a branch on a constant (`shares()`
     is one) and makes a block that calls a slow path cold; anything else
     in a hook is an internal error. On callgrind the hooks match the
     hand-written counts within 0.5% on the realistic suite and the
     flagships (`--fold-calls off`), and the corpus passes the same.
   - 3b. Done: the hooks are the default and the only count code native
     code emits. The owned and counted stores (`owned_moves_in`,
     `owned_released`, counted field and element stores) count through
     them too, and the hand-written `emit_rc` is gone. A program's archive
     carries the hooks in its MIR section; bodies that carry none (a
     hand-built test's) take the embedded module's, compiled once
     (`embedded_hooks`). A branch on a hook's compare takes the compare
     itself. On callgrind the realistic suite is within -0.4% to +0.1% of
     the hand-written counts but for csv_group at +0.9% (register
     allocation in its hot loop; wall time unchanged), and the corpus
     passes the same, from a code image too. `coil_rc_last`'s young string
     free stays the counting strategy's `release_last` until 3d.
   - 3c. Done: a young object's slot comes from the strategy's `alloc`
     hook (`mem_rc::alloc(class, slot, size, type_id)`): the heap's gate,
     the `drop` bit of an instance's type, the class's bump cursor, then
     its list of slots freed early, and the counters it adds to; `0` sends
     native code to the allocation helper, which refills (the hook's
     `return 0` jumps straight there). Native code writes the image. Two
     natives give the hook the heap's state, `mem::counting::counters()`
     and `bumps()` (284, 285, archive 8.63), with their layout in
     `common::memory_layout`. Arguments that are constants fold the hook's
     branches on them. A slot `RcReuse` kept still goes in place in native
     code (reuse is the counting passes'). On callgrind the realistic suite
     is within -0.3% to +0.5% of 3b (csv_group -0.9%).
   - 3d. Done: the counting strategy's state and slow paths are its own.
     The heap's count fields (on, frees, the pending and due lists, the
     leak exemptions, the cyclic types, the collector's runs) are one
     `CountingState` (`heap.counting`), and `rc.rs` and `cycles.rs` live
     under `machine/src/memory/counting/`, the strategy's module. The slab
     (`slab.rs`) stays core: the arena (step 4) and the tracing collector
     (step 5) allocate from it too, so every strategy shares it. Hooks no
     longer carry layout numbers: `mem::raw::layout(which)` (host native
     286, archive 8.64) gives the runtime's own offset for a name of
     `common::memory_layout` (`-1` for an unknown one), and native code
     folds it to a constant when `which` is one, as it always is in a
     hook. An archive built against one heap layout thus runs on another.
     The emitted code is the same as 3c's: on callgrind the realistic
     suite is within -0.07% to +0.08% of 3c, and the corpus passes the
     same, from a code image too.
   - 3e. Done: the collector is the strategy's. The core runtime's
     collection points (`gc::collect`, a heap over its cap, allocation
     pressure at a safepoint) run the program's strategy's collector
     (`collect.rs`, `strategy_collect`): the counting strategy's cycle
     collector, whose pass over the roots now lives with it
     (`memory/counting/collector.rs`), and none under `NoFree`, which
     also has no pressure check due (`MemoryStrategy::collects`). The
     root walk (`for_each_root`) stays core, for the tracing collector of
     step 5. The arena (4) and mark-sweep (5) add their arms there.
   The MIR interpreter counts through the runtime (`coil_native_rc`); it
   moves to the hooks with wasm. wasm's inline counts
   (`rc_inline`, a 32-bit layout) are rewritten as hooks once `layout`
   answers for the wasm32 runtime.
4. `mem::arena`: bump per heap, sticky COW, frees at region and heap end;
   counts for resource types (decision 4) under strategies that count nothing.
   MIR words carry no class, so which objects a count op counts is decided
   where the object is made: under the arena every object but a resource
   one is born with the immortal count, which the count hooks already leave
   alone, so they are the counting strategy's.
   - 4a. Done: the `Arena` program strategy (`#[memory(Arena)]` on
     `fn main`, `--memory arena`, archive memory code 2, 8.65). Capabilities
     split: `counts` (count operations compiled, a last owner releases:
     counting and the arena) and `counts_all` (every object counted, so
     reuse in place and copy-on-write's count test: counting only). Its
     hooks module `mem_arena` has the counting `retain` and `release` and an
     `alloc` that only bumps (no slot freed early is reused; a type with a
     `drop` goes to the helper). The runtime makes every object but an
     instance of a class with a `drop`, a coroutine, a stream or a handle
     immortal as it allocates it (`Heap::born_uncounted`), and native code
     writes the immortal count in the image of each object it makes
     (`Plan::born_count`). So a `drop` runs when the last counted owner
     goes, also after its object left its scope; a resource held by an
     uncounted object (a `Vec` of files) waits for its heap's end.
     Copy-on-write keeps the sticky shared flag. No cycle collector runs.
     A test file names its strategy with `// @memory arena`.
   - 4b. Done: heaps given back when their job ends, under the arena and
     `NoFree`. Two things kept them: a job heap taken over whole by its
     joiner (`Heap::absorb`) brings its garbage along when nothing frees
     it, so `Heap::adoptable` now asks `MemoryStrategy::frees` and the
     result is copied out instead (3,000 jobs that each leave 2,000
     strings: peak RSS 582 MiB -> 29 MiB, as under counting); and an
     object shared by pointer with another thread keeps its heap as an
     orphan until its count falls, which no count does under `NoFree`, so
     `share_root` copies there (the arena already copied: its objects are
     immortal). That lifts the heap-id limit of step 0.
   - 4c and 4d. Done: `#[memory(Arena)] region { }` in a counting
     program. No header bit: the immortal count of 4a marks a region
     object, so the counting hooks already skip it. The design changed
     from the first plan (an outlined body whose result and assigned
     outer locals were copied out at `}`, with a compile error for any
     other escape): the escape facts pick which objects a region makes,
     so nothing is copied and nothing is refused but a jump out.
     - `Compiler::check_regions` records an arena region of a counting
       program (`Checker::arena_regions`); one of the program's strategy,
       or an arena one in a program that frees nothing, stays a block. A
       `return`, `raise`, `?`, `yield` or `defer` in it, or a `break` or
       `continue` past it, is E0416: the region ends at its `}`.
     - HIR build makes it `{ enter; let r = { … }; exit; r }`
       (`Builtin::RegionEnter` / `RegionExit`, lowered to
       `mem::region::enter` / `exit`). Once the body is optimized
       (`hir/region.rs`, after early frees), each `Make` of the region is
       flagged `HirFlags::REGION` when the escape facts show nothing reaches
       its object once the region closes: no code of the region lets it
       escape (a store into an object not of this body, a callee that keeps
       it, a capture, a `yield`), and no local read outside the region
       may hold it or an object holding it. Everything else (what the
       region hands out through an outer variable or an outer object, a
       resource, a callee's or the runtime's allocation) is counted in the
       heap as anywhere else. The walk is flow-insensitive; a site past the
       escape facts' first 63 is never flagged.
     - MIR lowering puts a flagged `Make`'s own `Alloc` in
       `MirFunc::region_allocs` (MIR section format 33 archives it).
       Native code emits the `mem_region::alloc` hook there in place of
       the program's: it bumps the open region's per-class cursors (layout
       entry `HEAP_REGION_BUMPS`) and asks `mem::region::refill` for a
       chunk when one is spent; the image carries the immortal count. Slot
       reuse (`rc_reuse`) skips them. With no region open (an allocation a
       pass moved out of one) `refill` gives 0 and the helper allocates in
       the heap. The MIR interpreter and wasm allocate them in the heap: the
       same program without the region's placement.
     - Region chunks are nursery-class chunks the slab hands out and takes
       back (`Slab::region_*`), so every object lookup finds a region
       object; a region inside a region saves and restores the cursors.
     - `Heap::region_exit`: what the region's objects hold of the heap's
       counted objects is released first, while the region's objects are
       whole (a counted object freed then may hold one of them); then
       their payloads are dropped, their slots poisoned and the chunks go
       back to their class's spares.
     - Later: a callee reached from a region compiled against the region
       hook (its allocations stay counted today, unless HIR inlining
       brought them into the region); count operations on region objects
       elided where the compiler knows the word is one.
   - 4e. Done. The `memory-arena` cell of opt-in CI
     (`scripts/ci_harness.sh memory-arena`) runs every corpus with
     `--memory arena` on native code and the MIR interpreter. A file about
     counting is kept out by its `// @skip memory-arena <why>` line: weaks
     that clear when counts free their object, heap growth checks, the cycle
     collector, and drop classes held by an uncounted object (they drop at
     heap end). The rest passes as under `Counting`.
     Numbers, `-O aggressive --auto-par off`, `Arena` against `Counting`
     (instructions under callgrind on the small inputs; best of three wall
     times and peak RSS on the dashboard inputs):

     | Bench | Instructions | Wall | Peak RSS |
     |-------|-------------:|-----:|---------:|
     | binary_trees | -18.8% | 0.22 -> 0.41 s | 9 -> 400 MiB |
     | hashmap | -1.4% | 0.22 -> 0.19 s | 67 -> 67 MiB |
     | strings | +0.4% | 0.17 -> 0.20 s | 96 -> 208 MiB |
     | word_freq | +1.0% | 0.31 -> 0.31 s | 73 -> 176 MiB |
     | object_walk | -22.2% | 0.33 -> 0.21 s | 82 -> 74 MiB |
     | json_walk | -14.9% | 0.78 -> 0.66 s | 329 -> 364 MiB |
     | csv_group | -4.1% | 0.44 -> 0.30 s | 177 -> 191 MiB |
     | logparse | -3.0% | 0.53 -> 0.87 s | 68 -> 534 MiB |

     A program that keeps what it makes runs faster as an arena; one that
     makes garbage in a loop pays in memory, and the page faults of that
     memory cost more wall time than the counts saved. That is what a
     region inside a `Counting` program is for.
5. `mem::gc::MarkSweep`: conservative roots, mark and sweep over the slab.
   Resource objects keep their counts (decision 4), as under the arena;
   every other object is born with the immortal count, so no count change
   touches it, and with the `TRACED` mark in its header's fourth
   byte, which tells the sweep it is the collector's to free (a constant,
   an interned string or a frozen object is immortal without it).
   - 5a. Done: the `MarkSweep` program strategy (`#[memory(MarkSweep)]`
     on `fn main`, `--memory gc`, archive memory code 3, 8.67;
     `MemoryStrategy::traces`). The header's spare fourth byte holds
     `TRACED`: the heap's born header (`traced_header_word`) and native
     code's object images (`Plan::born_traced`) write it with the immortal
     count, and a kind that may be a resource gets it where the arena makes
     it immortal (`born_in_arena`); a recycled slot clears it. Its hooks are
     `mem_gc.coil`, the arena's under a module of their own, so native code
     that finds them in a program's bodies knows its objects are traced. No
     collection yet: a program runs as under the arena.
   - 5b and 5c (one step: native frames and Rust locals hold traced words,
     so a collector over precise roots alone could not run). Done:
     `gc::collect` marks from the runtime's roots (`collect::for_each_root`:
     host roots, statics, handles, `drop`s due), from every object the
     collector never frees (a counted resource object, a constant), whose
     words it walks as live, and from conservative words
     (`machine/src/conservative.rs`, decision 6), then sweeps the traced
     objects left unmarked (`memory/tracing.rs`): what they hold of counted
     objects is given back first (`Heap::free_cycles`), so a resource only
     garbage held is dropped right after. The conservative words are the
     callee-saved registers spilled where the host call that collects was
     entered (`conservative::from_here`), every word of the running
     thread's stacks from there up (its own stack, then each fiber it
     switched into: `enter`, `leave`), the stack of each suspended fiber
     (`note_suspend`, `forget`) and the MIR interpreter's registers
     (`register_words`, named by each running activation). The runtime's
     own struct is left out of the scan: it holds its roots precisely, and
     stale words (a chunk's bounds) of its own. A word names an object when
     it lies in a live slot of the heap's chunks, at its start or inside it
     (`Slab::slot_containing`). Program string constants, which native
     code caches outside the heap, are made immortal without `TRACED`, as
     is every object made immortal on purpose (`rc_set_immortal`). Only a
     program whose strategy traces pays for the hooks: they are one relaxed
     load (`conservative::on`) otherwise. Native MIR supplements the stack scan
     with validated parked publications. A complete standalone WASI
     snapshot from main or a bounded chain of direct calls can substitute for the scan (see [memory.md](memory.md)).
     Being conservative, a dead word in a live
     frame (a local of an inlined callee) keeps what it names:
     `tests/mem/marksweep_collect.coil` marks its garbage makers
     `#[inline(never)]`. Under `--memory gc` the corpus fails only in the
     files the arena cell skips (counting-specific tests).
   - 5d. Done: when it runs and what it keeps. `MemoryStrategy::collects`
     takes in `MarkSweep`, so a safepoint collects once the bytes allocated
     pass the threshold the last collection left (`cycles_due`,
     `cycles_ran`), as the cycle collector's; both safepoints a native call
     reaches (`host_collect`, and the one after a call that allocated) scan
     from their entry (`conservative::from_here`). A loop of garbage that
     peaks at 640 MB under the arena stays near 1 MB. Each thread's heap
     collects its own on its own thread: an object other threads' heaps may
     name (`FLAG_XHEAP`) or C code holds (pinned) is a root, as the sweep
     cannot see those owners. A weak handle is counted (a root that does
     not reach its target): the sweep frees the target through `rc_free`,
     which clears its handles. A conservative scan keeps a weak's target
     while a stale word names it, so the counting tests that expect a weak
     to clear at a given `collect` cannot hold here (5e skips them).
   - 5e. Done: the `memory-gc` opt-in CI cell (`scripts/ci_harness.sh
     memory-gc`: native, then mir, `--memory gc --cell memory-gc`); 40
     counting tests carry `// @skip memory-gc <why>` (weaks that clear at a
     given `collect`, memory given back at once, the cycle collector,
     regions of a `Counting` program, a drop class held by an uncounted
     object). Tuning: native allocation takes a slot the sweep gave back
     inline (`mem_gc::alloc` pops the bump class's free list, as
     `mem_rc`'s), a pointer word's child is found by a range test and its
     header (`rc_object_of_kind`, the cycle collector's too), the sweep
     gives back counts without a set of the garbage (every counted object
     is a root) and skips that walk when no object is counted, and the
     marks stay in this heap's chunks (another heap's object is its own
     collector's). On the dashboard benches against `Counting` (AOT
     `-O aggressive`, callgrind on small inputs, wall and peak RSS best of
     three on the dashboard's inputs):

     | bench | instr gc | instr arena | wall rc / gc / arena (s) | peak RSS rc / gc / arena (MiB) |
     |---|---|---|---|---|
     | binary_trees | +34.3% | -18.8% | 0.17 / 0.35 / 0.38 | 10 / 26 / 401 |
     | hashmap | -0.7% | -1.5% | 0.22 / 0.22 / 0.22 | 68 / 68 / 67 |
     | strings | +31.3% | +0.5% | 0.15 / 0.21 / 0.19 | 96 / 145 / 208 |
     | word_freq | +30.2% | +1.2% | 0.26 / 0.45 / 0.27 | 74 / 186 / 177 |
     | object_walk | +37.1% | -22.2% | 0.56 / 0.46 / 0.36 | 83 / 98 / 74 |
     | json_walk | +15.5% | -14.8% | 0.61 / 0.84 / 0.55 | 330 / 373 / 365 |
     | csv_group | +11.4% | -4.0% | 0.30 / 0.34 / 0.26 | 177 / 190 / 192 |
     | logparse | +13.8% | -2.7% | 0.41 / 0.56 / 0.73 | 69 / 102 / 535 |

     The tracing collector bounds what the arena cannot (binary_trees and
     logparse peak at a fifth of the arena's memory) at the cost of marks:
     each collection walks what is live, so a large live structure
     (object_walk, json_walk) is walked again at each doubling of the heap.
     `Counting` stays the default.
6. Tooling and docs. Sub-steps, each a PR into the feature branch:
   - 6a. Done: the heap check and the leak report under every strategy.
     The `rc-check` build's heap check (`Heap::rc_check`: no word names a
     freed slot, no count below its heap owners) runs before each cycle
     collection, after each tracing sweep and at each region's exit; the
     `rc-check-gc` and `rc-check-arena` opt-in CI cells run the corpus
     under those strategies with it (`--cell rc-check,memory-gc`, so both
     cells' skips apply; the tracing collector after every 64 KiB
     allocated, since each trace reads the thread's stacks). It found that
     a task waiting inside a generator left its own stack out of the scan.
     `COIL_RC_LEAKS=1` names the strategy when it is not `Counting`
     (`coil rc-leaks (gc): …`): what an arena or a tracing program leaves
     is counted (resource) objects only.
   - 6b. Done: `info memory` in `coil debug` (and `coil debug --memory`):
     the strategy, live objects and bytes by kind (counted, traced,
     immortal), collections run, open regions.
   - 6c. Done: `docs/internals/memory.md` rewritten around the contract:
     the events the compiler emits, the capabilities that switch passes,
     the hooks, and each strategy's runtime side.
   - 6d. Done: user docs. The coil-website page on memory strategies
     (`#[memory(…)]` on `fn main`, `region { }`, `#[no_alloc]`,
     `mem::raw`, `--allow-memory`, what each strategy costs, with the step
     5e numbers; coil-website#318), the `coil-language` skill's attribute
     and module rows, and spool's `[memory] strategy` taking `Arena` and
     `MarkSweep` (spool#98). The website and spool merge after the feature
     reaches `main` and `edge`.
