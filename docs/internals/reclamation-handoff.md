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
