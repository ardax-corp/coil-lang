# Realtime functions: `#[realtime]`

Code such as an audio callback has a deadline every few milliseconds and must
not pause at a moment it did not choose. Coil already runs a C callback on a
thread it did not start (an SDL audio thread) on a runtime of that thread's own
([native.md](native.md), "C may also call a callback on a thread it started
itself"): its own heap, no stop-the-world with other threads. What can still
pause such a callback is its own work: allocating and freeing, an automatic
cycle collection on its heap, an auto-par loop that waits for the shared worker
pool, or a host call that blocks. `#[realtime]` turns the ones the runtime
controls off and reports the rest.

```coil
#[realtime]
fn mix(Mixer m, int frames) {
    // no allocation, no IO here
}
```

## What the attribute does

The attribute takes no arguments and applies to a function or a method, not to
a generator (E0119 for each). The code it marks runs as it would without it;
only these change while a call is running on a thread:

| Concern | Under `#[realtime]` |
|---------|---------------------|
| Automatic cycle collection | Paused on the thread's heap for the call (`gc::set_auto_collect(false)` does the same for a whole thread) |
| Auto-par | The function's own loops get no parallel sites (`hir/par/loop_par.rs` skips `HirBody::realtime`); a callee's loops run on the calling thread (`thread_par_room` answers no room while the heap watches) |
| Allocation, free, array growth, a collection | Counted; reported on stderr |
| A host call that may block or do IO | Noted; reported on stderr (`realtime::note_host`: effects suspend, park, read, write, net, exec, gc; thread natives other than atomic and shared-buffer cells; `clock::sleep_ms`) |

A report reads, once per function and kind for the whole process:

```text
coil: realtime fn `mix` allocated 6 objects, freed 6 objects, grew array storage in one call (reported once)
```

The first call of a function on a thread is never reported, so a buffer made
once and kept does not count against it. The report is advisory: the program
does not stop.

## How it is built

- `compiler/src/attrs.rs` validates the attribute; `hir/build.rs` sets
  `HirBody::realtime` and starts the body with
  `let realtime$token = realtime_enter("name")` and a `defer` that calls
  `realtime_exit(token)`, so every return path and a `?` leave through it.
- `realtime_enter` / `realtime_exit` are HostInvoke natives 248 / 249
  (`machine/src/realtime.rs`). Enter saves the heap's counts
  (`Heap::watch_counts`) and its auto-collect flag, turns collection off and
  watching on, and pushes a frame; exit pops the frames from its token,
  compares the counts and reports, and restores the flag. Nested realtime calls
  share the watch; the outermost exit turns it off.
- While the heap watches, its inline allocation gate is closed
  (`Heap::sync_inline_gate`), so native code allocates through `Heap::alloc`
  and every object is counted; `coil_native_host` passes each host id to
  `note_host`. A program without `#[realtime]` pays nothing.

## Limits

- Only the thread's own heap is watched. A callback that reaches the main
  program's state does so through `thread::Atomic` and `thread::SharedBuffer`
  (by pointer, lock-free), which are neither allocations nor blocking calls.
- Watching costs the inline allocation path inside the call; a realtime
  function that allocates is slower than the same function unmarked, which is
  the point of the report.
- A free that drops a large structure still happens where its last owner goes;
  the attribute reports it but does not move it.
