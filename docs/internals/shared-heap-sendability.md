# Shared-heap sendability

What an auto-par fork may hand its jobs, and how threads read what they
share. The type rules are in [send-sync.md](send-sync.md); the owner write
check is in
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
*steal epoch*, with atomic in-place counts and a lock around allocation; B3.1
removed it.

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
| a copy-on-write share | `Heap::cow_share` | the header's `FLAG_SHARED` bit: two threads set the same bit |

A `HashMap` read is safe, but loop forks do not admit one yet: its lookups
are host calls, which the purity gate refuses.

## The cycle collector

On thread heaps it runs per heap and treats a marked object as live
(`cycle_freeable`): a cycle runs only through identity classes, which are
never marked.
