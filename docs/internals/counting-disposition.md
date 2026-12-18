# Counting graph disposition

The existing indexed trial pass already computes reachability for any
graph size. Its input used to contain a Boolean protected seed chosen by
Rust. For stock Counting, feed the same pass the root and frontier flags,
pin and publication state, suspended-frame and pending-drop facts and
object kind instead. Keep all outgoing edges including duplicates. Coil
chooses the protected seeds and distinguishes unreachable objects that
owe cleanup from those ready for batch release.

An empty, valid three-word graph probes the installed pass. The original
pass returns zero. Only a pass reporting the disposition protocol receives
facts. Old Boolean rows remain valid to a new pass. Active custom walk and
keep policies retain their existing seed and traversal contracts. This
does not change archive fields, hook indices, slab allocation or layout.

Host capture and commit run in the same stopped collection epoch. Rust
retains the root and frontier bits independently, verifies protected
kinds and cleanup against typed handles, and checks closure and exact
incoming multiplicities for every proposed dead object before returning
a batch. A rejected partition keeps the whole batch. No classification
survives a callback. If any member owes cleanup, the existing ordered
cleanup schedule runs first with all garbage held, then a fresh snapshot
checks resurrection. Only a validated cleanup-free batch bypasses action
construction. Cross-heap, pinned and truncated rows stay protected and
keep their descendants. This is a Counting decision using host counts,
not an independent source of frame or publication facts.
