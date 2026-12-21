# Single-worker strict AOT experiment

This private module targets x86-64 Linux with glibc. The worker owns an
intrusive ready FIFO and a wait list. It runs one task at a time on a
guarded 1 MiB stack. A task parks through ordinary function calls. No
generator delegation, thread spawn or hosted task runtime is involved.

## Reproduce

Main at 245fa67 lacks the strict package command. Apply the five integration
patches to a detached checkout of the pinned strict compiler. From the
scheduler checkout with a matching Rust toolchain on PATH, run

```sh
git fetch origin refs/pull/3488/head
git worktree add --detach ../strict-test 140aeefa9b358d5f3b2898b8ba2b0e3d292b2582
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-roots.patch" \
    "$PWD/machine/coil/scheduler/strict-entry.patch"
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-reactor.patch"
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-scopes.patch"
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-static-words.patch"
cp machine/coil/scheduler/{typed_scopes.rs,entry.coil.in} ../strict-test/compiler/src/
(cd ../strict-test && cargo build --locked -p coil -p coil-rt)
machine/coil/scheduler/smoke.sh ../strict-test/target/debug/coil
machine/coil/scheduler/scope_parity.sh ../strict-test/target/debug \
    --root "$PWD/../coil-stdlib/src" --json /tmp/scheduler-parity.json
```

The tested integration uses #3488 at the revision above. Its matching
libcoil.a supplies the hosted AOT negative controls. Strict builds point
COIL_RT_LIB at a missing archive. All changes to the compiler checkout
are temporary. No Spool source or default compiler changes are needed.

The existing smoke control packages eight apps with `--runtime-free` and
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

The harness submits the same source to hosted and strict builds. Only
strict packaging sets `COIL_EXPERIMENTAL_SCOPES=1`, always with
`--no-build-cache`. Use a clean build until cache identity includes the
experiment. The standalone source converter has been removed.

`strict-scopes.patch` is the #3488 pipeline handoff. It discovers the
entry adapter's imports and invokes `typed_scopes.rs` after expansion in
linear MIR capture mode. A cloned checker checks the original program.
The pass identifies receivers, result shapes and captured locals in HIR,
then moves original closure bodies by node identity. The generated adapter
declarations use the compiler's existing macro snippet cache. Ordinary
typechecking, ownership checks and strict code generation run on the
combined tree. Neither the original text nor a pretty-printed copy is an
input to a second CLI pass. No change to runtime_free.c is required.

This is a single-entry-module prototype for a unit main. It recognizes
direct task imports including aliases. Imported free calls still rely on
the import spelling and signature, since the HIR lacks a resolved def for
these calls. Production needs resolved identities across modules, hygienic
synthetic names and control-flow checking. Reserve `__sc_` for adapters.
The local use check is conservative and syntactic. It rejects duplicate
join sites and aliases. It cannot prove linearity across arbitrary loops.

* Scope calls synchronously bind captures including Vec<string>. A child
  receives a fresh packet with a dispatch tag, integers, length-prefixed
  strings and integer vectors. Each UTF-8 byte occupies a word. Text has
  the strict profile's C-string limits. Captures survive a park on the
  task's own cleanup chain. Borrowed captures and shared objects are
  excluded. Low-level spawn failure rolls back. Scoped launch treats it
  as fatal until the public error path exists.
* The typed entry runs main on a root task and dispatches each child to
  its lifted body. On normal scope return `failure.coil` drains children
  created since the saved list head. Cancellation before first dispatch
  skips the body. A direct sleep in an integer child resumes on cancellation
  and returns through lexical cleanup. This does not unwind arbitrary calls.
* `scope_probe` checks a string, cancellation, one guard drop and a final
  implicit join. `scope_vector` checks a vector snapshot and nested drain.
  `plain` requires no scheduler or runtime linkage.
* `scope_range` imports scope under an alias, indexes captured paths,
  spawns in a loop and consumes a vector of Task<Result<int,string>> in
  order. One value and a computed error string contribute to the checksum.
  The outer match must return its Ok payload unchanged and map Err(_) to
  a literal error. The pass folds that projection into one typed call.
  This avoids a boxed nested result in the strict ABI and preserves a
  distinction between task cancellation and a child returning Err.
* After the child body returns an error, Coil replaces its private packet
  with a copy of the error bytes. The driver retires the stack and retains
  the payload until a consuming join reconstructs it or scope drain frees it.
  `outcome_probe` cancels one task before dispatch, leaves a sibling error
  unjoined and checks all eight provider allocations via linker wrappers.
* `socket_probe.coil` creates a nonblocking Linux Unix-domain stream pair
  through libc. A nested reader parks with a live vector. The writer
  checks the reader's ticket before sending a byte. The driver polls, the
  reader verifies the byte and its local, and the root joins both tasks
  and closes the descriptors. This uses a private readiness hook.

## Shared integer channels

The typed pass recognizes `task::Channel<int>` in checked capture lists and
method receivers. A root-lifetime registry owns one bounded ring per channel.
It stores the ring in the provider's existing opaque word storage. Captures
share a logical ID even when nested calls or child stacks outlive the
creator's frame. Closing is idempotent and leaves buffered entries available.
The driver frees the registry after all tasks and descendants return.
Memory scales with all channels created in one run. A cycle of waits
without a producer can stall the driver. Hosted deadlock diagnostics,
reference counting and general shared object lifetimes remain pending.

A negative JOINING key identifies the channel and direction while a task
is on the ordinary wait list. Positive values are child IDs. A sender or
receiver signals the oldest opposite waiter by task ID and ticket. Closing
signals both directions. The resumed operation rechecks the ring before
touching the payload. The single worker cannot switch between that check
and the operation. The transient yield request (-1) rejoins the ready FIFO
without entering the timer or descriptor list.

In integer frames, a cancelled wait takes an early return before matching
a channel result. An ordinary caller that binds the integer from a direct
channel-taking helper checks cancellation before continuing. The task entry
publishes cancellation only after lexical drops. A close instead returns
the channel error to the match. The pass projects the Closed and
Cancelled patterns onto distinct worker words. General TaskError values,
complex expressions and arbitrary stack unwinding are
pending. Send values must already be locals or literals. This prototype
assumes direct imported type names for helper signatures and a single
active scope owner. The scope argument is erased to a placeholder word.
The saved region boundary and current worker determine the real owner.

* `scope_channel` uses a helper returning Task<int> and an arrow closure.
  The expected trace `ioCiroiro` has three parts. Cancellation drops the
  inner and outer guards once (`io`). Closed receive runs its error arm
  and returns normally (`Ciro`). Value delivery resumes normally (`iro`).
  A separate numeric check validates the saved locals and join results.
* `scope_drain` fills a ring, parks another sender, closes twice, joins
  the sender with Closed, drains in FIFO order and observes Closed on
  the empty ring.

The new compiler handoff is `strict-static-words.patch`. In the pinned
compiler, src/package_app/runtime_free.rs emits rf_get_word and rf_set_word
as direct loads and stores or relaxed atomics. Marking just these helpers
non-unwinding in cleanup.rs permits static queue access from an owning
frame. Otherwise even a valid guarded channel wait fails the no-unwind
check. Checked arithmetic is still excluded in such frames. The comparison
uses explicit wrapping arithmetic over small constants. There is no new
native provider or runtime_free.c edit.

## Failure and descendant drain

The typed pass recognizes explicit text panics in an integer child. It
substitutes a return through the ordinary lexical cleanup path. An explicit
panic with a trailing dummy value may produce an unreachable-code warning
during strict packaging. There is no trap handler or cross-stack unwind.

`failure.coil` stores an active region and the child's membership separately.
The first panicking child records a copied message and requests cancellation
only for siblings in that region. A depth-first walk marks their descendants
without switching stacks. It wakes channel and timer waits by ticket, skips
unstarted children and leaves positive child joins parked until their
descendants finish. A cancellation bit survives that final ready wake.
The typed caller checks the bit on return from a directly bound nested
scope. The owner drains unconsumed children before publishing its error.
Messages use negative IDs distinct from cancellation. A scope match can
recover Panicked(text) after the failing stack and region have retired.
Message storage is retained until the root finishes. Rebuild the provider
with the matching packet offset described below.

* `scope_sibling` parks a sibling under two guarded calls. Its cancelling
  join sees Cancelled and the scope recovers the first panic message.
* `scope_failure` parks a descendant while its parent drains a nested
  scope. Both cases expect `piosibling failed`. The leaf prints p, the
  inner and outer guards each drop once, and the owner prints the error.
  A test-only linker wrapper checks 14 provider allocations and releases
  in the nested case.
* `scope_isolation` schedules two panicking tasks in an inner region.
  Only the first message is returned. An enclosing channel waiter survives.

These cases exercise scoped failure and cancellation on one worker.
Arbitrary helper panics, runtime faults, shielding, general join payloads,
full defer lowering and error-returning main remain outside this slice.
See [compiler-only reproducers](compiler-handoff/README.md) for #3488.

## Private socket reads

On one Linux x86-64 glibc worker, `socket_stream::adopt(fd)` takes
exclusive ownership of a connected stream socket on success. Zero means
the caller retains ownership. Use the returned key for all reads and call
`close_stream(key)` once, including after a failed read. Never close or
duplicate the descriptor behind the registry. The key is monotonic. A
queued reader resolves it again before touching the descriptor, even if
the reactor already reported readiness. Closing unlinks the registration,
signals any parked reader and releases the descriptor.

`read_to_end(key, out, limit)` borrows an unshared caller-owned byte vector
and appends up to limit new bytes. A nonnegative result counts bytes added
through peer EOF. At the limit a one-byte peek distinguishes EOF from
overflow without consuming the next byte. This can park until data or EOF
arrives. Discard partial output on error. LOCAL_CLOSE returns through the
ordinary caller. CANCELLED_IO tells the caller to return immediately
through cleanup so the consuming join sees Cancelled. IN_USE rejects a
second reader. LIMIT and READ_ERROR distinguish overflow and I/O failure.

The adapter calls libc recv directly with MSG_DONTWAIT and a fresh writable
4 KiB vector. It drains hangups until recv returns zero, retries EINTR and
parks only on EAGAIN. An interrupted poll leaves tickets and absolute
deadlines intact for the next driver iteration. Reading errno uses a
four-byte copy from the thread-local glibc cell on this pinned worker.

`stream_probe.coil` exercises fragmented hello, premature readiness,
cancel after a partial read, close while parked and close after a queued
wake. Both close cases reuse the same descriptor before resumption. It
also reads 5120 bytes across a chunk boundary with a 5119-byte limit.
The second smoke build injects EINTR into recv and poll and audits socket
closure, provider allocations and generated vector view cleanup on the
owning stack. These checks cover compiler-generated drops. Strict defer
around this read and the public Result<Vec<byte>, IoError> API are still
pending. The unchanged hosted TCP tests in sched_io_park_through_calls
cover defer ordering. Direct strict packaging first stops at the channel
send with “bind the send value before waiting”.

## Outbound TCP on one worker

`socket_stream::connect_ipv4(ip, port, timeout_ms)` takes a numeric IPv4
address in host order (127.0.0.1 is 2130706433) and a host-order port.
Zero disables the timeout. It opens a nonblocking close-on-exec socket.
After EINPROGRESS or EINTR the fd stays private to the connecting task.
A writable, error or hangup event triggers SO_ERROR inspection. Success
publishes a positive key owned by the caller. Refusal, timeout, cancellation
and registration failure close the unpublished socket. Close a published
key once, including after a failed or cancelled transfer.

`write_from(key, bytes, offset)` makes one logical send with MSG_DONTWAIT
and MSG_NOSIGNAL. It retries EINTR and returns a partial count or WOULD_BLOCK.
This strict ABI copies at most 64 KiB per attempt to pass the byte window
as ConstBytes. A single writer must serialize a message. Advance only by
the returned count. On WOULD_BLOCK call `await_write(key, deadline_ns)`
and retry the same offset on success. Zero disables the deadline. The
wait rechecks the key after a wake. Return through cleanup on CANCELLED_IO.

Context word 18 now holds an optional absolute monotonic deadline, so both
CONTEXT_WORDS and ARGS are **19**. Rebuild context.c alongside worker.coil.
One ticket covers both the fd and its timer. The driver shortens the poll
budget to the nearest deadline. Expiry wins a simultaneous readiness event
in the same batch. Cancellation or close that already removed the ticket
cannot enqueue a duplicate. The task clears the deadline on resumption.

The Linux smoke test links a test-only loopback peer and GNU ld wrappers
from probe_tcp.c. Six real TCP sockets enter EINPROGRESS. One reaches
ECONNREFUSED on a bound non-listening port, one is cancelled before poll,
and one has readiness masked by the wrapper for a real 5 ms deadline.
Three connect successfully. Small kernel buffers force short sends and
EAGAIN. The peer verifies 131072 bytes in order in the first transfer,
then leaves the other two undrained for timeout and cancellation. Wrappers
check all six client closes, peer cleanup and provider allocations. The
client itself imports socket, connect, getsockopt and send directly.
Synchronous connect success is handled but was not observed on loopback.

## Public Stream and HTTP handoff

* Map resolved IPv4 endpoints from io::net::tcp::connect_timeout to
  connect_ipv4. A managed Stream needs one shared close state and the
  opaque key. Map REFUSED, TIMEOUT, LOCAL_CLOSE and ordinary I/O failures
  to IoError and keep task cancellation on the cleanup path. Hostname
  resolution, IPv6 and the public Stream lowering remain open.
* Route Stream's Write.write_from and wait_writable through the two
  operations above. Map WOULD_BLOCK to IoError::WouldBlock. Reuse
  io::sync::write_all in coil-stdlib/src/io/sync.coil. The private
  read_to_end pump still needs a single-read primitive and readable wait
  exposed through Read for streaming responses.
* coil-http already calls connect_timeout in http/pool.coil and
  http/proxy.coil. http/conn.coil forwards Write methods and
  http/client.coil uses write_all. Keep the existing BodyStream for
  response framing, pooling and keep-alive. Never read a Range body by
  waiting for connection EOF. TLS still needs its existing transport
  interface to work with managed Stream ownership and readiness.

## Spool handoff

Use the existing loopback `tests/fetch.coil` at Spool 3b19c404 with its
locked dependencies. Its hosted behavior is the integration reference.
Channel IDs do not supply the shared ownership and mutation contract
for Meter. Matching Cancelled does not materialize a TaskError for format.
Strict still needs shared Meter state, task error formatting, a string
scope return, multi-module selection and the public transport binding.
Verify Content-Range, retries, ordering and part-file cleanup with the
pinned oracle. No Spool source or CI dependency is added.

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
