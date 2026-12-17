# Ownership and reclamation handoff

The memory-strategy migration separates selecting dead objects from returning
their storage. These are distinct from source-language ownership rules:
a collector that selects from a checked graph does not enforce a new
ownership model.

## Current boundary

- Counting discovers a graph of actual objects and counted edges in the
  host. Coil can classify dense rows; the host checks mandatory seeds and
  closure under the host's edges before using the proposal. Invalid
  proposals retain the batch. Neither the strategy nor the compiler can
  infer suspended-frame, embedder or FFI roots from heap rows alone.
- After callbacks, the collector must rebuild liveness before any physical
  reclamation. This is not a second invocation of user destructors.
- In `reclaim_batch`, the Coil release-edge hook selects outgoing owners;
  duplicate edges are distinct owners. The host updates counts, clears
  weak handles and bookkeeping, and destroys payloads before recycling
  slots. The Coil slab can return storage without understanding the host
  payload. The optimized last-owner path already handles eligible young
  strings and known-layout plain objects in Coil.
- `dealloc_gc` dispatches over actual Rust payload representations
  including resources with Rust destructor obligations. A raw free or
  general-purpose allocator callback cannot replace that dispatch.

## Proposed next implementation slices

1. **Keep the host authoritative at the boundary.** Introduce a private
   reclamation batch type with explicit Counting and tracing variants,
   constructed only by the matching collector, and consume it before
   any callback-capable operation. Counted-edge updates and physical
   destruction must not accept user-supplied addresses, generations,
   object kinds or counts. Keep MarkSweep's non-owning traced edges
   separate from Counting's dead-set membership test.
2. **Generate release operations for an explicitly supported layout.**
   Start with compiler-owned plain class and enum layouts beyond the
   current small-layout fast path. Use the same layout metadata as live
   scanning; unsupported kinds must stay on the existing path. Release
   exactly once per owned field, with an explicit worklist for deep
   object graphs. Do not let a user-provided strategy consume raw host
   destructor tokens. Measure AOT instruction count, runtime and RSS
   with matched work before widening the fast path.
3. **Specify ownership transitions and barriers before new policy.**
   For ownership differing from Counting, define moves, copies, stores
   and overwrites at MIR level, including exceptional exits, frames,
   FFI and cross-heap handoff. Require both the compiler verifier and
   runtime entry paths to enforce the same contract. Do not treat
   complete root snapshots as a substitute for these transitions.
4. **Replace host payloads by family.** Only after a payload family
   is represented by Coil-owned storage with defined release semantics
   can its Rust destruction path go away. Preserve weak/intern
   bookkeeping, slot provenance, and remote-free rules. Keep an
   explicitly documented host bridge for resource families that
   cannot move yet.

The Counting regression `tests/memory/rc_reclaim_handoff.coil` exercises
a root as the only strong path into a ring, weak observation before and
after removing that root, duplicate references exiting the ring, and
reclamation both with and without a separate live owner of the target.
It is intentionally not an immediate-reclamation guarantee for Arena
or conservative MarkSweep.

## First ABI-sized slice: wider plain releases

Reuse `coil_rc_last` / `coil_rc_tree` first; this avoids introducing another
call on every released object. Add an engine-shared, immutable release-plan
table indexed by the existing class/type ID, with a plan ID of zero meaning
“host fallback.” Each nonzero plan describes only a validated storage
representation: the actual initialized field count and packed known pointer
and scalar lane kinds. Publish it beside the current plain-class table and
reject unknown lane kinds or representation mismatches. Begin with a single
new supported layout, not arbitrary Rust payloads.

- In `compiler/src/prelude/mem_rc.coil`, extract the duplicated trusted
  eligibility checks shared by `last` and `tree`; consult the new plan only
  outside the inline fast path. Visit owned pointer lanes via the existing
  worklist. Preserve weak, shared, interned, pinned, finalized and
  cross-heap exclusions.
- In `machine/src/memory/heap.rs`, publish the table from the same
  registration data that establishes the actual instance slot layout.
  For an out-of-line representation, distinguish destruction of the
  backing allocation from recycling the fixed-size object slot. Initially
  return backing storage through an existing trusted byte-release path
  only where authoritative allocator provenance is available, otherwise
  retain the host path.
- If the compiled hook reads new table or payload fields, append layout
  entries under `common/src/memory.rs` and bump the archive minor;
  preserve existing indices and old archives' fallback. Exercise JIT,
  packaged AOT, cached images and interpreted MIR before defaulting to it.
  The current small-inline layout bypasses payload destructors only when
  that is equivalent to the host path; applying the same shortcut to a
  wide store could otherwise leak its backing allocation.

This slice is deliberately not implemented by changing a width or bit
mask: the existing table uses packed kinds and an inline-store precondition,
and `Gc::recycle` owns the backing payload's destructor. Resource kinds and
independent ownership strategies are separate follow-ups.

## Implemented boundary on the staging branch

Counting's native last-owner hook now accepts a second instance layout.
Five through eight fields fit in a nursery slot with its own tail.
The nonzero plan stores the exact width in the high half and two bits
per field in the low half. It comes from the registered class or record
row, with no unknown or tagged lanes. Finalizer and identity registration
invalidate plans. The old inline table retains zero for wide rows.

The root is a synthetic edge through the same checks as a child. Besides
the young, unshared-across-heaps and no-weak header checks, a wide object
must have no shared, pinned or finalized flag, a spill of the expected
length, zero capacity and a pointer equal to its own tail. This is the
representation for which EnumPayload::drop has no external allocation
to release. The pointer is checked, never followed. Each pointer lane
hands back one owner, including duplicates. A child losing its last
owner transfers to the intrusive worklist or the runtime. Only after
those transfers does the current slot enter its wide free list. The
charge includes the entire tail even for five initialized fields.

Larger spills, unknown kinds, resources and unsupported representations
still use Rust. The interpreter retains its runtime release path.
This adds no strategy capability. See [ownership transitions](ownership-transitions.md)
for the separate explicit frame boundary and the remaining barriers.

## Owned enum buffers on the Counting worklist

After the host accepts a zero-count release, a private target-compiled
Coil function may schedule the destruction of a young five to eight word
enum with an owned buffer. Only width and packed kinds cross the boundary.
The low nibble runs first. One-based pointer lanes return owners in field
order, F releases the owned buffer and E retires the empty slot. Rust must
validate the entire sequence against the typed payload before executing
any part. No callback or safepoint may intervene. Children reaching zero
stay on the ordinary worklist until both releases finish.

The typed buffer remains the sole allocator token. A positive capacity
distinguishes it from slot tails. Taking that token replaces the payload
with an empty inline value, so recycling cannot drop the buffer again.
Finalizable, weak-target and nonlocal parents, ambiguous layouts and
unsupported edges keep the existing release path. This private bootstrap
function needs no image or MIR schema changes.

The wasm32 bootstrap links the same private planner for interpreted and
compiled WASI programs. Its context is an unused 32-bit pointer. Width,
packed kinds and the result are 64-bit integers. Eight pointer lanes and
both terminal operations need 40 bits, so the plan never passes through
a pointer-sized integer. The host reads the target's typed payload and
applies the same validation and fallback as on native targets. The
planner has no entry in the program strategy table.

## Independently allocated nominal instance buffers

Counting uses the same Coil schedule for a complete class row of 9–13
words with pointer fields and otherwise only scalar or byte fields. The
host validates the entire plan when installing class kinds. Each field
uses a one-based number through D. Thirteen such operations and F and E
fit in 60 bits. The existing eight-byte host cache entry holds either a
scalar prefix length or a plan with the exact width in its high nibble.
The first field operation also identifies the scalar
prefix. No plan is serialized.

Rows with up to six pointers may name distinct children. For seven to
thirteen pointers the host verifies one or two non-null local identities,
ignoring niche bits. A bit per scheduled edge records the second identity.
Both multiplicities must fit the live counts before any decrement. Each
edge still executes separately in Coil schedule order. A third identity
or null keeps the dynamic walk. Run `bash scripts/check_dense_pair.sh
<standard-library-source-root>` to count alternating rows at last-owner
release and fail on a missing or dynamic route. This probe covers only
the test fixture's alternating rows.

Wider layouts
need more field opcodes. Tagged or incomplete rows need a concrete active
layout before a static plan can identify every owned edge.

After the ordinary last-owner decision the host rechecks the current
identity and destructor registrations, the exact width, positive owned
capacity and local slot state. Inline and trailing storage stay on their
existing paths. Before decrementing anything it verifies live local
children, including multiplicity for repeated addresses, and reserves
worklist space. It decrements in field order and leaves zero-count
children on the same stack for normal cleanup. The typed buffer returns
its full capacity to its original allocator before slot recycling.
Records, finalizable parents and unsupported edges keep the dynamic walk.
The cache is rebuilt from program metadata when loading older archives.

## Repeated owners in a vector being destroyed

After Counting accepts the parent through `release_action`, a local
pointer-word vector can contain adjacent copies of a child. The host
looks for a run at the first or second word. Without one it uses the
ordinary walk. It scans each run in order, comparing the full word
including niche bits, and checks local slots, counts and sharing flags.
One singleton can separate runs. A longer gap returns the remaining
suffix to the ordinary walk. No scratch buffer is needed.

The private Coil `vector_release` planner receives only the child count
and the current run length. If another owner remains it batches that
run. Otherwise it leaves the last edge to the ordinary release loop.
Before examining the next run the runtime completes every decrement in
this one. A later occurrence of the same child gets a fresh count check.

The host accepts a prefix only when it fits the buffer and leaves a
positive count. No callback or safepoint separates validation from the
count update. The remaining suffix follows the same order, last-owner
hooks, finalizer queue and weak handling as before. The parent keeps its
buffer until normal typed destruction returns it to its allocator.
Shared, traced or cross-heap edges, uncertain layouts and other
representations retain the original element walk. No program strategy
entry or archive field is added.

## Map key retention during compaction

The standard library's `HashMap.remove` decides when to compact. A
tombstone changes the index only. Until there are more than eight dead
slots and more dead than live slots, both backing vectors retain their
entries. Coil copies live slots in insertion order, replaces both vectors,
then asks the host to renumber the numeric index. Other owners can keep
an old vector and its entries live after replacement.

For a checked pointer field holding a live local vector, the helper
validates both backings and the instance before asking the existing
tagged transfer table for acquire, carry and retire actions. It reserves
pending retirement space before acquiring. Unproven owners, initial
stores and non-vector fields retain their existing handling.

Inline counted field stores have a different proof. The compiler knows
whether the frame supplies the very register being stored. The machine
build folds `field_transfer.coil` for borrowed, directly owned and
independently owned values. Native and Wasm emit the resulting operations
while keeping their own pointer checks, count primitives and frame alias
handling. The schedule is consumed at code generation and adds no archive
fields.

Run `scripts/check_map_retention.sh <standard-library-source-root>` for
native, MIR and both WASI modes. Use `PROFILE=release` to exercise native
inline emission. The opt-in probe counts the four held and four scalar
tagged lanes plus both field replacements between the tenth removal and
renumbering. These counts describe only that interval in the fixture.

## New map slots and value replacement

For a one-word `map_put`, the table probe determines whether a slot
exists. A hit on `or_insert` performs no store. Inserting a missing key
appends two slots, one in each backing vector. Reusing a tombstone only
reuses a numeric index cell. The old slots still own their entries.
Replacing a hit leaves the original key in place.

The build folds `map_transfer.coil` for each combination of key and
value ownership kinds and append versus replacement. The host reads the
installed element kinds after making the vectors unique. Inline native
and Wasm stores specialize the same table using the compiler's word and
key modes. A generic word still needs host object lookup. The helper's
existing word transfer handles a certified same-owner carry. The backends
retain their count primitives and the host retains validation, allocation,
synchronization and table mutation.

`scripts/check_map_put.sh` checks four writes in a preallocated map with
string keys and object values. The expected sequence is an append, a
replacement, a tombstone reused for an append, and another append.
`PROFILE=release` also requires inline native routes. Compiled WASI must
execute all four inline with no interpreted bodies. Multi-lane and custom
equality keys can take the standard library's independent vector pushes
and are outside this probe.

## Map insertion with custom equality

A custom equality operation runs in the standard library's probe loop.
Only a miss registers a new slot and pushes a key. A hit keeps the key
that compared equal and updates the value. No equality call runs inside
a transfer or gets repeated to decide ownership.

The same folded Coil schedule now handles counted word pushes and field
stores. A push has no retiring slot. Inline code can transfer the exact
frame owner, acquire a borrowed word, or discharge an independent frame
owner after acquiring. Native code keeps its runtime alias check for the
last case. The storage helper borrows the input and acquires a pointer
edge before the caller discharges its own owner. Generic lookups, packed
storage, allocation, tag checks and shared counts retain their existing
host contracts.

An ordinary instance field uses the same folded Coil transfer as a
committed vector word. The field kind comes from the class or its packed
slot metadata. Scalars have no edges. A live local owner can carry across
a change to its niche bit. Otherwise the helper acquires the new edge
before retiring the old one through the existing pending queue. It
borrows the incoming word and never consumes a frame owner. The dedicated
map compaction transfer and tag-dependent multi-slot walk remain separate.

For a generic append, the helper checks storage after the write. A
packed byte has no child. A write can widen that storage to words, so
the helper resolves an untyped word through the live slot lookup before
using the folded tagged transfer with no outgoing edge. Each borrowed
alias adds an edge. No frame owner moves. The route tests check the
decimal digits and spaces emitted by formatting separately from map
owners. Native code can write packed bytes inline when capacity permits.

Run `PROFILE=release scripts/check_custom_key.sh <standard-library-source-root>`.
The first fixture isolates the two key appends with scalar values. The
second records the same keys followed by boxed value operations. The
trace uses K for an appended key, B for a boxed append and S for a boxed
replacement. The two-word MIR value in this fixture uses one-word
backing. Its boxing operations are observed separately and are outside
the key policy count. An element wider than two words still needs Wasm
lowering before a compiled wide-lane claim is possible.

## Value ownership after custom equality

Run `scripts/check_map_values.sh <standard-library-source-root>`. Each
map has two colliding keys. After inserting both, an equal key replaces
the first value with itself, then with a scalar variant. A saved alias
replaces the second value. The first key retains its identity. The
comparison trace is 11112. The lifecycle test checks the displaced child
drops first and the aliased child drops once after the map dies.

* `map_alias` passes a payload and tag via LanePush and LaneStore. The
  generic backing stores one word per slot. Even a self-assignment can
  produce a different outer box. Heap allocation accounts for nested
  edges. The folded tagged transfer sees no old word on append, and
  considers only outer identity on replacement. A shared payload cannot
  justify carrying the outer edge.
* `map_both` stores an existing one-word box containing two references
  to the same child. The indexed inline store uses the occupied frame
  schedule. A frame transfer still retires the slot's previous edge.
  The borrowing helper can carry the old edge when local identity is
  proven. With two different boxes it acquires before retiring.
* The trace records each push (P), box construction path (B or S) and
  value accounting (V). Inline (i) and helper (h) pushes show whether
  they acquire. For inline stores the bits are acquire, retire and
  discharge. For local (l) and committed (c) stores the low two bits
  show acquire and retire. Local zero in the alias case means carry.
  These counts cover the specified slot operations only.

The compiled WASI check requires zero interpreted bodies. For
`map_both`, T records a compiled owning twin after the stack check.
All five inserts must enter the same twin. The fixture also checks the
displaced child's drop while the duplicate references are still live
and the last child's drop after leaving the map's scope. `map_direct`
checks the boxed vector actions independently.

For compiled WASI packages, a direct single-result owning twin with a
matching source ABI can take its own label plus one as a private MIR
entry ID. The code table, park records, stack fallback and unwind pad
use that ID. Source locations still use the borrowed function's ID.
The two functions may have different cleanup homes. Giving the twin
the borrowed ID would dispatch to the wrong parameter ownership and
potentially the wrong cleanup pad. This rule does not assign entries
to layout-changing `$words` wrappers, including the test harness.

## Three-word vector append

A WASI package can compile `LanePush` of two heap references followed
by an integer. Its flat mask is 3 and both nesting words are zero. The
emitter checks the MIR types and runner export signature. It checks
the shadow stack alignment and linear memory extent before reserving
48 bytes. The first three words hold the element, the next three hold
the shape from `wide_lane_k`. The synchronous helper returns the array
word. The emitter restores the stack before checking for a bail. Heap
validation, allocation and counting stay in the existing host helper.

Run `scripts/check_three_word_push.sh <standard-library-source-root>`.
A compiled marker must precede each observed append. Two lanes naming
one child add two owners to that child. Two distinct children gain one
each. The test observes their finalizers and checks that an explicit
panic after both appends runs the armed cleanup exactly once.

### Three-word indexed read

The same flat shape can use the runner's typed
`coil_native_lane_index_wide` export. The caller reserves 32 bytes on
the 16-byte-aligned shadow stack after checking alignment, subtraction
and the last byte against linear memory. The first 24 bytes initially
hold the three masks (3, 0, 0). The helper validates the index and
backing and writes three borrowed words. On success the caller copies
them to MIR destinations before releasing scratch. On failure it
releases scratch before unwinding without reading any result. Only
explicit MIR operations acquire owners for the borrowed references.

Run `scripts/check_three_word_index.sh <standard-library-source-root>`.
The compiled fixture requires zero interpreted bodies and a compiled
marker for each read. The helper observes unchanged owner counts
for duplicate and distinct children. Reading at length or at −1 must
run the deferred cleanup and report the bounds error at the read.

### Three-word indexed replacement

The store uses the same checked 48-byte scratch as append and passes
the index separately to `coil_native_lane_store_wide`. The scratch
contains borrowed inputs. It is released before the caller checks
the status and unwinds. The existing helper checks the index before
changing the slot. Its local Counting plan reserves retirement space,
acquires all changed incoming edges, publishes the three words together
and retires the displaced edges in lane order. Equal lanes carry their
owners. Two lanes naming the same child still represent two edges.
The helper retains its existing paths for boxed backings and owners
outside the local plan.

Run `scripts/check_three_word_store.sh <standard-library-source-root>`.
The fixture follows a single slot through a scalar change, one changed
edge, a swap, a repeated owner and a new duplicate pair. It checks
the published values, the first child's lifetime, the final drop total
and the transfer counts without assuming order among independent drops.
At length and −1 the final store must unwind once without publishing.
The Rust helper test also checks the old slot, both owner counts and
pending queue after those errors.

Other masks, nested elements, larger elements,
standalone modules and runners without the export retain the interpreter
path for these wide operations. A wide result still requires separate
call and return lowering.
