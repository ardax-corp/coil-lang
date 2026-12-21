# Single-worker strict AOT experiment

This private module targets x86-64 Linux with glibc. The worker owns an
intrusive ready FIFO and a wait list. It runs one task at a time on a
guarded 1 MiB stack. A task parks through ordinary function calls. No
generator delegation, thread spawn or hosted task runtime is involved.

## Reproduce

Main at 245fa67 lacks the strict package command. Apply both integration
patches to a detached checkout of the pinned strict compiler. From the
scheduler checkout with a matching Rust toolchain on PATH, run

```sh
git fetch origin refs/pull/3486/head
git worktree add --detach ../strict-test e8daff54cb32582595059fbfa3be5ab275c89676
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-roots.patch" \
    "$PWD/machine/coil/scheduler/strict-entry.patch"
(cd ../strict-test && cargo build --locked -p coil)
machine/coil/scheduler/smoke.sh ../strict-test/target/debug/coil
```

The existing smoke control packages both apps with `--runtime-free` and
a missing `COIL_RT_LIB`. It checks link maps, symbols and dependencies,
then runs each app in an empty environment. The plain app has no task
entry or context provider. The task trace is `abrAB!`. A and B park in
FIFO order. A resumes on readiness and parks again. A is cancelled and B
gets close. A finishes first while B's younger vector is still live.
Each uppercase marker comes from a guard created before its terminal wait.
The calls through work, middle, leaf, guarded_wait and park disable inlining.

Run the hosted controls independently with the main toolkit.

```sh
coil test --root ../coil-stdlib/src --allow-net tests/host/io_park_policy.coil tests/memory/rc_io_wait_owners.coil
```

## Boundary for the strict compiler owner

* `strict-entry.patch` retains exports during strict MIR capture and checks
  their capabilities from the same roots. The strict packager accepts one
  `extern fn coil_task_entry()` with no arguments or result for the Linux
  context provider. Ordinary strict ownership lowering checks its body.
  Cranelift emits a C `void(void)` wrapper that discards the internal unit
  word. Every fresh stack starts there once. The application selects work
  using `current()`. Main only runs on the driver. There are no captures.
* The existing `strict-roots.patch` exposes one cleanup-chain exchange in
  the strict C adapter. The packager enables it only for the typed task
  entry. Without the exchange, closing an older vector while a younger
  owner is suspended aborts in `rf_close_view`. Both patches are for
  integration review. Neither alters the default compiler on this branch.
* Coil calls `swapcontext` directly through Cranelift with two pointer-sized
  words and an `int32` result. The native provider isolates the platform
  layout of `ucontext_t`, the variadic `makecontext` call, guard mapping,
  and storage attached to that context. Only Coil interprets the six
  payload words. The native binding exposes the current stack to deep
  calls and couples it to its cleanup state.

## Switch contract

1. A new task has empty cleanup chains. Only the running stack owns the
   active vector-view and watched-string heads. Every suspended stack
   retains its own heads and mapped storage. There is no copy or release.
2. On this one OS thread, `context_bind(from, to)` requires the current
   binding to equal `from` and one endpoint to be the driver (zero).
   Exchange both heads as one operation. While a task runs, its saved
   slots hold the driver heads. The driver switches immediately after
   binding and restores its binding immediately on return, including a
   failed switch. No allocation, callback or user code may intervene.
3. Parking keeps all frames alive. Only the first event for a live
   (task ID, ticket) queues it again. A stale ticket cannot resolve a later
   wait. A resumed park reports ready, closed or cancelled. Zero means an
   invalid park or switch failure. Returning normally runs lexical drops
   and transfers control through `uc_link`. Only the driver can unmap a
   finished stack, after checking both saved chains are empty.

## Production gates

* Portability requires a provider per target ABI, including guard and
  overflow behavior, stack alignment, signal and register preservation,
  and unwind and sanitizer support. Validate on each native platform.
* Reactor integration requires atomic registration relative to parking,
  generation-safe readiness and timer delivery, losing-event disarm,
  descriptor reuse tests and parity with hosted waits on one worker.
* Cancellation currently resolves a parked wait cooperatively. Define
  cancellation before start, while running, during cleanup and at scope
  shutdown. Specify join results, panic propagation and cleanup of abandoned
  waits. Fatal process exit does not unwind parked stacks. Audit all other
  process-wide adapter state, including files and pending native allocations.
* Work stealing requires single-worker reactor parity first, then a
  separate ownership and affinity contract for migration. The current
  worker globals and thread-local binding assume one OS thread.
