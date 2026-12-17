# Transferring owners at calls, returns and joins

At MIR count insertion a caller knows which words an owning callee
will release. A returning frame knows which words its caller expects
to own. Each counted phi at a join also needs one owner on each
incoming edge. The source root, last use and other words on the same
edge are all known before either backend lowers count instructions.

## Contract

The compiler folds the embedded `compiler/src/mir/frame_transfer.coil`
once per compiler process on first use. This happens while building a
Coil program. It also runs in the machine bootstrap compilation. The
eight rows describe the following facts about a required owner.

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

## Control-flow joins

Rust computes which roots remain live in a successor, excluding its phi
definitions. On this edge LAST means the source root is absent from that
set. Each edge starts with an empty move set, including loop backedges.
Two mutually exclusive paths can each move the same owner. Two phis
fed by that owner on one path can move it only once. If the successor
also uses the source independently, both phis acquire.

A match payload bound on the taken edge keeps its existing acquisition
before the transfer. Carrying an owner clears its old unwind home when
present. The destination still uses the ordinary phi home setup. Missing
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
host calls, suspended frames and foreign handoff debt retain
their previous rules. Rust still validates and mutates runtime counts.

Only the compiler uses this policy. Existing MIR operations, archive
fields and runtime entry points are unchanged. Previously compiled
archives retain their own insertion decisions.
