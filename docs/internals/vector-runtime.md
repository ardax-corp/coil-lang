# Coil vector storage

The vector core lives in [vector.coil](../../machine/src/memory/vector.coil).
The machine build compiles the same source with the bootstrap compiler for
native and Wasm targets. The native object is a separate archive member.
A C program can use the core with a byte provider and no Rust library.
The normal Coil executable still uses the machine for managed objects,
program roots, allocation strategy selection and the host ABI.

## Storage and failure

The descriptor contains a data address, initialized length and capacity.
The fields are target-sized in memory. The bootstrap call passes them as
three 64-bit words, including on wasm32. Counts use physical units. A
three-word product at logical index 2 starts at word 6. Removing it moves
the suffix starting at word 9 down to word 6 and subtracts three words
from the initialized count.

[vector.rs](../../machine/src/memory/vector.rs) supplies typed borrows and
the provider for this heap. The provider implements allocation, resize,
release and overlap-safe copy. Native code lowers moves to memmove.
[Heap buffers](memory.md#heap-buffers) describes the allocator prefix
that keeps the original pool alive after a driver exits. The caller
must hold exclusive access through an edit. A source, output or scratch
span must be disjoint from the backing allocation and valid for the call.

`vector_edit` receives the header and a seven-word request. In order the
request gives the log2 slot width, operation, starting offset, number of
slots removed, number added, external address and maximum slot count.
A zero result rejects the operation. Growth checks the required extent
before shifting it to bytes. A failed resize preserves the old allocation
and all three descriptor fields. Edits publish the initialized length
after moving the suffix and writing the incoming slots. A rotation uses
scratch for one complete group. A fill copies the initialized prefix
repeatedly. Map compaction provides a live word per slot.

`vector_convert` copies between word and packed storage. Byte narrowing
accepts 0 through 255. Single-precision narrowing requires an exact
round trip, including the sign of zero. Partial output from a failed
conversion stays outside the initialized prefix. The original word
array remains live until a successful conversion replaces it.

## Runtime boundary

Fixed arrays and vectors share `ObjArray`. The heap wrapper carries the
storage tag, stride, element kind, pointer mask, reference hint and byte
accounting. The descriptor has explicit offsets. Owned strings still use
their own RawBuf layout probe. Native and compiled Wasm retain direct
in-capacity pushes, indexed accesses and borrowed views. Changes to
storage must preserve the layout fingerprint and refresh views across
relocation.

The archive host IDs remain stable. New MIR lowers `pop` and `remove`
to a checked choice of element, a typed read and a one-element drain.
The compiler builds the caller's Option before the drain releases the
array's owner. A scalar pair needs no enum allocation. A pointer may
use a niche, and a boxed payload keeps the element's word kind for
tracing. The old Option-returning host entries (115 and 117) in
`machine/src/vec_ops.rs` serve archived MIR. Other host calls bridge
heap handles, allocation accounting and errors to the linked core.
`vector_method` handles signed method arguments before narrowing to the
target width. Insertion permits the end index and removal there yields
None. A range extension on the same object falls back to the scalar loop.
The shared stamp operation also handles tuples, enums, closures and
instances. Its non-array cases remain object services.

A move within a buffer transfers existing owners. A copy adds owners.
A removed element is copied out before the suffix moves. The normal
host call boundary keeps operands rooted and reconciles managed edges.
`vector_edge` enumerates tagged and wide pointer slots for appended
elements, replacement, tracing and snapshots. A two-word element uses
the second word as a tag. Wider tuples use one mask bit per lane.
`vector_run` finds equal consecutive owners for copying and release.
`vector_release` in `counting/spill.coil` leaves the terminal decrement to
the heap's ordered cleanup. The generic collector still supplies object
validation, reference counts, barriers, tracing and finalizers.

## Independent link check

On Linux x86-64, build the toolkit and select the archive from that build.

```sh
cargo build -p coil -p coil-test -p coil-dissect
archive=$(ls -t target/debug/build/machine/*/out/libcoil_bootstrap.a | head -1)
scripts/check_vector_bootstrap.sh "$archive"
```

The [driver](../../scripts/vector_bootstrap_probe.c) supplies a C byte
provider and a small owner-count fixture. It links without runtime stubs.
It checks overlap in both directions, overflow, declined resize, whole
groups, forced relocation, tagged and wide edges, repeated owners, packed conversions and method
bounds. It does not exercise the machine's collector. For integration,
run `tests/memory/vector_edits.coil`, `collection_backing.coil`,
`vector_release.coil`, `mixed_vector_release.coil`, the lane tests,
`tests/collections/vec_api_edges.coil`, `vec_insert_remove_words.coil`,
`float32_vec.coil`, `key_index.coil` and `map_table.coil` on both engines.
