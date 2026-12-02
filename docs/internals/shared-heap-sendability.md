# Shared-heap sendability

What an auto-par fork may hand its jobs, and how they share one heap. The
type rules are in [send-sync.md](send-sync.md); the write guard is in
[shared-heap-guard.md](shared-heap-guard.md); the forks themselves are in
[auto-par.md](auto-par.md).

## Jobs

Since B2.4 every job runs on a heap of its own:

| Job | Started by | Heap | Arguments |
|-----|------------|------|-----------|
| Fork | `thread_spawn_shared` (host id 137): auto-par's loop chunks and call-fork arms, never user code | its own | marked and passed by pointer, taken in place (`SpawnArg::Read`) |
| Thread | `thread::spawn` | its own | marked and passed by pointer, the top copied for the callee (`portable_to_arg`); a value that cannot be marked is copied (`PortableValue`) |

How a value crosses is in [send-sync.md](send-sync.md), "Thread heaps that
share objects (B2)". Until B2.4 a fork's jobs shared the spawner's heap in a
*steal epoch*; the sections on the epoch below describe that code, which no
longer runs and goes in step B3.

## What a fork may share

The compiler forks only over values whose type is `Sync`
(`Checker::is_thread_safe`): `int` words, and since the Send/Sync work a
`Vec`, an array or a string that the loop only reads
(`Scan::shared_readable` in `hir/par/loop_par.rs`). The runtime trusts that
proof: there is no whitelist left (`is_c1_shareable` went). A fork's
arguments cross marked, each with one owner that its job gives up when it
ends; the spawner writes them in place again once it is their only owner
(`Heap::cow_reclaim`).

A forked body is pure (the purity gate of `loop_par` and of the call-fork
planner): it writes no index, field or static of an object from before the
fork and calls no host native that shares state, so taking its arguments
in place, with no copy of their top, is safe.

## Counts in an epoch (retired)

Several stacks run on one heap while an epoch is open
(`Heap::alloc_lock` set), so every count change is an atomic one, in place
(`GcHeader::inc_shared` / `dec_shared`, and the atomic branch of
`emit_rc_epoch` in `coil-native`):

- An object born in the epoch (its header's `epoch` byte is the heap's
  `epoch_gen`) whose last owner goes is freed on that thread
  (`Heap::rc_epoch_free`), its slot kept for the thread's next allocation.
- Any other object whose count reaches zero is noted
  (`Heap::rc_log_zero`), as is one born in the epoch that owes more than its
  slot (a `drop`, a weak target). The epoch's end releases those still at
  zero (`Heap::release_epoch_zeros`): a host's zero may come back, as a join
  hands its result over before the joiner's code counts it.

The epoch used to log every count change to an object from before it and sum
the log into the counts at its end (`apply_epoch_rc`). With counts kept in
place, that log and the hash map that summed it are gone.

A program that never forks (`Plan::forks` false in `coil-native`) leaves
the epoch test out of every inline count op and allocation.

## Reads of a shared object

Audited for the Send/Sync work (2026-12). It holds for any object several
threads name, a marked one (`FLAG_XHEAP`) or the frozen arena's. Reading a
`Sync` value through the one pointer writes none of its words:

| Read | Path | Writes |
|------|------|--------|
| `a[i]`, `v[i]` | `ObjArray::read_indexed`, `words_view_for_load` / `lanes_view_for_load` (`coil_native_view`, `coil_native_lane_view` with `for_store` 0) | none: a byte-packed array is read packed; only stores unpack (`words_mut`, `words_view_for_store`) |
| `s[i]`, `s.len()` | `coil_native_str_view`, `StrData::as_str` | none |
| a string's hash | `ObjString::hash_code` | the cached hash, an `AtomicU64`: two threads store the same value |
| `s + t` on a shared `s` | `StrData::concat` | a buffer's tail, claimed through its atomic `used`: one thread wins, the other copies |
| `HashMap` lookup | `key_index::host_probe` / `host_find`, the native in-place probe | none (the table, hash and key arrays are read with `words`) |
| a copy-on-write share | `Heap::cow_share` | the header's `FLAG_SHARED` bit: two threads set the same bit ([shared-heap-guard.md](shared-heap-guard.md)) |

A `HashMap` read is safe, but loop forks do not admit one yet: its lookups
are host calls, which the purity gate refuses.

## Copy-on-write in an epoch (retired)

`Heap::rc_counts_live` is false while an epoch is open. Several threads
change counts at once, so a count of one does not prove that the writer is
the only owner. Copy-on-write then goes by the share mark alone, which
copies more often but is never wrong.

## The cycle collector

On thread heaps it runs per heap and treats a marked object as live
(`cycle_freeable`): a cycle runs only through identity classes, which are
never marked. It never ran in an epoch: a safepoint or `gc::collect` that
would have needed it aborted the epoch (`SharedHeapEpoch::abort`), and the
fork fell back to its sequential run.
