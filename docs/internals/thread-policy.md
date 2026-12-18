# Thread policy in Coil

Part of the runtime's thread policy is written in Coil:
`machine/src/thread/wait_policy.coil`. `machine/build.rs` folds it with
`compiler::bootstrap_int_constant` for every input into a 24-byte table
(`thread_wait_policy.bin`), and `machine/src/thread_policy.rs` reads it. No
program or archive carries it and it costs no call at run time: the same
mechanism as the memory policy constants (`resource_birth`,
`scope_candidate`).

## What it decides

Inputs, each 0 or 1: `TARGET` (the target can start OS threads),
`HOST` (the host did not call `coil_set_worker_threads(0)`), `HELPED` (the
wait just ran a queued job on its own thread).

| Output | Meaning | Read by |
|---|---|---|
| `POOL` | the runtime starts worker threads | `host_threads::no_threads()`, so every caller of it (the reactor too) |
| `HELP` | where a waiting thread helps with queued jobs: `RUN_HERE` (1) or `OFF_STACK` (2, a spare thread) | `thread::help_with_queued_jobs`, `start::finish` |
| `AFTER` | what a wait does next: `LOOK_AGAIN` (0), `SLEEP` (1, a slice) or `GIVE_UP` (2) | the same step, for `join` without a reactor, `recv`, and the joins after `main` |

So without workers (zero-worker hosts, wasm32 without atomics) a queued
`thread::spawn` job runs on the thread that waits for it, and a wait with
nothing queued fails (`JoinFailed`, or `Disconnected` for `recv`) instead
of hanging. With workers a wait hands queued jobs to a spare thread and
sleeps a slice.

## The worker plan

`machine/src/thread/startup.coil` (`worker_plan`) decides whether the
runtime starts worker threads and how many. A count is an unbounded number,
so this one is not a folded table: `machine/build.rs` compiles it into the
runtime's bootstrap object with the private planners
(`coil_bootstrap_thread_worker_plan`, native and wasm32), and
`machine/src/thread_startup.rs` packs the facts for it. The plan is fixed
the first time a runtime reads it, or when the host sets its count.

| Facts (in order) | Pool size | Workers start |
|---|---|---|
| the host called `coil_set_worker_threads(n)` before the first runtime | `n` clamped to 1..=512 | unless `n` is 0 |
| else `COIL_MAX_WORKER_THREADS` parses as a count | clamped to 1..=512 (0 is 1) | yes |
| else the machine's available parallelism | at least 2, at most 512; 8 when unknown | yes |
| the target has no threads (wasm32 without atomics) | as above | never |

A host set after a runtime has read the plan is refused
(`coil_set_worker_threads` returns 0). Workers start on the first submitted
job (`Reactor::ensure_started`), not with the runtime. `start` agrees with
the wait table's `POOL` for the same facts (a unit test checks it).

## The handle lifecycle

`machine/src/thread/handle.coil` decides what happens to a thread handle.
It covers three events: the program's `join`, the program's `detach`, and
a *claim*. A claim is a join the runtime makes itself: the joins after
`main`, or the join of a fork whose fork-join a panic unwound.
`machine/build.rs` folds the file into a table (`machine/src/thread_handle.rs`)
with one row per event, state (open, joined, detached) and whether the
joining task was parked:

| Event | Open | Joined | Detached |
|---|---|---|---|
| `join` | takes it and waits; when a task scheduler parked the task, answers `WouldBlock` and stays open | `JoinFailed` | `JoinFailed` |
| `detach` | detaches it | `JoinFailed` | stays detached, `Ok` |
| claim | takes it and waits | skip | skip |

The handle's state is one atomic byte, and an event moves it with a single
compare-exchange. So when a `join`, a `detach` and a claim race for an open
handle, exactly one of them takes it. The two flags this replaced were
checked and set separately, which left a window where a `detach` and a
`join` could both succeed. A task that waits in `join` doesn't take the
handle, so a second joiner or a `detach` can still win while it waits.

`machine/src/thread/submit.coil` decides `ROOM`: whether a job submitted
now finds a worker free (`Reactor::has_room`, behind `thread::par_room`).
That holds when the runtime has a pool and either the pool hasn't started
or fewer jobs are in flight than it has workers. When a joiner on a runtime
without workers finds nothing left to run, `park_join` fails. It now reads
that decision from the wait policy's `AFTER` instead of `no_threads()`.

## What stays in Rust

- **Starting threads** (`machine/src/host_threads.rs`): the host's
  `ThreadStarter` or `std::thread`, the `Joiner`, and catching a panic
  before it reaches the host's frames. These are OS and FFI effects.
- **The facts**: `TARGET_NO_THREADS` (a `cfg`), the host's request
  (`set_worker_threads`, set once), reading `COIL_MAX_WORKER_THREADS` and
  `available_parallelism`, and the once-only fixing of the plan
  (`OnceLock`), which is what refuses a late host setting.
- **The effects of a decision**: running a job, the condvar sleep and its
  slice (`HELP_SLICE`), the result and channel locks.
- **The CPU pool's own scheduling** (`machine/src/reactor.rs`): work
  stealing, spinning, parking a joiner, spare threads and their cap
  (`ensure_started` only reads the worker plan, `has_room` the `ROOM`
  table, `park_join` the `AFTER` table). `help_off_stack` and `spin_for`
  still branch on `no_threads()`. They belong to spare-worker scheduling
  and work stealing, which these slices leave out.
- **The handle's effects**: waiting for the result, parking the task
  (`park_task_until_done`), joining or forgetting the OS thread's
  `JoinHandle`, recording a panic message, copying a joined result into
  the joiner's heap, and the live-thread registry and speculative-job
  lists that a spawn adds the job to.

## Limits of the folding

`bootstrap_int_constant` folds top-level `const`s of integers. A
parenthesized subexpression does not fold today (#3419), so the policy names each
intermediate (`RAN`, `MISSED`, `STUCK`) instead. Each output is checked
against its range when the table is built; `thread_policy`'s unit test
checks the whole table against the Rust rules it replaced.

## Tests

- `thread_startup` unit tests: the plan against the old Rust rules over a
  grid of every fact, and `start` against `POOL`.
- `tests/package_cli.rs` `*_takes_the_worker_count_by_precedence` (a
  JIT-loaded `.ccoil` and an AOT library in a C host whose thread starter
  counts the reactor workers it starts, under each setting) and
  `*_runs_its_left_threads_at_free_without_workers` (a thread never joined
  runs at `coil_runtime_free` on the host's thread).
- `thread_handle` unit tests: the lifecycle and `ROOM` tables against the
  old Rust rules, a handle taken once, and racing events taking an open
  handle exactly once.
- `tests/tasks/thread_handle_lifecycle.coil`: detaching twice, detaching
  a joined thread, a task joining a thread, two tasks joining one thread,
  and a detach racing a waiting `join`.
- `tests/tasks/thread_spawn_join_contract.coil`: the contract on the
  corpus (one worker with `coil test -j 1`, and wasm32, which has no
  workers).
- `tests/thread_one_worker_cli.rs`: `coil FILE` and `coil --mir FILE` on one
  worker, including a thread `main` never joins.
- `tests/package_cli.rs`: the same program as an AOT executable on one
  worker, and with no workers as a JIT-loaded `.ccoil` and an AOT library
  linked into a C host (`coil_set_worker_threads(0)`; the host's starter
  must never run).
