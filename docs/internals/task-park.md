# Parked-task policy in Coil (`task::park`)

A task parked on an I/O readiness wait (`Block::Io`, and `Block::IoRetry`
for a connect in progress) is governed by Coil:
[`machine/src/task/park.coil`](../../machine/src/task/park.coil). The
machine build compiles it with the existing Cranelift bootstrap lowering
(wasm32: the bootstrap wasm emitter) into the runtime's bootstrap object as
`coil_bootstrap_task_park_park_wait` and `coil_bootstrap_task_park_settle_waits`,
beside `io::reactor` ([io-reactor.md](io-reactor.md)). The host side is
[`machine/src/task_park.rs`](../../machine/src/task_park.rs) and the I/O arms
of the scheduler in `machine/src/task.rs`.

## What Coil decides

- **Who owns a parked wait.** `park_wait` gives each park a ticket,
  `(generation << 20) | row`, and records the owning task and the reactor
  token in its row. Generations only grow, so a task that parks again holds
  a new ticket and nothing meant for an earlier wait can end the new one.
  The scheduler's `io_waits` map is only an index from a reactor token to
  its ticket; the row is the record of ownership.
- **Roots while parked.** `park_wait` decides whether the task's roots are
  lent to the collector while it is parked (the row's `LENT` bit, read by
  `TaskRec::publish_wait`). An I/O wait parks inside its host call: that
  call's native frame, and the arguments it keeps for a retry, are in no
  home map, so the view is incomplete and is never lent. The task stays
  opaque: the scheduler keeps its coroutine and frames as owners (frame
  counts under Counting, the fiber stack scan under MarkSweep), and a
  precise collection that would need them defers instead of guessing. Only
  a complete map of a direct wait could be lent.
- **Retiring roots.** Whatever ends a wait answers `RETIRE` when its roots
  were lent, and the host withdraws them before the task is readied.
- **Which wake wins.** `settle_waits` takes one scheduler turn's events
  and decides, in this order: a cancel (requested before the turn's reports
  were read), then readiness and closes in report order, then timeouts. A
  timeout ends a wait only when nothing else ended it in the same turn, so
  readiness that arrives with the deadline wins. The first event that finds
  a row parked takes it and frees it: each wait ends exactly once, and any
  later event for its ticket is stale. Readiness and close must also name
  the token the row was parked on. A timeout that wins wakes its task in
  its timer's place: the turn's expired sleeps and I/O timeouts run in
  deadline order, after the turn's readiness and closes.
- **What the host does about it.** Each ended wait comes back with its
  event and action bits: `DISARM` (the reactor still holds the wait: a
  timeout or cancel), `CLEAR_TIMER` (its deadline is still live), `RETIRE`,
  and `RUN_AGAIN` (the host call runs again instead of taking the wake).

## What stays in Rust

- The OS poll, the reactor's readiness table (`io::reactor`), and the
  `wait_any` / `poll_once` calls; the timer heap and its deadlines.
- Turning a decision into a wake value (`Wake::Io` with the call's result
  layout, or `Wake::Retry`) and readying the task (`make_ready`).
- Cancellation itself: whether and when a cancel is delivered is the
  cancellation tables' (`machine/coil/task_cancel.coil`); a won `Cancel`
  only cleans the wait up.
- The fiber switch, the parked call, the collector's root walks and the
  publication machinery (`gen_fiber::lend_wait`, `wait_published`).
- Every other kind of wait: sleep, join, scope, condition, thread waits.
  Those are the next slices.

One host change came with this: a turn whose next deadline has already
passed when `wait_any` returns looks for readiness once more
(`poll_once(None)`) before its timeouts are settled. Before, a deadline
already due at the start of a turn skipped the poll, so a ready wait could
time out.

## Table

A header `[next generation, row capacity, free list head, rows used, live
rows, lent rows]`, then rows `[ticket, task, token, state]` (state 0 free,
else `PARKED | TIMER | RETRY | LENT`). The host grows it when `park_wait`
answers 0, at most 2^20 rows.

## Tests

- `machine/src/task_park.rs`: the hooks with scripted events (re-park and
  stale events, readiness over timeout in one turn, cancel first and report
  order, retry, root lending and retiring, growth), and scheduler turns
  with a scripted poller (one turn with readiness and two due deadlines, a
  re-parked task and its earlier wait, a cancelled wait).
- `tests/host/io_park_policy.coil`: timeout, wake and re-park past the old
  deadline; cancel; close before the deadline; values a parked task holds
  across collections.
- `tests/memory/rc_io_wait_owners.coil`: under Counting, a parked task's
  owners survive collections whichever way the wait ends, and are released
  once, in stack order.
