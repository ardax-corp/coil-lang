# Moving `Vec<T>` into Coil

Proposal based on [#3492](https://github.com/ardax-corp/coil-lang/pull/3492).
Keep the existing syntax, value semantics and optimized access to elements.
Move the implementation into a private Coil module compiled with the program
and available to the bootstrap runtime. The first deliverable should be a
vector core that can run in a small executable linked without the Rust
runtime. A normal Coil program still needs services for other language
features. Prove these two properties separately.

## What the merge gives us

* [Heap buffers](memory.md#heap-buffers) already carry the allocator owner
  through resize and free. In `machine/src/memory/rawbuf.rs`, `RawBuf<T>`
  is still `allocator_api2::vec::Vec<T, ByteAllocator>`. Rust manages its
  initialized prefix, capacity and destruction. The linked system allocator
  is target dependent. A bound pool can retain Rust state across driver exit.
* `machine/src/memory/counting/spill.coil` already chooses growth targets
  (`vector_capacity`) and how many repeated edges can retire together
  (`vector_release`). Rust checks the result, reserves storage and performs
  the final release. Reuse these rules.
* The compiler gives fixed arrays and vectors the same `ObjArray` in
  `machine/src/memory/heap.rs`. Its four storage forms are words, bytes,
  float32 singles and groups of words (lanes). The stdlib's
  `collections::vec` methods already compose these primitives. Implementing
  a wrapper there would still call the same primitives, including during
  compiler-generated copies and literal construction.

## Standalone link experiment

On Linux x86-64, a C driver linked against the rebuilt debug
`libcoil_bootstrap.a` failed even with `-Wl,--gc-sections`. The archive
includes one object. Its slab and cleanup functions require
`coil_bootstrap_primitive` and `coil_cleanup_host`. With aborting definitions
for those two symbols, the driver ran without Rust. It asked
`coil_bootstrap_rc_vector_capacity` for space for one byte, allocated eight
bytes, wrote eight distinct values, requested space for nine bytes, resized
to 16, verified the original eight bytes and freed the block. Neither trap
ran. This tests the growth planner and unbound system bytes only.

To reproduce, set `archive` to the desired build's `libcoil_bootstrap.a`
under `target/debug/build`. Run from the repository root. Omit
`-DTRAP_UNRELATED_HOOKS` to check for a clean link.

```sh
cc -std=c11 -Wall -Wextra -Werror -Wl,--gc-sections -DTRAP_UNRELATED_HOOKS \
  scripts/vector_bootstrap_probe.c "$archive" -o /tmp/vector-probe
/tmp/vector-probe && nm -u /tmp/vector-probe
```

The build explains the link failure. In `machine/build.rs`, the native
branch emits hooks, private plans, system bytes and lifetime code into one
module before `bootstrap_native::finish`. Emit the vector core and its
standalone dependencies in separate archive members so the same test can
link without either trap. Keep a second integration test for bound pools,
where bypassing the original allocator would be incorrect.

## Proposed boundary

Define an explicit target-sized data pointer, initialized count and capacity.
Keep counts in physical units initially, as the inline code does today.
A three-word product at logical index 2 starts at word 6. Removing it moves
the suffix starting at word 9 down to word 6, then subtracts three words
from the initialized count. The tuple is one logical owner transfer.
Keep storage tag, stride, element kind, pointer masks and heap accounting
alongside this descriptor. Preserve the 64-byte limit for the full 64-bit
GC object and the allocator owner before the payload.

Use restricted Coil code with integer arguments and raw memory operations.
It must be possible to construct the first vector without allocating another
managed vector, formatting a panic or invoking a user callback. Give the
core generic byte allocation, resize, free and overlap-safe move operations.
Keep raw access private to the bootstrap build. The current native byte
provider has a per-entry import allowlist (`machine/bootstrap_bytes.rs`).
The Wasm bootstrap emitter has its own restricted instruction set. Both need
an explicit path for moves and descriptor access.

For managed elements, pass layout facts and use the same generic object
services as other containers for allocation, roots, barriers and edge
transfer. Coil decides which edges move, disappear or are duplicated.
A move within the same vector changes no counts. A copy adds owners.
A pop transfers ownership to the result. A clear releases the live prefix
once. Keep removed values rooted across safepoints and publish a consistent
length before running finalizers. Preserve copy-on-write detachment where
required and refresh borrowed views after a possible relocation.

## Order of work

1. **Prove the storage core independently.** Start with byte and word
   reserve, push, drain, rotate and free on Linux x86-64. Build a private
   object with the bootstrap compiler. Link it to a tiny test driver with
   only platform allocation and memory primitives. Inspect undefined symbols
   and run the executable without `machine`, `coil-rt` or Rust allocation
   helpers. Exercise zero capacity, overlapping shifts, overflow and injected
   resize failure. On failure the original pointer, contents, length,
   capacity and owner must remain valid. Compare with the existing growth
   tests in `heap.rs`. This step can run alongside the existing runtime.
2. **Replace array storage.** Switch only `ArrayData` to the descriptor.
   Keep strings, map cells and enum spills on their existing buffers.
   Split the layout probes first. In `heap.rs`, `string_slots()` passes
   `byte_array_layout().words` to `strbuf::view_layout` because both use
   the same Rust buffer today. Probe owned text separately before changing
   the array fields. Transfer buffers at a single ownership boundary, with
   one eventual free.
   Cover single-precision round trips, packed values that must widen to words,
   whole-lane moves, fixed-array copies and heap byte deltas. Update
   `array_slots()`, the layout fingerprint, native and Wasm access together.
   Preserve the in-capacity push and indexed access fast paths.
3. **Move managed operations and method bodies.** Port construction,
   stamping of arrays, indexing, stores, range extension, fill and release
   with the ownership rules above. Include map fast paths, shared generic
   bodies and tracing. Lower public methods to typed Coil bodies so the
   compiler constructs the right Option representation. Preserve empty pop
   and invalid remove as None, the existing insert panic, and scalar fallback
   on an aliased range extension. Retire duplicated insert/remove loops in
   `compiler/src/mir/native_expand.rs` once parity holds.
4. **Remove remaining vector dispatch.** Audit `compiler/src/codegen/compiler.rs`,
   `compiler/src/mir/from_hir.rs`, `machine/src/vec_ops.rs` and
   `machine/src/native.rs`. Route the interpreter's `ArrayPush` and lane
   helpers, native slow paths and compiled Wasm through the same Coil core.
   Keep host IDs 111–118, 174–175, 212–213 and 215 reserved in
   `common/src/host.rs`. ID 215 also stamps enums, closures and instances.
   Preserve those uses. Handle old archives through adapters or an explicit
   version transition under the [archive rules](archive-history.md).
5. **Verify independence on every supported target.** A standalone scalar
   test proves the core only. Add a managed-element driver with a non-Rust
   implementation of the generic object services. Exercise repeated owners,
   tagged lanes, last-owner cleanup and relocation. In integrated builds,
   disable the legacy vector entry points and run MIR, JIT, packaged AOT
   and Wasm, including bootstrap and archive paths. A target that falls back
   to Rust vector operations remains unfinished.

## Verification

Start with `tests/collections/vec_api_edges.coil`, `vec_insert_out_of_range`,
`vec_pop_two_words`, `vec_pop_boxed_option`, `float32_vec`, `byte_scan_vec`
and `vec_view_after_drop`. In `tests/memory`, use `collection_backing`,
`for_mut_shared_vector`, `vector_release` and `mixed_vector_release`.
Keep the allocator tests for declined growth and cross-thread resize after
driver exit. Run the extended memory strategy and reference count checks in
CI. Compare release builds of `examples/perf/cow_walk_grow_vec.coil`,
`cow_walk_write_vec.coil` and `mixed_vector_release.coil` with call folding
disabled. Check a small in-capacity push loop separately from forced growth.
