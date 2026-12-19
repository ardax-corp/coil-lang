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
  (`ensure_started` only reads the worker plan). A join
  through a runtime's reactor (`Reactor::wait_join`) runs stolen jobs on the
  joining thread and fails when nothing is left only through
  `no_threads()`, which now reads `POOL`. Its own branches (`has_room`,
  `help_off_stack`, `spin_for`, `park_join`) are the seam
  for the scheduler slice: each is a `HELP` or `AFTER` decision that could
  read the table instead of `no_threads()`.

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

- `tests/tasks/thread_spawn_join_contract.coil`: the contract on the
  corpus (one worker with `coil test -j 1`, and wasm32, which has no
  workers).
- `tests/thread_one_worker_cli.rs`: `coil FILE` and `coil --mir FILE` on one
  worker, including a thread `main` never joins.
- `tests/package_cli.rs`: the same program as an AOT executable on one
  worker, and with no workers as a JIT-loaded `.ccoil` and an AOT library
  linked into a C host (`coil_set_worker_threads(0)`; the host's starter
  must never run).
