# coil — AGENTS

coil: statically typed `.coil` → typecheck → HIR (optimizations) → MIR (every body) → native code (Cranelift, JIT or AOT), or the MIR interpreter for compile-time code, `coil debug` and wasm. A `.ccoil` archive holds MIR and data.

| Need | Read |
|------|------|
| Write / edit `.coil` | `.claude/skills/coil-language` · [coil-website](https://github.com/ardax-corp/coil-website) `src/content/docs/` (`/docs/…`) |
| Project setup, imports, API lookup, grants | `.claude/skills/coil-project` |
| Regression tests, compile failures, engine comparisons | `.claude/skills/coil-testing` · `tests/README.md` |
| Generators, tasks, threads, Send errors | `.claude/skills/coil-concurrency` · `docs/internals/send-sync.md` |
| Security review, host grants, archive trust, FFI, HashDoS | `.claude/skills/coil-security` |
| Compiler, runtime, pipeline | `.claude/skills/coil-contributor` · `docs/internals/` |
| Hangs, panics, breakpoints | `.claude/skills/coil-debug` · `docs/internals/debugger.md` |
| Known gaps / workarounds | `docs/internals/limitations.md` |

Each skill starts at `SKILL.md`. Edit the sources under `.claude/skills/`.
The directory links under `.agents/skills/` expose the same skills to Codex.
Keep `coil` code blocks in `SKILL.md` runnable as standalone files. Check
them with `python3 scripts/check_skill_examples.py ../coil-stdlib/src`
using the matching toolkit on `PATH`. Put partial snippets in `reference.md`.

## Working agreement

- **Verify locally, let CI run the suites.** Before pushing: a release build, the tests nearest the change (`cargo test -p <crate> <filter>`, `coil test <file>.coil`), clippy and the fmt check below. Don't run the full workspace suite, the leak smoke or the rc-check cell locally as a gate; push and fix what CI reports.
- **Before push:** `cargo clippy --workspace --lib --tests --bins -- -D warnings` and `cargo build -p coil-fmt && ./target/debug/coil-fmt --check examples tests compiler/src/prelude comptime/tests` (CI's `fmt` job also checks every `compile_fail/*.coil` under `tests` except those whose `// @expected` line names E0001, E0125 or E0208, which are not valid or not parseable source, and `scripts/rep_matrix_known_wrong` when it exists; it also runs `python3 scripts/gen_rep_matrix.py --check`, since `tests/representation/` is generated).
- **Bug fixes:** the first commit adds a test that reproduces the issue, then the fix commits. Commit in small, granular steps (conventional commits, only related files staged); PRs are squash-merged.
- **Bugs found along the way:** don't widen the PR. File an issue in `ardax-corp/coil-lang` (search for duplicates first) with a minimal `.coil` repro, exact commands and output, expected vs actual, commit sha and a suspected cause; link it from the PR if related. Label engine bugs for triage: `vm` (the MIR interpreter and the runtime), `jit` (JIT runs, archive MIR sections) or `native` (the Cranelift backend in general, AOT `coil package`). Fix it in place only when the current change can't land without it.
- **PRs:** issues live on GitHub. Independent changes may go out as parallel PRs; stacked or conflicting ones one at a time. Merge your own PR once CI is green, except macOS jobs, which may still be queued (a macOS job that actually failed still needs a look). Cross-repo chains merge upstream first: coil-lang → coil-stdlib → libs → coil-website. A red check that is a known, already-filed flake does not block: comment naming the issue and merge.
- **Large features:** a long-lived `feature/<name>` branch with one PR per plan step; local verification gates the step PRs, and full CI runs on the final squash-merged PR into `main`. Draft a plan for large language changes and get it agreed before implementing.
- **Parallel work:** scoped sub-agents on disjoint modules are fine without asking.
- **Tests never pin emitted code** (hashes, goldens, exact MIR lines). Assert behaviour; op presence/absence checks only where the opt is the point.
- **Perf changes:** prove on a bench the rewrite changes. Flagships (`mandelbrot` / `tak` / `nsieve` / `binary_trees` / `fib`) must be built with `--fold-calls off`, or comptime call folding turns `main` into a constant. If an opt is sound but the flagship `.ccoil` are identical, add focused `examples/perf` hit benches and prove those; skip only on hit-bench wash/regress (rule: `docs/internals/optimization-roadmap.md`, "Hit-bench prove rule"). Use `--release` for benchmarks.

## Style and direction

- Aim for a regular language: one spelling per construct; no case-specific optimizations that only serve a bench.
- Runtime perf: alloc reduction, hot-loop tuning, bounds-check elimination.
- **Method-based APIs**: prefer inherent/`impl` methods over free functions for type-tied operations (stdlib, new language surface, codegen fixes). Virtual-module host primitives (`io::read`) stay free functions.
- Language features: full HM integration; update coil-website user docs (`src/content/docs/`) and `docs/internals/` here when needed; minimal runnable example.
- Prefer compiler virtual modules over userland for core runtime machinery; extracted features (regex, TLS, HTTP, collections) live in their own repos (`ardax-corp/coil-regex`, `coil-tls`, `coil-http`, `coil-stdlib`). Their demos, native builds and integration tests stay in those repos, not in coil-lang `compiler/tests` or CI.
- Prefer `.coil` language tests (`tests/<domain>/`, `coil test`) over Rust tests when coverage overlaps; remove duplicates.
- MIR / HIR inspection: `coil dissect` (`--fn`, `--hir`), not verbose debug-build dumps.
- `coil fmt`: preserve `//` and `///`; wrap long lines; trailing commas on multi-line lists.

## Invariants (do not break)

- **Archive version**: `common/src/archive.rs` (`ARCHIVE_MAJOR` / `ARCHIVE_MINOR`). An additive change bumps the minor; any other change to the format the major (reset minor). The MIR section has its own `FORMAT` in `compiler/src/mir/archive.rs`. Follow its constant to `common/src/debug.rs`. The reader accepts only the current section format. Older minors and the history of the major are in [docs/internals/archive-history.md](docs/internals/archive-history.md); a format change adds its entry there.
- **Virtual-module natives** via `HostInvoke`, wired in `machine/`. Frozen ids are the `*_ID` consts in `common/src/host.rs`: never renumber them. Dropped TLS/crypto/regex slots collapsed; virtual-time names stay as panic stubs so later ids do not move.
- **No PGO.** Removed (#301). Branch layout is heuristic. Do not revive `--pgo-*`, ingest, heat knobs, or `BranchProfile`.
- **Feature gates**: dissect `feature = "dissect"` (`compiler`), on helper binaries, not default `coil`; `rc-check` (`machine`, through `coil-test`) for count testing only. Release still builds `coil` / `coil-embed` in their own cargo invocation.
- **Lint**: `Gc::payload_mut` keeps `&self -> &mut T` and allows `clippy::mut_from_ref` on that method only.
- **MIR** is what every engine runs. New optimizations go in HIR or MIR passes. See `docs/internals/pipeline.md`.

Codegen / match: `.claude/skills/coil-contributor/reference.md`.

## Binaries

`cargo build` builds `coil` + `coil-debug` / `coil-dissect` / `coil-doc` / `coil-fmt` / `coil-lsp` / `coil-test` / `coil-verify` / `coil-embed`. `coil doc` re-execs `coil-doc` (docs/internals/coil-doc.md). `coil test` re-execs `coil-test` and `coil mutate` re-execs `coil-test mutate` (test-only features live there, never in `coil`). `coil-embed` is the JIT runner for packaged apps (`coil package --no-aot`).

## Commands (reference; CI runs these)

- Full suite: `cargo test --workspace --lib --tests --bins` (use `--lib --tests --bins`, not `--all-targets`: Criterion benches abort on test argv). CI runs its two corpus-wide tests, `hir_corpus` and `fmt_round_trip`, in a separate `test corpus` job. Default features are empty and the tooling crates unify `dissect` / `debugger`, so feature variants build the same thing; one run covers them.
- `.coil` corpus: `./target/debug/coil test` (or a path). `--engine native|mir`; `COIL_NO_FIBERS=1 --engine mir` runs generators and tasks on parked frames, as wasm does; `COIL_CODE_IMAGE_CHECK=1 --engine native` runs each program from a code image, as a code cache hit does.
- Configuration cells (`harness clone-budget-0` in opt-in CI): `scripts/test_corpora.py --release -- --engine native|mir --clone-budget 0 --cell clone-budget-0 <grants and roots>`. `--cell NAME` turns on the `// @xfail NAME #issue` header lines: a listed file must fail there, and fails the cell once it passes (`docs/internals/test-runner.md`, "Configuration cells and known failures").
- `COIL_MIR_VERIFY=1` (any command that compiles; opt-in CI's `harness mir-verify` and `mir-opt` cells): the MIR verifier on every body as lowered and after each MIR pass in a release build too, about 1% slower. A violation panics with the pass and the function. Debug builds verify after each pass without it.
- Auto-par on against off (opt-in CI's `harness auto-par`): `scripts/auto_par_diff.py --release -- <grants and roots>` runs every program with a `main` (corpus, `examples/`, `examples/perf/`) with `--auto-par on` and `off` on 8 workers and compares stdout, stderr and the exit code. `// @skip auto-par <why>` for output that depends on time or scheduling; `// @xfail auto-par #issue` for a filed difference.
- Leak smoke and the count check: `scripts/ci_harness.sh leak-smoke|rc-check` (leak smoke is `MALLOC_ARENA_MAX=1`, `-j 1 --limit-as-kb <code size + 256 MiB>`; rc-check is `coil-test` built with `--features rc-check --target-dir target/rc-check`, run with `--cell rc-check`: the cycle collector and `Heap::rc_check` at every safepoint, release only; `rc-check-gc` / `rc-check-arena` run it under `--memory gc` / `--memory arena`). `scripts/ci_harness_build.sh debug|release|rc-check` builds what a cell runs into `harness-bin/`.
- CI (`.github/workflows/ci.yml`, every PR and push to main): Linux `clippy`, `fmt`, `test` in three shards (`scripts/ci_test.sh 1|2|3`, the workspace suite without the two corpus-wide tests, then `BIN=./target/debug/coil ./examples/projects/run-tests.sh`), `test corpus`, `c abi (aarch64-linux, qemu)` (`common::c_abi` against `aarch64-linux-gnu-gcc` under `qemu-aarch64`), `test (release checks)`, `wasm`, `wasm codegen parity` (`scripts/wasm_codegen_parity.py`: each corpus file packaged for wasm32-wasip1 with `--include-tests`, compiled against interpreted under Node), and the `harness` cells (`scripts/test_corpora.py`): debug `default` (the `ci-debug` profile: debug assertions at opt-level 1); release `default`, `O0`, `leak-smoke`, `native` (`COIL_CODE_IMAGE_CHECK=1`, then `coil package` a hello world and `scripts/native_inventory.py --max refused=0 --max failed=0`), `mir` (`COIL_MIR_ARCHIVE_CHECK=1`: every body goes through the MIR archive format and must come back equal). `default` and `O0` also run `coil test --doc-tests-only -A` over `compiler/src/builtin_docs` and `compiler/src/prelude`. Windows (`clippy`, `test` in three shards, `harness default`) starts once clippy and fmt pass, on non-draft PRs. `ci ok` is the required check.
- Opt-in CI (`.github/workflows/ci-extended.yml`): PR label `ci:extended`, Actions > CI extended > Run workflow (any branch), or nightly on main runs `rc-check`, `rc-check-gc`, `rc-check-arena`, `auto-par`, `mir-opt`, `mir-parked`, `mir-verify`, `clone-budget-0`, `memory-arena`, `memory-gc`, `coil-runtime` (`--runtime coil` against the ordinary runtime, in quarters), debug `O0` / `leak-smoke` and the Windows corpus-wide tests; label `ci:macos` (or the `macos` input; never on its own) runs macOS. `.github/workflows/coil-runtime.yml` takes the same labels: the tests of `--runtime coil` and Spool on it, on Linux and Windows (`ci:extended`, nightly) and both kinds of Mac (`ci:macos`). Ask for `ci:extended` on a PR that touches refcounts / drop, auto-par, MIR passes or generic specialization. A PR into a `feature/**` branch gets only `native-platforms.yml` (`native (macos-latest)` and `native (windows-gnu)`: `scripts/native_platform_smoke.sh`, then `cargo test -p coil --test package_cli --test native_jit_cli`).
- wasm (CI's `wasm` job): `cargo clippy --target wasm32-wasip1 -p coil -- -D warnings`, `cargo build --release --target wasm32-wasip1 -p coil`, a `coil dissect` of a small program under Node 22 (`scripts/wasi_coil.mjs`), then `scripts/test_corpora.py --wasm target/wasm32-wasip1/release/coil.wasm -- --allow-read --allow-write --allow-net --allow-env --root examples/src --root .deps/coil-stdlib/src`. The target is `docs/internals/wasm.md`; its nesting limits are in `docs/internals/limitations.md`.
- Soft CPU baseline: `./scripts/poop_baseline.sh`.
- Under cargo the reactor runs one worker (`COIL_MAX_WORKER_THREADS=1` in `.cargo/config.toml`); override it when profiling auto-par.

## Stdlib

Userland stdlib is [coil-stdlib](https://github.com/ardax-corp/coil-stdlib). `coil.toml` module roots look for it at `./.deps/coil-stdlib/src` or `../coil-stdlib/src`; clone it to one of those. The `coil` CLI never reads `coil.toml` itself (spool turns it into flags); without spool pass `--root` yourself.

## Language facts agents get wrong

- Trait methods have two call spellings: `x.m()` and `Trait::m(x)` (the receiver first). Both resolve and lower the same way; a bare `m(x)` is not a trait call (E0153), also inside impl and trait default bodies (`docs/internals/static-trait-methods.md`).
- No C-style `for (init; cond; step)` (use `while` and `for x in`); length is `x.len()` only (`Length` is the trait a user type implements for it); `readonly` is a prefix on a value (`readonly e`, `readonly new C(...)`) and on a type (`readonly T`); `readonly class C` makes every instance immutable (`readonly C` is `C`, structural `==`).
- Regularity target: one ground-call convention, panic on OOB (not `-1` / no-op); `a[i]` stays type `T`. `Option`/`Result` use niche / two-slot / boxed by shape; arity-2 immediate products use two words `[a, b]` on direct calls (#302; MIR `Call` `dest_hi`, `Terminator::Return { hi }`).
