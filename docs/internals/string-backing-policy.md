# String backing policy

This slice covers representation, growth after concatenation and compaction of
kept views, intern promotion and counted string disposal. It is independent of the format parser and scalar renderer.
The policy is private to the machine build. It changes neither the public
string API nor the MIR archive or host native IDs.

## Decisions and checks

- The build folds `machine/src/memory/string_classes.coil` into four rows
  covering inline, medium, large and wider-than-u32 lengths. The columns
  select copy, decode, slice, shared slice, join and shared join. The build
  checks the representation constraints before emitting the rows. The native
  short-slice and packed-byte decode emitters get their limit from this same
  policy through `StringAlloc.max`. They can construct inline strings without
  calling the machine. They therefore have no per-call host audit event.
- `StrData` stores up to 30 UTF-8 bytes inline. An ordinary longer copy is
  owned. Packed decode checks UTF-8 before the policy selects a representation.
  A dead input's medium byte array can pass directly to `OwnedText`. On an
  error the caller gets the original array back. At 4096 bytes the plan
  selects a shared copy. A long, valid slice of a shared value keeps its
  buffer with an offset and zero charge. A long slice of owned text starts
  a new shared buffer.
- Owned and shared text both use the byte vector's storage. Shared text
  reserves the existing atomic header at the front, then freezes the vector
  with its actual capacity. Only the last owner reconstructs the allocation
  for release. Readers only see validated UTF-8 in their immutable range.
- A shared join asks the host to claim the tail using a checked atomic
  compare-and-exchange. A successful claim charges just the appended bytes.
  If the tail moved or space ran out, the machine consults the join row
  again. `string_growth` in `string_storage.coil` selects doubled capacity
  or owned storage if the charge cannot fit. The host checks capacity,
  header size and layout before allocating. No existing prefix is rewritten.
- `string_keep` passes uncharged view length, capacity and permission to
  replace to `string_retention`. Coil keeps a view at exactly one eighth
  of capacity. Below it, an exclusive RC owner can be compacted in place.
  Other callers receive a compact copy. Host checks include cross-heap
  status, count and accounting. A denied exclusive action or invalid plan
  stops execution. There is no Rust substitute for these two planners.
- Both functions link into the private bootstrap object for native and
  wasm32. The MIR interpreter, JIT and packaged native programs use the
  machine implementation. The native fast paths can skip calls for
  non-view keeps and short values.

## Lifetime and remaining migration work

The object and its external bytes have independent lifetimes. Owned storage
uses `RawBuf<u8>`. Shared storage holds an atomic owner count and immutable
claimed prefixes. The last handle releases through `ByteAllocator` after
the release decrement and acquire fence. Each allocation prefix holds
the allocating pool or a global-allocation marker. The pool keeps code
and slab services alive after the creating driver exits. Taking packed bytes
preserves that prefix. The audit observes the prefix without changing
allocator dispatch. Owned events include adopted buffers, so do not
interpret them as malloc counts.

This is not a zero-fallback claim for all memory paths. Remaining surfaces
include the following.

- `promote_young` ages nursery objects in place. Generic generation,
  tracing, root handling and frozen arena lifetime remain separate.
- `compiler/src/mir/string_release.coil` computes an eight-row schedule for the
  counted string path. A live count selects no action. A terminal schedule
  clears weak targets, unlinks the interned key if its identity still
  matches and finally frees the slot. The build validates every row before
  linking. Already authorized disposal, including cycle cleanup, uses the
  terminal row without changing the collector's eligibility decision.
  The same schedule projects onto 16 direct-release cases with an
  additional inline bit. The host checks local nursery membership, kind
  and absence of weak handles before reading the tag. Young strings
  cannot be interned. Only a terminal-only plan for an inline last owner
  can return its slot directly. Zero leaves the word untouched for
  ordinary counted release, including shared backing drops. Constant
  row indices allow the compiler to fold the decision.
- For generated JIT and packaged native code, the compiler prepares the
  embedded `mem_rc::last` hook once. The same `DIRECT` expression selects
  the inline tag operand for a local, young, last owner with no links.
  A grant uses the executing machine’s layout tag. A deferral uses 256,
  outside the byte tag range, so inline words take `release_word`. The
  archived hook retains that decision. No new layout index is needed.
  The free gate, count check and header guard precede the tag load.
  Shared views still use the Coil atomic decrement. A final buffer owner
  restores the reference before entering ordinary release. The hook
  accounts for the slot and pushes it on the nursery free list only
  after acquiring permission to dispose of the payload.
- With no pool, the global marker selects the linked Coil system byte
  operations for ordinary buffers on targets with `coil_linked_system_bytes`.
  Over-aligned storage and other targets use the Rust global allocator.
  The marker and padded alignment select the same allocator for growth
  and release even if a driver or embedding provider binds later. Startup
  probes must not freeze provider registration.
  The layout of owned strings uses the existing checked byte-array probe.
  Its real, nonempty `RawBuf<u8>` has distinct pointer, length and capacity
  words. The array and string probes share only offsets, never a buffer or
  an allocator binding. Either may run first. The probe runs outside the
  initialization locks, so a concurrent cold start may repeat it. It can
  allocate globally before strategy binding. This remains a separate
  startup dependency, as do the word and float array layout probes.
- The owned variant is located with an empty vector. Shared offsets come
  from a real zero-length variant with a stack header. Its handle lives
  only inside `ManuallyDrop` and never enters the backing release path.
  These probes require no owned or shared string backing. AOT layout
  fingerprint checks and the strategy allocator prefix are unchanged.
- `compiler/src/mir/string_keep.rs` excludes generic T stores and host map
  key stores. Insertion and lookup of sliced strings in a real HashMap test
  byte semantics only. Key replacement, removal, resize and final table
  disposal need separate map coverage. No map or vector policy changes here.

## Audit

Build with `cargo build --release -p coil -p coil-rt --features machine/string-audit`.
Use the matching runtime library for packages. Build `coil-embed` with
the same feature for WASI. Run `machine/tests/strings/backing.coil` with
`--fold-calls off --no-build-cache` and the stdlib root. Capture stderr and
run `python3 machine/tests/strings/check_audit.py rc <log>` with the actual
mode in place of rc. Check successful exit and compare stdout against the
checkpoint. The script requires live decode, view, claim, growth and
retention events and rejects global string backing in every phase. The
`array-probe` event measures only the packed byte-array validation and
reports its allocator separately. It is not a general allocator counter.
Disable auditing for timings.

For the counted last owner, run `machine/tests/strings/last_owner.coil` in
RC mode. The weak upgrade prints `false` after the helper returns. The
audit must show one `str-policy release 2 13` between markers. The two
numbers encode the weak-only state and clear-then-retire plan. The
`string_release_keeps_live_owners_then_clears_weak_and_intern_entries`
machine test covers all eight states, including a live interned key and
the weak-plus-interned schedule. Native layout probe allocations before
the markers remain separate from runtime routes.

For RC logs, pass a third argument to `check_audit.py` for these fixtures.

- `batch` for `batch.coil` requires exactly 64 direct grants, completed
  nursery slot returns and caller acknowledgements in order by address.
- `weak` for `last_owner.coil` requires one completed weak cleanup.
- `mixed` for `mixed_batch.coil` requires one direct return and one weak
  cleanup. The caller must still print the kept string and shared prefix.

The checker rejects unknown routes, including the old `inline-release`
shortcut, and compares ordinary terminal plan counts with completed frees.
It assumes a single worker. Startup layout probes, including global
backings, are counted separately. Neither generated native inline sites
nor allocations outside these markers are covered by the route totals.

Run `machine/tests/strings/native_last.coil` on the JIT and packaged
runtime with call folding off. Expect `held5218`, `false` and `5218`
on separate lines. Its helper combines a short UTF-8 string, a growing
shared prefix and a second view. A weak reference must be cleared when the
observed string dies. Machine-only counters cannot establish execution
of the generated hook. For a route comparison, count eligible inline
tags after the header guard, inline grants, non-final shared releases
and completed nursery pushes separately. Compare against eligible inline
owners received by the typed runtime helper. Disabling only the compiler
projection should redirect all eligible inline owners to the helper
with identical output and unchanged shared-view counts.

## Interning and program constants

The build folds `machine/src/memory/string_intern.coil` over hit status,
candidate kind, youth and exposure, plus counting, tracing and publication
mode. It checks the two decisions are independent before projecting the
128 combinations into 16 promotion rows and eight cache rows. The host computes the content hash,
looks up the live identity, checks slot provenance and executes the grant.

- A hit reuses the existing atom. A miss for host arguments or a borrowed
  literal creates an old local atom. Owned host text moves into the normal
  string constructor. Borrowed text is copied only on a miss.
- `intern_ref` can mark an old local object in place, preserving its owned
  buffer or shared view. A young, exposed or foreign candidate supplies
  only its text. The local copy has independent storage. Concatenation
  preserves the original prefix. Ordinary map lookup compares content and
  does not require promotion.
- On a literal cache miss, Coil selects a local atom, a pinned local
  atom under counting or tracing, or a process-wide frozen atom if peers
  can name this heap's objects. Only local misses charge the local heap.
  No-free leaves a local header alone. Ordinary interned arguments remain
  eligible for identity-checked unlink on counted final release.

Run `machine/tests/strings/intern.coil` with call folding off, one worker
and two identical arguments such as `é界-abcdefghijklmnopqrstuvwxyz-0123456789`.
Expect the argument with a trailing check mark and then the unchanged
argument. In a string-audit build, run
`python3 machine/tests/strings/check_intern.py rc stderr.log` with the
appropriate memory mode. The checker expects six owned requests, a local
literal, all seven matching grants and completions, a cache decision and
two interned frees in RC only. The managed-candidate tests separately
check in-place identity and nonlocal copies.

## Frozen publication and validation boundaries

`publish_for_threads` establishes the sharing fact. The build rejects a
local cache grant for a published heap. The frozen writer serializes the
lookup, promotes the arena and sets the immortal count and shared bit
before publishing the word. Those invariants apply even to a cache miss
that finds an existing frozen atom. A cache hit returns the same word.

`Shared::new` freezes a graph separately. The host validates the incoming
word, preserves immediate and already frozen values, and converts the
remaining graph through the existing portable representation. String bytes
copied into the arena use the ordinary storage planner. The graph walk
marks the objects immortal and shared under the writer lock. This cache
change does not migrate the general graph traversal or thread transport.

Run `machine/tests/strings/frozen.coil` with call folding off. The first
line adds a check mark to the second line's unchanged string. For a
runtime-only audit trace, compile the archive separately or run a packaged
binary. Run `python3 machine/tests/strings/check_cache.py rc frozen stderr.log`
with the appropriate mode. The fixture joins its worker before loading
the last literal. Both misses must reach publication. Use `intern` for
the local control with the two repeated arguments described above.

The startup `array-probe` event identifies a real byte array used to
validate the tag, field displacement and pointer, length and capacity
offsets. The same checked word layout informs owned string reads. The
probe can precede pool binding. It stores only offsets and tags. The
allocator prefix determines the matching deallocation. Compile-time
isolate inputs may also precede pool binding. Count compiler-process
string allocations separately from the program and from layout validation.
