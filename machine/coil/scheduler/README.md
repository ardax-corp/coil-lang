# Single-worker strict AOT experiment

This private module targets x86-64 Linux with glibc. It depends on the
strict package command from the integration checkout. Main at 245fa67 can
typecheck this code but does not yet include that command.

Apply the small adapter patch **only in a detached strict checkout**.
Run these commands from the scheduler checkout with a matching Rust toolchain on PATH.

```sh
git fetch origin refs/pull/3486/head
git worktree add --detach ../strict-test e8daff54cb32582595059fbfa3be5ab275c89676
git -C ../strict-test apply "$PWD/machine/coil/scheduler/strict-roots.patch"
(cd ../strict-test && cargo build --locked -p coil)
machine/coil/scheduler/smoke.sh ../strict-test/target/debug/coil
```

The script sets `COIL_RT_LIB` to a missing archive, packages two
executables with `--runtime-free`, inspects the link maps, symbols and
dynamic dependencies, and runs each in an empty environment. The plain
program imports no worker and links no context archive.

## Boundary for integration

* Main, hosted tasks, the reactor and stdlib stay unchanged. The strict compiler
  already lowers direct native calls. Coil declares `swapcontext` with
  two pointer-sized words and an `int32` return. The C adapter owns the
  platform layout, guarded 1 MiB stack mappings and the variadic
  `makecontext` call. No queue or scheduling policy crosses that ABI.
* The integration patch adds one C function behind `COIL_STACK_CONTEXT`
  in `src/package_app/runtime_free.c`. Only the task link enables it.
  The strict adapter otherwise uses a single pair of cleanup chains for
  vector views and watched strings. Resuming an older stack first aborts
  in `rf_close_view`. Binding or unbinding a context exchanges both heads
  with the driver. Finished stacks must have empty chains. Keep the
  strict ABI and adapter owners involved before promoting this hook.
* A fresh stack enters the exported strict body `coil_bootstrap_rf_main`,
  bypassing process and module initialization. The first branch of the
  application's main dispatches on `current()`. This temporary convention
  requires a reentrant main and one entry shared by all tasks. A future
  compiler entry hook should supply a typed task body directly. Coordinate
  changes to this symbol with the strict packager before integration.
* Worker state stays on one OS thread. Every park returns to the driver.
  Only the first event for a live (task ID, ticket) pair queues the task.
  Close and cancel are cooperative results. The task returns normally,
  running lexical cleanup before the worker releases its stack. The
  driver must finish all parked tasks before discarding the worker.
* The smoke trace is `abrAB!`. Two tasks park in FIFO order, A resumes
  with readiness and parks again, A gets cancellation and B gets close.
  A finishes first with B's younger vector still live.
  Uppercase markers come from the actual Coil drop method. The ordinary
  calls through work, middle, leaf, guarded_wait and park disable inlining.
  The guard is created before each terminal wait. The application reads
  its vector and checks saved scalars after every resume.
* The tested contract covers cooperative return and normal cleanup.
  A fatal process exit does not unwind parked stacks. Other process-wide
  adapter state (files, native calls in progress) is outside the contract.
  There is no host I/O polling, preemption, migration or stealing.

The hosted reference checks are independent of this strict experiment.

```sh
coil test --root ../coil-stdlib/src --allow-net tests/host/io_park_policy.coil tests/memory/rc_io_wait_owners.coil
```
