# Automatic regions and stack slots

Plan for removing heap allocations the compiler can see die together
(automatic regions), then the ones a callee only borrows (stack slots).
Started 2026-12-23 on main `0f4a80d`.

## Where the allocations are

`COIL_ALLOC_CENSUS=1` (with `coil --mir`) sorts every allocation the MIR
makes by where its object goes (`compiler/src/mir/alloc_census.rs`);
`COIL_ALLOC_CENSUS_WHY=1` names the use that let it escape. Runs on the
dashboard benchmarks and the realistic workloads (`-O aggressive`,
`--auto-par off`, reduced inputs):

| Workload | Stays in its body | Only passed to a callee | Handed back to the caller |
|---|---|---|---|
| 18 kernel benches | 0 | 0 | binary_trees 100%, rest negligible |
| binary_trees | 0 | 0 | 100%, then stored in the parent node |
| interp | 0 | 0 | 100%, AST nodes stored in their parent |
| logparse | 0 | 0 | 100%, then pushed into `split_byte`'s result |
| wordfreq, csv_group | 0 | 0 | about 55%, the same `split_byte` push |
| json_walk | 0 | at most 16% | 52%, values stored in their parent |

An allocation that stays in its body is already gone: field SROA
(`hir/query.rs`), `readonly_sroa`, `tuple_sroa`, `enum_sroa`, `slice_sroa`
and `phi_sroa` remove every one the census can see. What is left is made in
one function and kept by another, mostly as a node of a tree that dies all
at once, or an element of a per-line batch. Objects the runtime makes
(strings, `Vec` storage) are not in this count.

Freeing those trees is the cost: `coil_rc_tree` is 41% of binary_trees'
instructions (AOT, depth 16, callgrind). Putting its trees in an arena
region by hand (a region clone of `bottom_up` called inside
`#[memory(Arena)] region { }`) removes that, but costs more than it saves
today: +73% instructions, 2.2x the time. Both runtimes walk every region
object at the region's end (the Rust runtime's `Heap::region_exit`, the
Coil runtime's per-object list in `rt.coil`), so a region is as dear per
object as freeing it, plus its own bookkeeping.

## Steps

### 1. Cheap region exit (both runtimes)

- A *closed* region's end gives its chunks back without visiting its
  objects. A region is closed when nothing in it holds a counted heap
  object and no object in it owns a buffer: the compiler proves it per
  region (step 4) and passes it to the exit.
- The runtime keeps a *dirty* bit per open region, set when one of its
  allocations falls back to the heap (a type with a `drop`, the gate shut,
  a shape native code does not bump) or makes an object with a buffer. A
  dirty region takes the full walk, so a wrong guess costs time, never
  memory.
- The Coil runtime bumps region objects into chunks of the region's own,
  as the Rust runtime does, instead of listing heap slots.
- Closing the outermost region clears the region cursors, so no later
  allocation bumps into chunks it gave back.
- An unwind past a region's frame closes the region (full walk).

### 2. Region-capable functions (HIR)

A function is *region-capable* when its result is fresh
(`!Summary::shared_beyond_args`) and the objects its result reaches never
escape another way. Its *result sites* are the `Make`s and the calls of
region-capable functions whose values its result may reach. A coroutine, a
body with a `region { }` of its own, and one whose effects may park or
yield are not region-capable.

### 3. Region clones

`f$region` is `f` with its result sites flagged `HirFlags::REGION` and its
result-feeding calls retargeted to their own clones. Only code inside a
region calls a clone, so the region hook always has the right region open.
A temporary of the clone that is not a result site stays in the heap.

As built: `hir::region::mark_clone` flags every `Make` and fresh-result
call of the body that nothing lets escape but through its result
(`hir::region::mark` flags the calls of a region's own code the same
way). Codegen emits the clone right after the function
(`flush_region_clone`, under the function's own state), and a flagged
call's `Call` (`MirFunc::region_calls`, never archived) goes to the
callee's clone once the caller's MIR is attached. A callee compiled after
its caller has no clone yet, so that call stays on the heap path. An early
free (`FreeEarly`) of a flagged object is dropped, as the region ends it;
a site that a free may meet beside a heap object stays the heap's.

Region end: native code marks the region *dirty*
(`COUNTS_REGION_DIRTY`) for an object that is not an enum, or an enum
with a word that is not a number or an immortal object, and `gc_weak`
marks it for a weak target. A clean region's end skips the walk that lets
go of children: its chunks are cleared and kept. The runtime in Coil reads
the mark; the Rust runtime's end walks its objects as before.

Binary trees (depth 16, `bottom_up` inside `#[memory(Arena)] region`,
AOT on the runtime in Coil, callgrind): 4.21 billion instructions on the
heap, 3.30 billion through the clone (-21%). `coil_rc_tree` falls from
1.71 billion to 45 million.

### 4. Region inference (callers)

A statement, or a loop body's iteration, becomes a region when a call of a
region-capable function in it makes a result that nothing reads once the
scope ends (the escape facts' `region::mark` test, with the call as the
site). The scope gets `RegionEnter` / `RegionExit` and the call goes to the
clone. A scope is refused when any other region-flagged allocation in it
(of an enclosing clone) may outlive it, or when it may suspend. The exit is
closed when the region's object types hold only numbers, immortal objects
(unit variants) and results of region clones.

As built: a clone is *heavy* when it calls itself or another heavy clone
for its result, or makes its objects in a loop; with no written region in
its module, only a heavy clone is made. `hir::region::infer` opens a region
around each statement that calls a heavy clone, before early frees run (a
free splits a call from the statement its result dies in), and keeps one
only where `mark` flags something in it. A statement that may leave early
(`return`, `break`, `continue`, `yield`) gets none. Only a counting
program with escape analysis on and no debugger gets them.

Callgrind, AOT on the runtime in Coil, with and without: `binary_trees`
(`--fold-calls off`) 38.6 million instructions down to 30.7 million
(-20%). `csv_group`, `interp`, `json_decode`, `json_walk`, `logparse`,
`wordfreq`, `binary_trees_iter`, `enum_churn`, `enum_payload_walk` and
`coro_objects` are within 0.01%. Making every clone heavy cost
`csv_group` 4.7% (a region per parsed field).

### 5. Safety

Escaping-case tests: a region result stored into an outer variable, a
static, a parameter's object, returned, captured by a closure, sent to a
thread, held by a `Vec` made outside, a panic inside the region, a
generator or task inside it. Gates: rc-check, the leak smoke, MIR verify,
the memory-arena and memory-gc cells, both engines.

### 6. Stack slots

An object a callee only borrows (`Summary::escapes` / `keeps` clear for
that argument) lives in its caller's frame. The runtime looks objects up by
slab address in about 200 places, so it must recognise a frame object
first; the census puts this at most 16% of json_walk's allocations.

As built (*frame slots*): the runtime never sees a frame object, so it
needs to recognise none. `mir::frame_slots` picks, after every MIR pass,
the allocations native code may make in a stack slot of their body:

- an instance or a payload variant whose words own nothing (numbers,
  program strings, unit variants), of a type with no `drop`;
- every use of it, and of each word it travels as (a φ, a cast, a
  barrier's token), reads it in place: a field or payload read, a tag
  test, a count change, a number or immortal word stored in a field native
  code writes in place, its own early free, an unwind home only counted,
  or an argument of a direct call (not a tail call) whose body only
  *borrows* that parameter (`frame_slots::borrowed_params`: the same test
  on the callee's parameter, recursive calls included, with no return);
- none of those words is live where the allocation runs again, so a loop's
  slot holds one object at a time;
- its body has no `yield` and no debugger reads it.

The MIR does not change. Native code writes the object's image into the
slot with the immortal count (`Plan::frame_allocs`, `Place::Frame`), so
every count op leaves it alone and its early free is skipped; when the
inline allocation refuses (the gate shut) the helper makes it in the heap,
and the same counts free it there. The interpreter and wasm keep it in the
heap. A runtime that checks every store (debug, GC stress) gets none, nor
do the arena and the tracing collector. `COIL_FRAME_SLOTS=0` turns them
off; `COIL_FRAME_SLOTS=report` names each body's count.

The census was right that real code has few: callgrind, AOT on the
runtime in Coil, on against off, `json_walk` 83.8 million instructions
down to 82.4 million (-1.6%, its `unwrap_or(JsonValue::null())`
defaults); `csv_group`, `interp`, `json_decode`, `logparse`, `wordfreq`,
`binary_trees`, `binary_trees_iter`, `enum_churn`, `enum_payload_walk`
and `coro_objects` within 0.03%. The hit bench `examples/perf/frame_borrow`
(two `Vec2`s and an enum per pass, read by `#[inline(never)]` callees):
1.19 billion instructions down to 270 million, 81 ms to 24 ms.
