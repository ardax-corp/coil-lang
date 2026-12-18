# Transferring owners at calls, returns and joins

At MIR count insertion a caller knows which words an owning callee
will release. A returning frame knows which words its caller expects
to own. Each counted phi at a join also needs one owner on each
incoming edge. The source root, last use and other words on the same
edge are all known before either backend lowers count instructions.

## Contract

The compiler folds `frame_transfer.coil` and `frame_binding.coil` from
`compiler/src/mir` once per compiler process on first use. This happens while
building a Coil program. It also runs in the machine bootstrap compilation. The
eight transfer rows describe the following facts about a required owner.

- OWNED means the source resolves to an owned MIR root. Borrowed and
  unresolved words have no transferable root.
- LAST means the root dies at this boundary. Direct calls can also
  remove trailing frees and clears when those are the only uses left.
- TAKEN means another word on this edge already moved the same root.
  Identity here follows MIR aliases, never a runtime address comparison.

Coil selects carry or acquire. The compiler rejects any other result or
a carry without an available dying owner. A carry records one root in
the edge's move set. An acquisition emits the existing `RcInc` on the
actual word. Repeated occurrences acquire after the first move. The
probe that selects a direct owning twin consults the same policy without
committing a move. The call commits transfers in argument order.

The compiler-generated `string_keep` call also consumes exactly one
owner. Its word moves if available under the transfer policy, otherwise
it acquires. A move still clears the unwind home before the call. The
host either keeps the word or releases it while producing a compact
copy. Both paths return an owned result.

## Match bindings

A `JumpIfMatch` defines its payload words only on the taken edge.
For each counted root the binding table combines three bits. BORROWED
means a borrowed, immutable container already protects the word. LIVE
means the successor uses it directly. PHI means an incoming phi operand
names the word. Coil requests one owner for a nonborrowed binding needed
by either use, including when both apply. The fold checks that used
bindings have exactly one source of protection and unused ones acquire
nothing.

An acquisition precedes the phi transfers and the scrutinee release.
It also initializes the binding's unwind home when present. A phi can
then move that owner once if the source is no longer needed. If the
binding is borrowed, an owning phi takes a separate count. Untaken
edges never acquire bindings. A fallthrough `MatchPayload` defined as
an ordinary instruction follows the existing load rules.

## Control-flow joins

Rust computes which roots remain live in a successor, excluding its phi
definitions. On this edge LAST means the source root is absent from that
set. Each edge starts with an empty move set, including loop backedges.
Two mutually exclusive paths can each move the same owner. Two phis
fed by that owner on one path can move it only once. If the successor
also uses the source independently, both phis acquire.

Carrying an owner clears its old unwind home when present.
The destination still uses the ordinary phi home setup. Missing
homes need no clear. The pass still skips scalar inputs, retains ambiguous
words conservatively and retires other dying roots after the transfers.
It places this work on the selected edge, splitting critical edges as
before.

## Compatibility

The existing analysis supplies root identity, liveness, operand kinds,
parameter masks and the complete argument list check. Ordinary borrowed
callees retain their existing contract. An owning twin receives the
counts its entry already expects. On a direct move, the caller still
strips obsolete frees and clears its unwind home before the call. On a
tail call the callee publishes the result directly. The forwarding
return emits no second transfer.

A normal return processes the low, high and remaining words in order.
Known scalars pass through. A potentially managed unclassified word
keeps its conservative increment. End-of-frame retirement skips moved
roots. The caller still treats a call result as already owned and
releases discarded results. Defer homes, unwind pads, pair cancellation,
other host calls, suspended frames and foreign handoff debt retain
their previous rules. Rust still validates and mutates runtime counts.

Only the compiler uses this policy. Existing MIR operations, archive
fields and runtime entry points are unchanged. Previously compiled
archives retain their own insertion decisions.

## Remaining ownership boundaries

The remaining count sites in `mir/rc_insert.rs` have distinct contracts.

| Site | What Rust still supplies |
| --- | --- |
| Root definitions | SSA identity, scalar and opaque word facts, borrowed-load proofs and ABI ownership. A fresh counted definition acquires unless the producer already supplies its owner. |
| Call and frame entry | Callee masks, tail eligibility, parameter borrows and home placement. An unused owned parameter still retires on entry. |
| Copy-on-write | A temporary second count protects a borrowed or subsequently read source across a uniqueness check. |
| Static and defer-home stores | The destination owns its word. Load the displaced word before the write, count the new one and retire the old one. |
| Retirement | Last-use and successor liveness, release ordering, unwind cleanup, cancellation and reuse proofs. |

Changing suspended-frame handoff needs a contract covering yield,
resume and abandonment together. The resumer currently receives an
owner. Bulk and boxed publication need representation-specific overlap,
allocation and rollback rules. Cross-heap publication needs atomic
counts, handoff debt and routing of the final release to the owning
heap. None of these lifetimes can be inferred from the three local
transfer facts.
