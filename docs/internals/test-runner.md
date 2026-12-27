# Test runner

`coil test` runs the language harness. The main `coil` binary **re-execs** the
sibling `coil-test` helper (git-style, like `coil debug` / `coil dissect`) and
forwards every flag unchanged. `coil test` is the documented spelling;
`coil-test` can also be invoked directly (CI's rc-check job does) and takes
the same flags with the same output.

```bash
cargo build              # coil + coil-test (+ other helpers)
coil test                # ./tests
coil test tests/patterns --fail-fast -O0
coil test tests/tasks/gen_fn_method.coil tests/patterns   # files and directories
coil test --root examples/src --root .deps/coil-stdlib/src
coil-test --help         # same flags as `coil test --help`
```

## How the cases run

By default each case is a process of its own on the runtime written in Coil:
`coil-test` compiles the file, and `coil run ARCHIVE --test-case K` (hidden
flags; `coil-test/src/coil_runtime.rs`) runs case `K`. The first case of a file
compiles its code, the others take it from the code cache
([coil test](coil-runtime-aot.md#coil-test)). So `coil` must lie beside
`coil-test`, and a case that crashes, exits or is out of time ends only
itself.

`--engine native` and `--engine mir` run the cases as jobs in the harness's
own process instead, on the Rust runtime: Cranelift's JIT or the MIR
interpreter. They are for work on the compiler, and what `coil mutate`, the
count checks and the leak smoke need; the Rust runtime is on its way out.
What this document says about jobs, the step budget, the harness's crash
report and `env::exit` is about them.

## Why a separate binary

Test-only code (coverage, mutation testing, the harness itself) lives in `coil-test`,
so `coil` and `coil-embed` never carry it. `coil-test` also forwards `rc-check`
(the cycle collector and a check of every count at each safepoint). The step budget is the runtime's (`Runtime::set_step_budget`, which also
bounds compile-time evaluation), and only the interpreter charges it; a test job sets
it per case (`TestCase::step_budget`) and reports `steps` / `timed_out`.

Host wiring (`Pipeline` → `Runtime`: FFI paths, dload gate, thread program)
lives in the `coil-host` crate, shared by `coil` and `coil-test`.
`coil-embed` runs archives only and does not link it.

## What it runs

Each `PATH` is a directory, walked for `.coil` files, or a `.coil` file
(several may be given; a file named twice, or under a named directory, runs
once). A file runs as when its directory is: its headers, its cells' `@xfail`
and `@skip` lines and the module roots are the same, and its directory is
its test root (doc-test names, project sources, case order) (#2731).

| Path | Expectation |
|------|-------------|
| any `.coil` under a `compile_fail/` segment | the compiler must reject it with one of the error codes its header declares (`// @expected E0209 — why`; several: `E0410 or E0409`). A rejection for another reason, a missing declaration, or a compiler panic is a failure |
| a file with `test("…") { … }` cases | each case runs on its own: static init, then the case; it fails on `panic` or an `Err` return |
| a file without cases | `main` runs once as a single opaque case; with a `// @output TEXT` header line its stdout must be exactly `TEXT` (escapes `\n`, `\t`, `\e`, `\\`). Header directive names are case-insensitive; see [tests/README.md](../../tests/README.md) |
| a function with `requires` / `ensures` (in a test file, or in a project source a test file imports) | a generated `contract: f` case calls it with random arguments (`--contract-runs N`, default 100, 0 off); see [contracts](contracts.md#generated-tests) |
| a code example in the `///` docs of a test file, or of a project source a test file imports | a `doc: module::item (file:line)` case compiles and runs it as its own program; see [doc-tests](#doc-tests) |

The checker rejects [`#[test] fn`](../../tests/testing/compile_fail/attr_test.coil)
and [mixing cases with `main`](../../tests/testing/compile_fail/test_with_main.coil)
with E0119. An assertion in a helper returns an `Err` from that helper.
Call `helper()?;` to [propagate it to the case](../../tests/testing/helper_assert_propagation.coil).

### `env::exit` in a case

A case that calls `env::exit` ends its process and fails, with the code in the
report, also for `exit(0)`; a `main` run as a case passes on `exit(0)`.

With `--engine` every case runs inside the harness process, so `env::exit` (granted with
`--allow-exit`) must not exit it: an `exit(0)` would end the run early with
status 0 and green CI (#1401). `run_test_suite` calls
`machine::env::trap_exit(true)`; from then on the `env_exit` native records
its code on the thread and raises a panic
(`env::exit(N) ends only this job under the test harness`), so the job's
`defer`s run and the harness goes on with the next case.

| Where `exit(N)` runs | Verdict |
|----------------------|---------|
| a `test` case (or its static init) | fails, whatever `N`: the rest of the body never ran |
| a case-less file's `main` | passes when `N == 0` (a program's clean end), fails otherwise |
| a `thread::spawn` job the case started | that job panics on its own runtime (its join fails); the case sees only the failed join |

A test that needs a real exit status runs the program as a subprocess.

Outside `coil test` (`coil --include-tests tests/foo.coil`), a test file
with no `main` gets one that runs every case in one run, prints
`> Test "<name>" failed` for each `Err`, and panics with `tests failed` if
any did. The compiler builds that `main` as HIR
([`hir::synth`](../../compiler/src/hir/synth.rs)) and lowers it like any
other body; its `PRINT` is the HIR builtin `Print`, which keeps it off
direct MIR.

A case body is checked in `Result<(), string>` mode, but its `?` is
looser than a function's (#628). The checker records each such site in
`Checker::test_try_sites`. A `Result` whose error type has `Show` but is
not `string`, and any `Option`, lower in `emit_test_try`. That function
returns ``Err("`?` got Err(<shown>)")`` or ``Err("`?` got None")`` instead
of unifying with the case's error type. Helper functions and lambdas
inside a case keep the ordinary `?` rules (`in_test_case` is reset).

## Doc-tests

The code examples in `///` comments run as test cases in the same run and
report (`--no-doc-tests` turns them off), the way `cargo test` runs Rust
doc-tests. The rules are `parser::doc_examples`, which the language server's
hover also uses:

- A fence opened with ```` ``` ```` or ```` ```coil ```` is an example; other
  languages (```` ```text ````) are not. Tags, comma-separated: `ignore` (not
  compiled, not reported), `no_run` (compiled only), `should_panic` (passes
  only when the program panics).
- `# ` lines (and a lone `#`) are hidden on hover but run.
- `use` lines are hoisted; an example without `fn main` is wrapped in
  `fn main() { … }`. The wrapper's error type is inferred from the body, so
  an example cannot mix `?` on an `IoError` with `assert!` (a `string`):
  `match` instead, or write the example's own `fn main`.
- An example passes when it compiles and runs without a panic. An `Err`
  reaching the end of `main` (a failed `assert!`, an uncaught `raise`)
  panics (#1353), so it fails the example too.

**Which docs.** Every documented function, method, class, field, enum,
variant, trait, trait method, type alias and macro of each test file (not
`compile_fail/` ones), then, after the suite (with the contract tests), of
every project source a test file imports: under the current directory,
outside the test root and `.deps/`. Dependencies under `--root` elsewhere
(a coil-stdlib checkout) are not doc-tested; run their examples with
`--doc-tests-only <dir>`.

**Naming.** `doc: <module>::<item> (<file>:<line>)`, the line of the opening
fence. The module path is the file's path under the deepest of the test
root, the `--root` directories and `src` that holds it (`src/io/sync.coil`
→ `io::sync::println`). The cases are part of their file's `file` event under
`--json` and are shuffled with the seed like `test` cases.

**Isolation.** Each example compiles as its own program, with the run's
roots, grants and `-O`, as an in-memory file next to the one it documents
(`<stem>__doc_<line>.coil`, the name in its diagnostics and panic locations),
and runs as a reactor job like a file's `main`. A compile error fails the
case with the diagnostics as its output. Doc-tests are not counted for
`--coverage` and `coil mutate` does not run them.

**`--doc-tests-only [PATH]`** parses every file under PATH for examples
without compiling it. CI runs the builtin doc stubs this way, since no test
file imports them:

```bash
coil test --doc-tests-only -A --root .deps/coil-stdlib/src compiler/src/builtin_docs
```

An example that ends the process (`env::exit`) must be `no_run`: cases run
inside the harness process.

## Order

Files and the cases inside each file run in a **seeded random order** by
default, so tests that silently depend on each other (usually through host
state: files, env, cwd, ports) show up. The header prints the seed:

```text
running 252 files (seed 0x5eed, 4 jobs)
…
test result: FAILED. 628 passed; 1 failed; 629 total
rerun in this order with `--seed 0x5eed`
```

The process **exits 1** whenever that summary is `FAILED` (and 0 when it is
`ok`). Callers (`coil test` re-exec, CI) must use that status; a red summary
with exit 0 would green the job.

| Flag / env | Effect |
|------------|--------|
| `--seed N` | shuffle with `N` (decimal or `0x` hex) |
| `--no-shuffle` | sorted paths, cases in source order (cannot combine with `--seed`) |

The shuffle is two-level: files first, then each file's cases with a seed
derived from the run seed and the file's path under the test root. A file
keeps its case order when rerun alone with the same seed. Files are shuffled
rather than a flat list of all cases so only one compiled file is in memory at
a time (the leak smoke caps each process's address space). splitmix64 +
Fisher–Yates live in `coil-test/src/order.rs`; there is no `rand` dependency.

## Report

On a terminal a progress bar counts files as they finish
(`reporting::progress`); in CI logs and pipes (or with `COIL_PROGRESS=0`) it
draws nothing. A failing file prints `FAILED <file>` as it finishes. After the
run come the details of every failure, a list of the failed cases, and the
summary:

```text
running 4 files (seed 0x58a753087eda7cf7, 4 jobs)
FAILED t/a.coil

failures:

---- t/a.coil: fails ----
failed: one is not two
stdout:
out text
stderr:
err text

failed:
    t/a.coil: fails

test result: FAILED. 2 passed; 1 failed; 3 total; finished in 0.21s
```

To check what code prints, a test captures it instead of using a header:
`io::capture_begin()` keeps the thread's stdout and stderr writes in memory
and `io::capture_end()` returns them as `(stdout, stderr)` (captures nest; a
capture left open when a case ends, say by a failed `assert!`, goes to the
case's output). See `tests/testing/capture_output.coil`.

A file that does not compile shows its diagnostics in its block. `-v` /
`--verbose` also lists passing files (`ok   <file>`) and their warnings;
`--show-output` prints passing cases' output as they finish. `--json` events
carry each shown case's `stdout` and `stderr` next to the combined `output`.

## Parallel runs

Each case runs as a job on the CPU reactor (`machine/src/reactor.rs`,
[IO reactor](io-reactor.md)): `Reactor::submit_test` queues it, a worker
runs the file's startup (`StartupOp`s, not `main`), then
calls the case; `TestHandle::wait` returns a `TestReport` (passed, and the
`Err` text of a failing `assert`). `-j N` (default: available CPUs) sets the
worker count and the number of compile threads.

| `-j` | Compile | Cases |
|------|---------|-------|
| `1` | runner thread | inline on the runner thread (`Reactor::run_test_here`, the same job path) |
| `N > 1` | `N` threads, at most `2N` files ahead of the report | reactor pool; the runner runs queued thread jobs while it waits |

- **Output is deterministic.** Files are reported in start order whatever
  `-j` is. Each case's stdout, and its stderr with its panic message, are
  captured apart (`ThreadSpawnContext::shared_stdout` / `shared_stderr`, so
  the threads a case spawns are captured too) and never reach the terminal
  while the run goes. Passing cases' output and passing files' compiler
  warnings are hidden unless `--show-output` / `--verbose`.
- **Isolation.** A worker's `Runtime` is reused across jobs. Statics are reset and
  re-initialized per case, and the heap, finalizer registry, C
  struct layouts and thread program are replaced per job, so a case never sees
  another program's state.
- **`--fail-fast`** stops at once with `-j 1`; with `-j N` files already
  started still finish and are reported.
- **`--wall-timeout S`** (default 600; `0`: never): a case that has run for
  `S` seconds without finishing is killed and fails as timed out. The time
  counts from the start of its program, after compiling it. With
  `--engine` it ends the run instead. A watchdog thread
  (`coil-test/src/watchdog.rs`) keeps the cases in flight (`TestHandle::probe`
  says when a pool case is done; an inline case is on the list while it
  runs) and, once one is past the limit, prints the stuck cases with their
  file, elapsed time and output so far, plus the `--seed` that reruns the
  order, then exits 124 (an `error` event under `--json`). A case that never
  comes back to a safepoint cannot be stopped from outside, so the process
  ends, not the case; in CI that fails the harness cell with a named
  culprit instead of holding it until the job limit. Where no thread can be
  spawned (wasm32-wasip1) the run goes unwatched, with a warning.
- **A crash of the harness** (a fault in native code or the runtime) ends the
  process as before, but first the log gets the signal and the address, the
  cases not finished, the seed and the stack of the crashed thread
  (`coil-test/src/crash.rs`; not on Windows and wasm, nor with
  `--wall-timeout 0`: the watchdog thread prints it). The stack ends at the first
  frame of generated code. CI's harness builds keep function names for it.
- **Leak smoke** (CI's `harness` leak-smoke cell) runs `-j 1` with
  `MALLOC_ARENA_MAX=1` under `scripts/test_corpora.py --limit-as-kb` (the
  code size plus 320 MiB), on `--engine mir` with `COIL_NO_FIBERS=1`: one
  malloc arena, and no fiber stacks reserving address space with nothing
  behind it.
- **Collection.** Cases run with the same class / static word maps and the
  same runtime roots as `coil <file>` (`coil_host::thread_program`), so a
  `collect()` in a test runs the production cycle collector.
- Cases that call `thread::spawn` put their jobs on the same reactor.
- **Cases never nest.** A queued case sits in the reactor's own case queue
  (`Reactor::submit_test`), which only an idle worker drains, after every
  thread job. A join, a task scheduler's idle help, a spare thread or the
  runner's wait between files run thread jobs only: a case may block in a
  host wait (`recv`, `lock`) for a thread it spawned, and one nested under
  another executor's wait held that executor. Those waits also run queued
  jobs on spare threads (`Reactor::help_off_stack`), since the thread a
  worker waits for is queued on that worker's own deque. Before both, every
  executor could end up waiting under a case whose thread nobody ran: the
  GC-stress cells wedged past the 60-minute job limit (2026-10-27/28).

## Corpora in parallel

`tests/` holds one corpus per part of the language (`tests/README.md`).
`scripts/test_corpora.py` runs each corpus as its own `coil test` process,
largest first, several at once, and prints one line per corpus plus the
failing files' output:

```bash
scripts/test_corpora.py -- --root examples/src --root ../coil-stdlib/src
scripts/test_corpora.py patterns traits -- -O 0
scripts/test_corpora.py --shard 2/3 --no-build -- …   # every 3rd corpus from the 2nd
```

It builds `coil` / `coil-test` first (`--release` for the release build;
cargo's cache makes that a no-op when nothing changed). `--bin DIR` uses
binaries already built, `--harness PATH` runs a `coil-test` directly (the
rc-check build), `--limit-as-kb N` caps each process's address space like
`ulimit -v` (the leak smoke, `-j 1` per process). `--timeout S` (default
1800) kills a corpus process still running after `S` seconds and reports it
as timed out: the backstop behind `coil test --wall-timeout` for a wedge
outside a case. Logs land in `target/corpora/<corpus>.log`; CI uploads them
when a cell fails or is cut off by its job limit.

CI builds the binaries once per build (`scripts/ci_harness_build.sh debug|release|rc-check`)
and runs each setting as its own `harness` cell (`scripts/ci_harness.sh VARIANT`, which
also says what each cell runs; both scripts work locally once `harness-bin/` holds a build).
The `debug` build is the `ci-debug` profile (`Cargo.toml`): debug assertions, overflow
checks and the per-pass MIR verifier of a debug build, at opt-level 1, so the corpus runs
in a fraction of an unoptimized build's time. The same corpus must pass in debug and
release, so a build-mode difference (optimizer, overflow checks, debug assertions) fails
one of them.

Every pull request runs `.github/workflows/ci.yml`: on Linux the `default` cell in debug
and the `default`, `O0`, `leak-smoke`, `native` and `mir` cells in release; on Windows the
`default` cell (once the PR is out of draft). The specialised cells run from
`.github/workflows/ci-extended.yml`, only when asked: the label `ci:extended` on a pull
request, Actions > CI extended > Run workflow on any branch, or nightly on main. That is
`rc-check` (Linux, and macOS with `ci:macos` too), `rc-check-gc`, `rc-check-arena`, `auto-par`, `mir-opt`, `mir-verify`,
`mir-parked`, `clone-budget-0`, `memory-arena`, `memory-gc`, debug `O0` and `leak-smoke`, and the corpus-wide Rust
tests on Windows. macOS (the workspace suite and the `default` cell in debug and release)
runs there too, only when asked: the label `ci:macos` or the `macos` input of Run workflow
(macOS runners are capped, and queued jobs held runs for hours).

### Configuration cells and known failures

Some cells run the corpus under a configuration the default run never
reaches. Each has a name, which `// @xfail` and `// @skip` header lines
refer to; a `coil test` cell passes it as `--cell NAME`. A cell that is
several at once passes a comma-separated list (`--cell rc-check,memory-gc`):
every name's `// @skip` lines apply, and the first name a file's
`// @xfail` line lists decides its verdict:

| Cell | Flags (after `scripts/test_corpora.py --release --`) | What it reaches |
|------|-------------------------------------------------------|-----------------|
| `clone-budget-0` | `--engine native --clone-budget 0 --cell clone-budget-0 …`, then `--engine mir` | shared generic bodies: no per-type clone is made, so every generic call passes dictionaries and boxed words |
| `mir-verify` | `COIL_MIR_VERIFY=1` with `--engine native --cell mir-verify …`, then `--engine mir` (and on the `mir-opt` cell's `-O 1 2 3 s` runs) | the MIR verifier on every body as lowered and after each pass, in a release build |
| `leak-smoke` | `MALLOC_ARENA_MAX=1 COIL_NO_FIBERS=1`, `-j 1 --limit-as-kb <code size + 320 MiB> -- --engine mir --cell leak-smoke …` | a leak or runaway growth hits the address-space cap; a file that needs more on purpose says `// @skip leak-smoke <why>` |
| `auto-par` | `scripts/auto_par_diff.py --release -- …` (its own script, not `coil test`) | auto-par on against off: every program with a `main`, both ways, on 8 workers |
| `rc-check` | the `rc-check` build of `coil-test` (`--harness`), `--engine native --cell rc-check …`, then `-O 0`, a code image, `--engine mir` and parked frames | the cycle collector at every safepoint, after `Heap::rc_check`: no heap word names a freed object, no count is below the heap words that own it |
| `rc-check-gc`, `rc-check-arena` | the `rc-check` build of `coil-test`, `--engine native --memory gc --cell rc-check,memory-gc …` (or `--memory arena --cell rc-check,memory-arena`) | `Heap::rc_check` after each tracing sweep (the collector after every 64 KiB allocated) and at each region's exit: no object names one the strategy freed; files skipped in `rc-check` or in the strategy's own cell are skipped here too |
| `memory-arena` | `--engine native --memory arena --cell memory-arena …`, then `--engine mir` | a program of the `Arena` strategy: only resource objects counted, the rest freed at heap end; a file about counting (weaks, frees, the cycle collector) says why on `// @skip memory-arena <why>` |
| `memory-gc` | `--engine native --memory gc --cell memory-gc …`, then `--engine mir` | a program of the `MarkSweep` strategy: only resource objects counted, the rest freed by the tracing collector, which reads stacks conservatively; a file about counting (weaks clearing at a given collect, memory given back at once, the cycle collector) says why on `// @skip memory-gc <why>` |
| `coil-runtime` | `scripts/coil_runtime_parity.py target/release/coil tests examples -- …` (its own script; `coil-runtime-1` to `-4` in CI, a quarter each) | every program packaged with `--runtime coil` and with `--runtime rust`: same output, exit status and files |

```bash
scripts/test_corpora.py --release -- --engine native --clone-budget 0 --cell clone-budget-0 \
  --allow-read --allow-write --allow-net --allow-env --root examples/src --root .deps/coil-stdlib/src
```

`--clone-budget` is one of the grant and limit flags, so `coil test` passes
it to every file's compile. A file's own `// @flags --clone-budget N` replaces
the run's value for that file (capabilities and lists add up; a limit given
in the header wins).

**`COIL_MIR_VERIFY=1`** (any value but `0`) makes the compiler check every
body with `MirFunc::verify` and `verify_dominance` as an engine gets it from
lowering, after each pass of `optimize_mir`, and after reference count insertion
(dominance only). Debug builds already check after each pass; release builds do
only under the variable, at about 1% of the corpus time (95.3 s against
96.3 s of CPU on native, 2026-11-10). It works for any command that
compiles (`coil`, `coil compile`, `coil test`):

```bash
COIL_MIR_VERIFY=1 scripts/test_corpora.py --release -- --engine native \
  --allow-read --allow-write --allow-net --allow-env --root examples/src --root .deps/coil-stdlib/src
```

A violation is a compiler bug and panics: `MIR verify failed after licm in
main: value v7 defined twice`, then, from the harness, `note: the compiler
panicked while compiling tests/…coil`. A release build aborts on a panic,
so that corpus's process ends there (`no summary` in `test_corpora.py`,
with the panic at the end of its log). An `// @xfail` line cannot list
such a file, since the run does not survive it: fix the pass, or file the
issue and keep the file out with `// @skip mir-verify #<issue> <why>`
(the `mir-verify` and `mir-opt` runs pass `--cell mir-verify`; no file
needs the line today).

**`auto-par`: on against off.** The rule is that a program's stdout,
stderr and exit code with automatic fork-join are those of
`--auto-par off` ([auto-par](auto-par.md)). `tests/auto_par_cli.rs` checks
it on a handful of programs written for it; `scripts/auto_par_diff.py`
checks it on every file with a `fn main` under `tests/` (not
`compile_fail/`), `examples/*.coil` and `examples/perf/*.coil`:

```bash
scripts/auto_par_diff.py --release -- --allow-read --allow-write --allow-net --allow-env \
  --root examples/src --root .deps/coil-stdlib/src
scripts/auto_par_diff.py --release --engine native tests/codegen examples/perf/fib.coil -- …
```

Each program is its own `coil <file>` process, once with `--auto-par off`
and once with `on` per engine (`--engine native|mir`, default both), with
`--contracts all --fold-calls off --no-build-cache` (a call folded at
compile time never forks), the flags after `--`, the file's own
`// @flags`, and `COIL_MAX_WORKER_THREADS=8` (`--workers N`), which
overrides the one worker cargo's environment sets. `-p N` programs run at
once and `--timeout S` (120) bounds one run. When the two ways differ, the
sequential run is repeated twice to tell a bug from a program that does
not print the same thing every time:

| Verdict | Meaning | Fails the run |
|---------|---------|---------------|
| `same` | equal both ways on every engine (a program refused the same way both times counts) | no |
| `differs` | `off` three times the same, `on` different: an auto-par bug. File it, then list the file with `// @xfail auto-par #<issue> <why>` | yes |
| `unstable` | two of the `--auto-par off` runs differ: the output depends on time or scheduling. Add `// @skip auto-par <why>` | yes |
| `timed out` | a run went past `--timeout` | yes |
| `xfail` | listed, and it differs | no |
| `fixed` | listed, and the same both ways: remove the line | yes |
| `skip` | `// @skip auto-par`, or a `// @needs` the platform lacks | no |

About 30 of the 840 programs compile to different code with auto-par on
(the perf benches and `tests/codegen` mostly); the rest are the same
program twice. The six skipped today are perf benches that print
nanoseconds (`grep -rn '@skip auto-par' examples tests`).

**Known failures.** A file that fails in a cell for a filed bug says so in
its header, one line per cell:

```coil
// @xfail clone-budget-0 #2510 E0801 (callee-arity): a generic rest parameter has no shared-body path
```

The first word is the cell, and the rest must name an issue (`#N`); a line
without one fails the file. The line does nothing in a run without
`--cell`, or with another cell's name. In its cell the file **must fail**
(not compile, or have a failing case):

| The file | Verdict in its cell |
|----------|---------------------|
| fails | not counted as a failure; its passing cases still count. `-v` lists it as `xfail`, the summary says ``N known failures (`// @xfail`)`` and `test_corpora.py` adds `N known` to the corpus line |
| passes | fails: ``passes, but `// @xfail …` lists it as a known failure: remove that line``. The list can only shrink |

So a cell fails on a new failure and on a fixed one. The verdict is per
file (`runner::known_failure`, applied in `finish_file`); `--json` carries
the reason in the file event's `xfail` and the count in the summary's
`known_failures`. Files under `compile_fail/` ignore the line. A failure
the runner does not survive (a crash of the process, a case past
`--wall-timeout`) cannot be listed this way: fix it, or keep the file out
of the cell until it is.

To list a new failure: file the issue with a minimal repro, then add the
line to every file that fails for it. `grep -rn '@xfail' tests` is the list.

**Skipped files.** `// @skip <cell> <why>` keeps a file out of a cell: it
is not compiled or run there, and the summary counts it (`N skipped
(`// @skip`)`, `skipped` under `--json`). It is for what `@xfail` cannot
hold: a failure that ends the process or never returns, and (in the
`auto-par` cell) output that is not the same twice. The reason is
required; give the issue number when there is one. A skipped file is no
longer watched in that cell, so prefer `@xfail` wherever the run survives.

On four cores the whole corpus takes ~14 s this way against ~31 s for one
`coil test` process on a release build (2026-10-15).

## Register spills

Values that do not fit the registers where they are live go to spill
slots: the register allocator stores them (a spill) and loads them back
(a reload). In a hot loop each one is a memory access per iteration, and
several regressions were only this (#3115, #3290, #3293). The counts are
static, one per instruction, so they are the same on any machine and need
no benchmark host.

`coil_native::jit_counting_spills` compiles with Cranelift's disassembly on
and counts, per function, the stores to and loads from spill slots
(`count_spill_moves`: Cranelift prints a slot access as
`<offset:1>+N(%rsp)`, and a spill slot's `N` is past the function's own
stack slots).
Only x86-64 System V hosts count (`coil_native::spills_counted`): another
ABI saves other registers across calls, so its counts differ.

- **`coil dissect --spills`** lists each function that spills, the most
  first (`--fn` filters).
- **`// @spills <fn> <most>`** in a test file's header fails the file when
  body `<fn>` has more than `<most>` spills and reloads together
  (`runner::declared_spill_budgets`, `spill_budget_failure`). It is checked
  on `--engine native` at the default level and memory strategy and
  without `--cell`, since those settings change the code. A budget is the
  absence check AGENTS.md allows where the optimization is the point, not a
  pin of the emitted code: give the most the loop may take.
- **`COIL_NATIVE_SPILLS=<file>`** appends a line per function that spills
  (file, function, spills, reloads) for every file `coil test` compiles. CI's
  release `native` harness cell writes `target/spills.tsv`, uploads it as
  the `spills` artifact and runs `scripts/spill_report.py` against the last
  green main run's: totals and the functions that changed, in the job
  summary. The report is advisory; only `@spills` budgets fail. A run with
  `COIL_CODE_IMAGE_CHECK` counts nothing.

## Coverage

`coil test --coverage` reports line coverage of the project's own sources and
writes an lcov tracefile (default `target/coverage/lcov.info`,
`--coverage-out FILE`); `--coverage-per-test FILE` also writes which lines each
test case hit (JSON: `{"tests":[{"file","name","lines":{"src/a.coil":[3,4]}}]}`).

```text
test result: ok. 721 passed; 0 failed; 721 total

 57.1%      4/7      src/mathx.coil
 57.1%      4/7      total
coverage: lcov written to target/coverage/lcov.info
```

- **Probes.** A coverage build's captured bodies get a `Probe` per source location
  in every block that runs it (`mir::coverage`), on either engine, and `coil_native_probe`
  counts it. Test jobs (`TestJob::coverage`) return the counts in `TestReport::hits`.
  Threads a case spawns count too, except with `--engine`. A build without coverage has no probes, so
  it costs nothing.
- **Lines.** Each probe's `DebugLoc` start gives its line (a statement's first
  line). A line is coverable when some op carries it; counts are
  summed over every test program that contains it.
- **What counts.** Sources under the current directory, outside `.deps/`.
  Test case bodies are left out unless the line also has code elsewhere, so
  a helper inlined into a test still counts.
- **Never-called code.** A coverage compile sets
  `Pipeline::set_keep_fns_in`: every function compiled from a project file is
  a tree-shake root, so an unused function is emitted and reports as uncovered
  instead of vanishing. Generic functions never instantiated have no code and
  do not appear.
- **Opt level.** Coverage runs at the tests' profile (default `dev`, Standard) with full debug info whatever the profile. Rewrites (HIR inlining) can still move a few lines: on the repo suite -O2 reports 8 of
  1326 lines uncovered that `-O0` covers.

## Mutation testing

`coil mutate` (re-execs `coil-test mutate`) changes project sources one small
edit at a time and checks that some test notices. It reuses the runner: same
test root, `-O`, `--root`, grants, `--seed`, `-j`. It always runs on the interpreter
(`Engine::Mir`, whatever the options say): only that engine charges the step budget.

```text
$ coil mutate --root src
mutate: baseline run
running 1 file (seed 0x…, 4 jobs)

mutate: 8 mutants in 1 file (4 covered, 4 jobs)
survived    src/mathx.coil:2  `<` → `<=`  [boundary]
…

survived (no test fails with these edits):
    survived    src/mathx.coil:2  `<` → `<=`  [boundary]
    …

mutation score: 50.0% (2 killed, 0 timed out, 2 survived; 0 unviable, 4 without coverage)
```

Like `coil test`, the baseline and the mutants each move a progress bar on a
terminal; only survivors print as they finish, and again in a list before
the score. `-v` / `--verbose` prints every mutant (`killed … (tests/clamp.coil:
clamps low)`, `no coverage …`) as it finishes.

1. **Baseline.** Run the suite once with line coverage, keeping each case's
   covered lines and step count (`TestReport::steps`). Any failure stops
   here: mutants need a green suite.
2. **Enumerate.** Parse each covered project source (not under the test
   root unless `--files` selects it) and list sites
   (`coil-test/src/mutate/sites.rs`). Test code (`test("…")`)
   is never mutated.

   | Operator | Change |
   |----------|--------|
   | `boundary` | `<` ↔ `<=`, `>` ↔ `>=` |
   | `negate` | `==` ↔ `!=` |
   | `arith` | `+` ↔ `-`, `*` ↔ `/`, `%` → `*` |
   | `logic` | `&&` ↔ `\|\|` |
   | `cond` | `if c` / `while c` → `!(c)` |
   | `bool` | `true` ↔ `false` |
   | `int` | `0` ↔ `1`, `n` → `n + 1` |

   Operator sites are found as the only operator token between the operand
   spans. `// coil:no-mutate` on a line skips its sites; on (or just above)
   a `fn` header it skips the function.
3. **Coverage.** A site maps to the nearest coverable line at or above it in
   the same outermost `fn` (a statement's code carries its first line). No
   case hits that line → `no coverage`, nothing runs.
4. **Build + run.** The patched text is an in-memory overlay
   (`Pipeline::set_file_text`, keyed by every spelling of the path: debug
   info keeps it as resolved, reads join it onto the current directory).
   Only test files with a covering case are recompiled, and only covering
   cases run, each with a step budget of `--timeout-factor` (10) × its
   baseline steps + 10 000. First failure → `killed`; budget exhausted →
   `timeout` (a kill); compile error → `unviable` (not scored).
   Before any mutant, each target file is compiled once with a broken
   overlay: if that still compiles, the overlay is not reaching the compiler
   and the run stops instead of reporting every mutant as survived.
5. **Isolation.** Each mutant runs in a child `coil-test __mutant-worker`
   (same flags; the job on stdin, the verdict on stdout), `-j` at a time.
   A mutant can crash the process (see the arithmetic row in
   [limitations](limitations.md)) or block outside the step budget (threads,
   host waits): a crash counts as `killed`, and `--wall-timeout` (60 s) kills
   a stuck worker as `timeout`.

Score = (killed + timeout) / (killed + timeout + survived). Results print in
source order whatever `-j` is.

| Flag | Effect |
|------|--------|
| `--files GLOB` | only sources whose path (relative to the current directory) matches (`*`, `**`, `?`; repeatable) |
| `--operators LIST` | subset of the operators above, comma-separated |
| `--timeout-factor N` | step budget multiplier |
| `--wall-timeout S` | per-mutant worker time limit |
| `--min-score P` | exit 1 below P percent |
| `--json` | NDJSON events on stdout instead of the text report (see [JSON events](#json-events)) |

On coil-stdlib (~2k mutants) a release `coil mutate -j 4` takes about five
minutes. Not yet: `--since REV` (changed lines only), statement deletion and
body replacement operators, dependency sources (`--include-deps`), and
compiling all of a file's mutants into one program (mutant schemata).

## JSON events

`coil test --json` and `coil mutate --json` print one JSON object per line on
stdout, flushed as it happens, instead of the text on stderr. Tools (spool)
render them. `--json` cannot be combined with `--log-json` / `--log-lsp`.

`coil test`:

| `event` | Fields |
|---------|--------|
| `start` | `files`, `seed` (`"0x…"`, `null` with `--no-shuffle`), `jobs` |
| `file` | `file`, `ok`, `passed`, `failed`, `message` (file-level verdict or `null`), `xfail` (why it is a known failure of the run's `--cell`, or `null`), `diagnostics` (compiler output or `null`), `cases`: `[{name, ok, timed_out, reason, output}]` (`output` only for failures or with `--show-output`) |
| `error` | `message` (harness error; the run then exits 1) |
| `summary` | `ok`, `passed`, `failed`, `total`, `known_failures`, `seed`, `coverage`: `null` or `{hit, total, lcov, files: [{file, hit, total}]}` |

Files are reported in start order, as in the text report.

`coil mutate` (the baseline run is silent):

| `event` | Fields |
|---------|--------|
| `baseline` | none (the baseline suite started) |
| `plan` | `mutants`, `files`, `covered`, `jobs` |
| `mutant` | `file`, `line`, `operator`, `from`, `to`, `status` (`killed`, `timed_out`, `survived`, `unviable`, `no_coverage`), `killed_by` |
| `error` | `message` |
| `summary` | `ok` (false below `--min-score`), `score` (`null` when nothing scored), `min_score`, `killed`, `timed_out`, `survived`, `unviable`, `no_coverage` |

## Compile

Each file compiles in memory with `Pipeline::set_include_tests(true)` at the
requested `-O` level (default Standard, same as `coil compile`). Nothing is
serialized to `.ccoil`, so test-only data never touches the archive format.

## Layout

| File | Role |
|------|------|
| `coil-test/src/args.rs` | argv (`--fail-fast`, `--seed`, `--no-shuffle`, `-j`, `--wall-timeout`, `--show-output`, `--coverage*`, `--no-doc-tests`, `--doc-tests-only`, `--cell`, `-O`, `--root`, host grants, `--log-*`; `mutate` flags) |
| `coil-test/src/watchdog.rs` | `--wall-timeout`: the cases in flight, the thread that ends a run with a stuck one |
| `parser/src/doc_examples.rs` | doc example rules: fences, hidden lines, the doc-test program, documented items |
| `coil-test/src/order.rs` | seeded file / case order |
| `machine/src/reactor.rs` | `TestJob` (incl. `step_budget`), `submit_test` / `run_test_here`, `TestHandle` |
| `coil-test/src/coverage.rs` | Location → line maps, summing, lcov / summary / per-test JSON |
| `coil-test/src/runner.rs` | discovery, per-file compile, per-case jobs, summary |
| `coil-test/src/mutate/` | `coil mutate`: sites, baseline / plan / report (`mod.rs`), per-mutant job and worker process (`job.rs`) |
| `coil-host/src/lib.rs` | `native_start`, `thread_program`, `execute_pipeline` |

Plan for parallel runs, coverage and mutation testing: the *coil-test:
Coverage, Parallel Runner & Mutation Testing* design doc.
