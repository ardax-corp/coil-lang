# Scheduler parity fixtures

Acceptance fixtures for the Coil-owned scheduler. `coil test` does not walk
them (`.coil.in`); `scripts/scheduler_parity.py` builds each one three ways
and compares the results:

| Build | Command |
|-------|---------|
| hosted-jit | `coil FILE` |
| hosted-aot | `coil package FILE` (links `libcoil.a`) |
| strict | `coil package --runtime-free --strip-symbols=none --fold-calls=off FILE` with `COIL_RT_LIB` pointing at a missing file |

Each strict result must match hosted-jit in stdout, stderr, exit status and
the `cleanup ...` event lines; hosted results must also match
`<name>.expected` and log every cleanup line exactly once.

| Fixture | Uses tasks | Exit | What it covers |
|---------|-----------|------|----------------|
| `task_park` | yes | 0 | a child parks on a channel two ordinary calls deep, resumes with its locals and the sent value; a sibling is cancelled while parked there |
| `task_fail` | yes | non-zero | a sibling panic cancels a child parked two calls deep; `main` ends with `Err` |
| `no_task` | no | 0 | the same helper and `defer` shape without the `task` module |
| `io_park` | yes | 0 | a child parks in a `Stream` read two ordinary calls deep: it resumes with its locals and the bytes, is cancelled there, and has its stream closed there (`--runtime-coil` only) |

## Link audit

Every link runs through a `cc` wrapper that records the argv and asks the
linker for a map file. The audit reads those plus `nm -a` and the dynamic
imports (`readelf -d`, `otool -L` or `objdump -p`):

- a strict executable must not name `libcoil.a`, coil-rt or the Rust runtime
  (`--runtime-pattern`) in its link inputs, map, symbols or imports;
- the strict `no_task` executable must not contain the scheduler
  (the hosted task symbols, the typed entry, cleanup-root exchange,
  context provider and platform switch symbols are all checked);
- task controls must show coil_task_entry, coil_exchange_roots,
  context_bind and swapcontext in both nm and the GNU linker map, plus
  libcontext.a in the map. The cross-reference table includes dynamic
  imports. Missing symbols, imports, link arguments or maps fail closed;
- negative control: the hosted-aot builds of the task fixtures must trip
  both patterns. An audit that cannot see (no symbols, no recorded link, no
  map) fails the run instead of passing it.

On main 245fa67 the hosted `no_task` executable contains `machine::task`
symbols too: the hosted runtime links its scheduler whether or not the
program uses tasks.

## #3487 with the patched #3488 compiler

See [the scheduler instructions](../../machine/coil/scheduler/README.md)
for the exact revision, patches and `scope_parity.sh` command. This command
runs each original source unchanged. It also exercises eight typed
scope controls and the `plain` app. These nine cases require strict parity. They cannot satisfy
the original fixtures below. A hosted binary may include both the
scheduler and coil-rt, including in the no-task case.

## The general Coil runtime

`--runtime-coil` builds the strict column with `coil package --runtime coil`
(#3495 on `codex/runtime-free-aot`) and adds `io_park`, which reads a FIFO
the harness makes. All four fixtures pass there at fc8fd01, on Linux x86-64.

This mode does not exercise `machine/coil/scheduler`: the runtime schedules
tasks itself, in `compiler/src/prelude/rt.coil`. The audit checks that no
Rust runtime is linked. It cannot check that `no_task` leaves the scheduler
out, because that runtime's functions carry numbered names. The mode refuses
sockets, so `tests/tasks/sched_io_park_through_calls.coil` still runs on the
hosted engines only.

## Pending

The original `task_park` reaches `Show__int__show` block 0. Strict AOT
rejects its HeapRef return. A separate no-task function that calls
`write(stdout(), to_bytes(n.show()))` reproduces that error. `task_fail`
returns the full `t.join()` value from its scope, which the bounded join
projection rejects. The separate scope_failure, scope_sibling and scope_isolation controls
cover explicit child panics, sibling and descendant cancellation and
message recovery. They do not cover the full join or error-returning main.
See [compiler reproducers](../../machine/coil/scheduler/compiler-handoff/README.md). The original `no_task` stops at the call to outer. Its defer
and println path must pass unchanged. The hosted stream tests exercise read_to_end
and local close. Closing a channel or stream gives the waiter an error
and normal return, distinct from task cancellation. Strict read_to_end,
general channels and stream adapters remain pending. A raw descriptor CLOSED
outcome alone does not establish this parity.

A strict build the compiler refuses (the flag is unknown, or the profile
rejects the program) is reported `pending`, never `pass`. `--require-strict`
turns `pending` into a failure for when the strict scheduler lands; pass
`--strict-flag` (repeatable) to follow the final flags.

`pending/delegation_close_order.coil.in` is #3489: closing a coroutine
suspended inside `yield from` runs the delegating `defer` first on native
code. Move it into `tests/tasks/` as a `test` once fixed.

## Run

```sh
cargo build --release -p coil
COIL_RT_PLAIN=1 sh scripts/build_runtime.sh   # libcoil.a for hosted-aot
python3 scripts/scheduler_parity.py --bin target/release \
  --root ../coil-stdlib/src --json /tmp/parity.json
```

With a compiler built from `codex/runtime-free-aot`, add `--runtime-coil
--require-strict` for the general Coil runtime.

Self-check of the strict path against another profile's fixtures:
`--fixtures DIR --case NAME[:notask][:fail]` (repeatable). A `<name>.stdin`
beside a fixture is fed to every run.
