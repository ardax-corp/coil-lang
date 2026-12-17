# Tagged element ownership

Native, MIR and WASI two-word `LaneStore` use `coil_native_lane_store`.
This is the first common point with the destination's current representation,
both payloads and the site's tag mask. An earlier frame decision could miss
a change to boxed storage. The helper borrows the incoming value and never
consumes a frame owner.

## Counting contract

Rust checks the index, two-word shape and agreement between the site's
nonzero tag mask and the array. Only the low word of a pointer-bearing
tag can own an object. A scalar tag skips lookup even if the low bits
match a pointer. A null payload has no owner. The array and any owners
must be live local slab objects, untraced, outside cross-heap publication
and below saturation.

The machine build binds three bits in `tagged_transfer.coil`. OLD and NEW
indicate resolved owners and SAME compares normalized identities. Coil
chooses whether to carry an owner or acquire and retire separately. The
compiler folds all eight rows. The build checks that a carry requires
equal identity, acquisitions plus carries equal NEW and retirements plus
carries equal OLD. The executable reads one byte per transition, with
no runtime hook, new MIR opcode or archive field.

| Previous owner | Incoming owner | Before write | After write |
| --- | --- | --- | --- |
| None | None | — | — |
| None | B | Acquire B | — |
| A | None | — | Retire A |
| A | B distinct from A | Acquire B | Retire A |
| A | A, even with another tag | Carry A | — |

Reserve space for a pending last release before acquisition. Publish both
words without a poll or callback, then use the ordinary pending queue for
retirement. This preserves the runtime release point for finalizers.
A failed write rolls back acquisition. A rejected plan uses the original
snapshot protocol before any mutation. A bad index still traps.

## Other ownership boundaries

Frame ownership remains in MIR insertion (`compiler/src/mir/rc_insert.rs`).
Ordinary parameters borrow. An owned result that dies on return moves,
and other returned roots acquire first. Tail twins, cleanup pads, unwind
homes and suspended frames keep their existing contracts.

Shared and adopted results in `machine/src/thread.rs` keep their handoff
owner through `Heap::rc_owe` until the next runtime decrement. This store
never settles that debt. Cross-heap objects keep atomic counts and
last-owner routing to the owning heap. Foreign handles keep their existing
resource lifetime rules. Boxed stores, pushes, bulk writes and wider tuples
have separate contracts.
