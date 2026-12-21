# Single-worker strict AOT experiment

This private module targets x86-64 Linux with glibc. The worker owns an
intrusive ready FIFO and a wait list. It runs one task at a time on a
guarded 1 MiB stack. A task parks through ordinary function calls. No
generator delegation, thread spawn or hosted task runtime is involved.

## Reproduce

Main at 245fa67 lacks the strict package command. Apply the three integration
patches to a detached checkout of the pinned strict compiler. From the
scheduler checkout with a matching Rust toolchain on PATH, run

```sh
git fetch origin refs/pull/3486/head
git worktree add --detach ../strict-test e8daff54cb32582595059fbfa3be5ab275c89676
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-roots.patch" \
    "$PWD/machine/coil/scheduler/strict-entry.patch"
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-reactor.patch"
(cd ../strict-test && cargo build --locked -p coil)
machine/coil/scheduler/smoke.sh ../strict-test/target/debug/coil
```

The existing smoke control packages all three apps with `--runtime-free` and
a missing `COIL_RT_LIB`. It checks link maps, symbols and dependencies,
then runs each app in an empty environment. The plain app has no task
entry or context provider. The task trace is `abrAB!`. A and B park in
FIFO order. A resumes on readiness and parks again. A is cancelled and B
gets close. A finishes first while B's younger vector is still live.
Each uppercase marker comes from a guard created before its terminal wait.
The calls through work, middle, leaf, guarded_wait and suspend disable inlining.

The pipe probe expects `abDr` nine times, followed by `!`. The consumer
starts, the producer observes its live wait, the guard drops once and
the consumer returns. The consumer checks a saved local and a vector
after the nested wait. The scenarios cover readiness before cancellation,
cancellation before polling a readable pipe, hangup, local close with
immediate fd reuse, buffered data with hangup, timeout followed by
cancellation, a second registration, an invalidated fd and readiness
after a timeout. The cancelled read leaves its byte in the pipe.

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
  owner is suspended aborts in `rf_close_view`. The original root patch
  and typed entry patch are unchanged.
* `strict-reactor.patch` extends strict native lowering for signed 32-bit
  arguments and exclusive one-word FFI buffers. It follows the hosted
  integer conversion and supports a fresh buffer passed directly to the
  call or through copy-on-write lowering. Apply this after the entry patch.
  The patches are for review by the strict compiler owner. The default
  compiler and hosted path on this branch are unchanged.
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

## Bounded pipe reactor

`worker::wait_readable(fd)` suspends the caller before another task can
run. On the driver stack, the worker assigns a ticket and publishes one
read registration. A second request resumes with `BUSY`. Manual wakes
cannot claim a read wait. Cancellation, local close and readiness use the
same ticket check and clear the registration before enqueueing the task.

`reactor::drive_io(ms)` drains the ready FIFO, performs at most one
`poll` when idle and drains the resulting ready work. A false result
means work remains parked. The timeout bounds the poll call only. A
timeout leaves the registration armed. Negative or out-of-range budgets
skip the poll. A syscall error, including interruption, delivers
`IO_ERROR`. The worker never polls on a task stack. This is a cooperative
driver with no cross-thread wakeup.

The probe creates nonblocking, close-on-exec pipes. The x86-64 Linux
little-endian ABI fits two pipe descriptors or a `pollfd` into one
eight-byte buffer. Cranelift links `pipe2`, `poll`, `read`, `write` and
`close` directly. The strict stdout adapter also imports `poll` for output
in plain apps. The no-task gate checks absence of the context provider,
task entry and Rust runtime. Neither baseline app imports `pipe2`.

Use `close_fd` before descriptor reuse. Uncoordinated external close and
reuse is unsupported. `POLLIN` wins over simultaneous hangup so buffered
bytes remain readable. A hangup without bytes or an invalid descriptor
delivers `CLOSED`. Readiness is a hint. The owner must keep the fd valid
until it performs the nonblocking read and handle a possible retry.

## Production gates

* Portability requires a provider per target ABI, including guard and
  overflow behavior, stack alignment, signal and register preservation,
  and unwind and sanitizer support. Validate on each native platform.
* Reactor parity still requires multiple registrations, writable waits,
  timer delivery, interruption policy, external wakeup and hosted parity
  for close, cancellation and descriptor reuse on one worker.
* Cancellation currently resolves a parked wait cooperatively. Define
  cancellation before start, while running, during cleanup and at scope
  shutdown. Specify join results, panic propagation and cleanup of abandoned
  waits. Fatal process exit does not unwind parked stacks. Audit all other
  process-wide adapter state, including files and pending native allocations.
* Work stealing requires single-worker reactor parity first, then a
  separate ownership and affinity contract for migration. The current
  worker globals and thread-local binding assume one OS thread.
