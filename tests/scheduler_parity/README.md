# Scheduler parity fixtures

Acceptance fixtures for the Coil-owned scheduler. `coil test` does not walk
them (`.coil.in`); `scripts/scheduler_parity.py` builds each one three ways
and compares the results:

| Build | Command |
|-------|---------|
| hosted-jit | `coil FILE` |
| hosted-aot | `coil package FILE` (links `libcoil.a`) |
| strict | `coil package --runtime-free --allow-libc FILE` with `COIL_RT_LIB` pointing at a missing file |

Each strict result must match hosted-jit in stdout, stderr, exit status and
the `cleanup ...` event lines; hosted results must also match
`<name>.expected` and log every cleanup line exactly once.

| Fixture | Uses tasks | Exit | What it covers |
|---------|-----------|------|----------------|
| `task_park` | yes | 0 | a child parks on a channel two ordinary calls deep, resumes with its locals and the sent value; a sibling is cancelled while parked there |
| `task_fail` | yes | non-zero | a sibling panic cancels a child parked two calls deep; `main` ends with `Err` |
| `no_task` | no | 0 | the same helper and `defer` shape without the `task` module |

## Link audit

Every link runs through a `cc` wrapper that records the argv and asks the
linker for a map file. The audit reads those plus `nm -a` and the dynamic
imports (`readelf -d`, `otool -L` or `objdump -p`):

- a strict executable must not name `libcoil.a`, coil-rt or the Rust runtime
  (`--runtime-pattern`) in its link inputs, map, symbols or imports;
- the strict `no_task` executable must not contain the scheduler
  (`--scheduler-pattern`; today the hosted scheduler's `machine::task`
  symbols and its Coil hooks: add the strict scheduler's symbols once its
  hook contract names them);
- negative control: the hosted-aot builds of the task fixtures must trip
  both patterns. An audit that cannot see (no symbols, no recorded link, no
  map) fails the run instead of passing it.

On main 245fa67 the hosted `no_task` executable contains `machine::task`
symbols too: the hosted runtime links its scheduler whether or not the
program uses tasks.

## Pending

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

Self-check of the strict path against another profile's fixtures:
`--fixtures DIR --case NAME[:notask][:fail]` (repeatable). A `<name>.stdin`
beside a fixture is fed to every run.
