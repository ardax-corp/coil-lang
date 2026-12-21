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
git fetch origin refs/pull/3488/head
git worktree add --detach ../strict-test 140aeefa9b358d5f3b2898b8ba2b0e3d292b2582
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-roots.patch" \
    "$PWD/machine/coil/scheduler/strict-entry.patch"
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-reactor.patch"
(cd ../strict-test && cargo build --locked -p coil -p coil-rt)
machine/coil/scheduler/smoke.sh ../strict-test/target/debug/coil
machine/coil/scheduler/scope_parity.sh ../strict-test/target/debug \
    --root "$PWD/../coil-stdlib/src" --json /tmp/scheduler-parity.json
```

The tested integration uses #3488 at the revision above. Its matching
libcoil.a supplies the hosted AOT negative controls. Strict builds point
COIL_RT_LIB at a missing archive. All changes to the compiler checkout
are temporary. No Spool source or default compiler changes are needed.

The existing smoke control packages all five apps with `--runtime-free` and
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
cancellation, a duplicate read registration, an invalidated fd and readiness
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
  using `current()` or the owned arguments. Main only runs on the driver.
  The callback itself still takes no ABI arguments.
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
  and storage attached to that context. Only Coil interprets the fifteen
  fixed words and optional variable-length argument buffer. The native binding exposes the current stack to deep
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

## Owned child tasks

A task can call `spawn_owned(Vec<int>)` to start a child. This private
slice supports scalar vectors. A successful spawn moves ownership of a
fresh snapshot into the child before enqueueing. The worker copies the
words, so the source vector follows its normal Coil lifetime and can be
dropped immediately. No caller view, borrowed pointer or cleanup chain
is transferred. Zero means there was no active task or creation failed.
The provider releases partial storage on failure. No ID is published
and the caller can retry with the same vector.

The typed entry can read `arguments()` into a task-local vector. The raw
snapshot stays attached through parking, cancellation and close. The local
vector is subject to the usual cleanup-root switch. A child stages one
`complete(Result<int, int>)`. Returning from the entry runs lexical drops.
The driver drains any unjoined children before publishing the result.
This gives each task an implicit child scope. A parked descendant keeps
the scope open until resumed, including by cancellation or close. There
is no automatic cancellation or escape of borrowed parent data.

Only the spawning task may `join(id)`. It parks on a live child and can
collect an already finished child immediately. Manual wake cannot satisfy
a join. An interrupted join reports `Joined::JoinError` and leaves the
handle available to retry. The driver unmaps the finished child stack and
frees argument storage before waking a waiting parent. The retired
descriptor holds the outcome until consumed once or discarded during
scope drain. `Joined::Value` and `Joined::Failed` represent the two child
outcomes. Missing completion, foreign handles and duplicate joins produce
`JoinError`. A second call to complete is a fatal contract violation.

The join probe expects `BCADjoined!`. It interrupts and retries the parent
join, rejects a sibling's join, closes B, cancels C, wakes A and cancels
an unjoined grandchild D.
Each letter is a guard drop. A nested result stays pending until D exits.
A second build links test-only wrappers that fail the first child's stack
map after both allocations, check rollback before retry and verify all
fourteen provider allocations are released. Production apps and the
ordinary join run have no wrappers.

## Single-worker reactor

Each task can have one live wait. The worker publishes it on the driver
stack after suspension. The wait FIFO doubles as the registration list.
`worker::wait_readable(fd)` and `wait_writable(fd)` accept one waiter per
descriptor and direction. A duplicate returns `BUSY`. Manual wakes cannot
claim I/O or timers. `reactor::retry_after(ms)` parks until an absolute
CLOCK_MONOTONIC deadline, cancellation or error. It uses the same tickets
as I/O. A zero delay still goes through the driver.

`reactor::drive_io(ms)` drains runnable tasks, calls poll at most once
while idle and drains the resulting ready work. False means work remains
parked. The driver bounds poll by the smaller of the caller budget and
the time to the earliest deadline rounded up to milliseconds. A timeout
leaves later waits armed. Negative or out-of-range budgets skip polling.
A poll failure including interruption delivers `IO_ERROR` to the entire
I/O and timer batch. A clock failure fails timers only.

The driver builds a fresh vector of Linux little-endian eight-byte
pollfd records. It walks the pinned FIFO in the same order after the
syscall, skipping manual waits and checking deadlines separately. No
task, callback or external thread can mutate the list between passes.
A cancellation committed before polling removes that registration.
Otherwise all simultaneous results are claimed in registration order
before any task resumes. Every claim checks (task ID, ticket), unlinks
the node and then enqueues it. A later wait gets a new ticket. The
linear ticket lookup can make a batch quadratic for large wait sets.

The local `batch_probe.coil` uses three nonblocking pipes. It cancels a
readable task, drains its byte, re-arms it and rejects its stale ticket.
A single four-record poll resolves two readers and a writer in FIFO
order. Only a fresh byte releases the re-armed reader. The probe then
expires a short timer alongside a blocked read and a longer timer,
cancels the latter, completes the read and tests a timer with no fds.
The driver calls poll and clock_gettime directly through Cranelift.
No further compiler patch or provider change is required.

Use `close_fd` before descriptor reuse. It resolves read then write
interests before calling close. Uncoordinated external reuse is
unsupported. POLLIN wins over simultaneous hangup so buffered bytes
remain readable. Hangup without bytes or an invalid descriptor gives
`CLOSED`. POLLERR wins over POLLOUT on a broken pipe. Readiness is a
hint. The owner must keep the fd valid through the nonblocking operation
and handle a possible retry. The plain strict stdout adapter independently
imports poll for output. Neither baseline app imports pipe2.

## Opt-in scope lowering

`scope_parity.sh` builds a local conversion tool with the repository's
Pratt parser. The harness checks and runs the original program on hosted
Coil before conversion. It packages the emitted Coil through the strict
CLI. Only the two local task controls use the pass. It is a source
lowering experiment outside default `coil package`. It has no access to
compiler type identities. It accepts explicitly annotated captures and
direct task imports in a single-file, unit-main program. No task import
leaves the plain source byte-for-byte unchanged.

* `lower.rs` lifts each block closure to a typed Coil function. Each spawn
  gets an encoder and a dispatch tag. A packet contains the tag, scalar
  integers and length-prefixed strings or integer vectors. The generated
  code snapshots each value at spawn. The child's normal cleanup roots
  own reconstructed strings and vectors while it parks. This is a copy,
  including one word per UTF-8 byte. Text inherits the strict profile's
  C-string limitations. Shared objects and borrowed captures are excluded.
* `entry.coil.in` starts the original main body on a root task. The driver
  runs the worker and idle reactor. `scoped.coil` records the current head
  of the parent's child list at scope entry. On normal return it consumes
  every remaining handle created since that boundary, leaving enclosing
  handles intact. Only straight-line local handles are supported. A second
  join, alias or escape is rejected.
* The child result is an integer. Join consumes the descriptor and projects
  a Result for `unwrap_or` or a match with an ignored error. The checked
  source uses TaskError. Observing a managed TaskError or returning nested
  results is pending. Timer cancellation before first dispatch skips the
  body. Cancellation during a direct child sleep resumes the same stack
  and returns through the lexical cleanup path. The driver now calculates
  the absolute deadline, keeping fallible clock work outside the owning
  child frame. No asynchronous unwinding or panic protocol is implied.
* `scope_probe` checks a captured string after a timer, interruption and
  one guard drop, plus drain of an unjoined child. `scope_vector` mutates
  the source after spawn, cancels an unstarted child and drains a nested
  region before joining the outer child. Both use real hosted task APIs
  as the reference. The separate `plain` control requires zero scheduler
  and runtime matches. Pass `--only scope_probe --only scope_vector --only
  plain --require-strict` to require just these three strict cases.

### Compiler integration for #3488

In the hosted compiler, `compiler/src/prelude/task.coil` implements
Scope.spawn with a shared Task and a generator, and scope and join call
the task natives. `machine/src/driver.rs` handles those native IDs. The
strict implementation should select scoped calls by resolved identity
after typechecking and before generator lowering, using HIR capture
types and move information instead of source annotations. Pass lifted
bodies through the existing capability and ownership checks. The
generated entry and scope helpers here specify the interface. No new
native symbols, runtime_free.c change or host task native is needed for
this subset. The strict text ownership pass still needs a representation
for managed error payloads and success values containing another Result.

## Spool handoff

Use the existing loopback `tests/fetch.coil` at Spool 3b19c404 with its
locked dependencies. The hosted result establishes expected behavior.
The private worker now has implicit descendant drain and a scalar result
that outlives its stack. Strict integration still needs compiler lowering
for general task::scope, closure environments with shared meter state,
handles in a vector and a generic nested result. The pinned compiler
rejects a nested Result return as an unsupported HeapRef. The private
three-variant Joined enum preserves the distinction between a child
error and a join error without changing compiler eligibility. No new
compiler patch is required for this slice.

Socket adapters must retry nonblocking
accept, connect, read and write with the corresponding interest and
check connect completion. Backoff can use the timer wait. No Spool
dependency is added to the scheduler smoke script.

## Production gates

* Portability requires a provider per target ABI, including guard and
  overflow behavior, stack alignment, signal and register preservation,
  and unwind and sanitizer support. Validate on each native platform.
* Reactor parity still requires socket integration, interruption policy,
  external wakeup and hosted parity
  for close, cancellation and descriptor reuse on one worker.
* Cancellation currently resolves a parked wait cooperatively. Define
  cancellation before start, while running, during cleanup and at scope
  shutdown. Specify join results, panic propagation and cleanup of abandoned
  waits. Fatal process exit does not unwind parked stacks. Audit all other
  process-wide adapter state, including files and pending native allocations.
* Work stealing requires single-worker reactor parity first, then a
  separate ownership and affinity contract for migration. The current
  worker globals and thread-local binding assume one OS thread.
