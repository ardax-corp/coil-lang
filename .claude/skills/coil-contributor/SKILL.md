---
name: coil-contributor
description: >-
  Modify the coil compiler, MIR passes, native backend, MIR interpreter, runtime
  or language implementation in Rust. Use when changing parser/typechecker/HIR/MIR
  crates, adding host natives or language features, bumping the archive version,
  running poop, or when the user asks about coil internals or the compilation
  pipeline.
---

# coil contributor

coil is a Rust workspace: parse → HM typecheck → HIR (inlining + optimization passes) → MIR for every body → MIR passes → native code (Cranelift, JIT or AOT), or the MIR interpreter for compile-time code, `coil debug` and wasm. A `.ccoil` archive holds MIR and data.

Read [AGENTS.md](../../../AGENTS.md) for user preferences and global invariants — this skill covers **where to change code** and **verification**.

Use [coil-security](../coil-security/SKILL.md) when changing grants, archive trust, FFI, collection hashing or resource limits.

## Locate the failing stage

Start with a [focused regression](../coil-testing/SKILL.md) and a checkout
build. Use [coil-project](../coil-project/SKILL.md) for roots and helper
dispatch. Check the first stage that disagrees with the intended behavior.

| Observation | Next check |
|---|---|
| Syntax differs after expansion | `coil dissect` with `--ast` or `--expand`, then `parser/` or `comptime/` |
| Incorrect type or diagnostic | Compare a nearby positive and `compile_fail` case, then trace inference and reporting |
| Both engines produce a wrong result | Compare `--hir` and MIR with `--fn` at `-O0` and the failing level. Inspect shared runtime helpers too |
| Only one engine fails | Hold optimization fixed and compare lowering, call ABI and ownership in both engines |
| Source works and an archive fails | Compile to a fresh path with `--no-build-cache`, check archive read/write and runtime build ID |

## Workspace map

```
coil/
├── common/          # Value, archive (ARCHIVE_MAJOR/MINOR), host native table, StartupOp
├── parser/          # Pratt parser, AST
├── compiler/        # HM typechecker, HIR (src/hir/), MIR (src/mir/), codegen plan (src/codegen/), pipeline
├── machine/         # Runtime: driver, heap (counts, cycle collector), tasks, reactor, FFI, host natives, native ABI
├── coil-native/     # MIR to Cranelift: JIT, AOT objects
├── coil-mir-interp/ # MIR interpreter
├── coil-rt/         # libcoil.a, the Rust runtime `coil package --runtime rust` links (the default runtime is Coil: compiler/src/prelude/rt.coil)
├── coil-wasm/       # MIR to wasm for `coil package --target wasm32-wasip1`
├── coil-load/       # Static library for a host application that loads a .ccoil's compiled code
├── comptime/        # Compile-time evaluation, macros and their IO gate
├── coil-embed/      # Runner for packaged apps
├── coil-simd/       # Stable std::arch SIMD kernels (packed LA, bytes)
├── src/main.rs      # CLI: run, compile, test, debug, dissect
├── examples/        # Runnable .coil demos
├── tests/           # Integration .coil tests (coil test)
└── docs/            # Contributor internals (user docs: coil-website)
```

Pipeline detail: [docs/internals/pipeline.md](../../../docs/internals/pipeline.md).

## Change routing

| Task | Primary location |
|------|------------------|
| Syntax / grammar | `parser/` |
| Types / diagnostics | `compiler/src/typechecking/` |
| Optimizations | HIR passes in `compiler/src/hir/`, MIR passes in `compiler/src/mir/` (`specialize::optimize_mir`) |
| Codegen | `compiler/src/codegen/` (`emit_hir.rs` plan), `compiler/src/mir/from_hir.rs` |
| A new MIR op | `compiler/src/mir/` (`inst.rs`, `text.rs`, `archive.rs`), `coil-native/src/lib.rs`, `coil-mir-interp/src/exec.rs`: both engines |
| Runtime behaviour | `machine/` (`driver.rs`, `runtime.rs`, `native.rs` helpers) |
| Archive format | `common/src/archive.rs`, `compiler/src/mir/archive.rs` |
| Host natives / virtual modules | `compiler/` (resolve), `machine/` (HostInvoke) |
| CLI | `src/cli.rs`, `src/main.rs`, shared options in `coil-args/`, helper dispatch in `coil-cli/` and execution in `coil-host/` |
| Test harness and tools | `coil-test/`, `coil-doc/`, `coil-debug/`, `coil-dissect/`, `coil-fmt/`, `coil-lsp/` |

Single compilation path: HIR → MIR (`compiler/src/mir/from_hir.rs`, planned by `compiler/src/codegen/emit_hir.rs`). A body MIR cannot take is an internal error.

## Hard invariants (never skip)

1. **Archive version** — `ARCHIVE_MAJOR` / `ARCHIVE_MINOR` in `common/src/archive.rs`. An additive change bumps the minor; any other change to the format bumps the major (reset minor). Loaders accept the same major with archive minor ≤ runtime minor. A change to the MIR section's layout bumps `FORMAT` in `compiler/src/mir/archive.rs`; a reader takes the current format only and refuses any other. Follow `FORMAT` to the shared constant in `common/src/debug.rs`. Record changes in `docs/internals/archive-history.md`.
2. **Virtual module natives** — use `HostInvoke`, wired in `machine/`. Frozen ids are the `*_ID` consts in `common/src/host.rs`: never renumber them.
3. **MIR is what every engine runs** — a new op needs both engines, and they must agree: `coil test --engine native FILE` and `coil test --engine mir FILE`. No case-specific optimizations that only serve a bench (see AGENTS.md).
4. **New language features** — full HM integration + user-doc updates in [coil-website](https://github.com/ardax-corp/coil-website) (`src/content/docs/`) + internals here when needed + minimal runnable example. Prefer **method-based APIs** (`impl` methods on classes) over free functions for operations tied to a receiver type.

See [reference.md](reference.md) and `docs/internals/pipeline.md`.

## Verification checklist

Set `crate`, `filter`, `stdlib` (source root) and `file` for the change. Add project roots as needed. Before pushing run the focused checks below and follow the repository gates in AGENTS.md.

```bash
cargo build --release
cargo test -p "$crate" "$filter"                  # unit tests nearest the change
./target/release/coil test --root "$stdlib" "$file"   # .coil tests you added or changed
cargo clippy --workspace --lib --tests --bins -- -D warnings   # lint gate; Gc::payload_mut allows mut_from_ref
cargo build -p coil-fmt && ./target/debug/coil-fmt --check examples tests compiler/src/prelude comptime/tests
./scripts/poop_baseline.sh       # perf work only: before/after (CPU counters on `coil run` of an archive, JIT included)
```

Full-suite commands (what CI runs) are listed in AGENTS.md "Commands".

| Work type | Extra check |
|-----------|-------------|
| Runtime / alloc | valgrind memcheck on debug build |
| A new MIR op or pass | `coil test --engine mir FILE`, `scripts/mir_diff.py PATH` (every level and engine against raw MIR) |
| Perf | `./scripts/poop_baseline.sh` (precompiled `coil run` on mandelbrot/tak/nsieve/binary_trees). Build flagships with `--fold-calls off`, or call folding turns `main` into a constant. If an opt does not fire on them, add `examples/perf` hit benches and prove those: an identical flagship `.ccoil` is not a skip. Prefer alloc reduction. **No PGO.** |
| Debug info | `coil debug`, `coil dissect` |
| Formatting | `coil fmt` |
| Packaged apps | `coil package` links an AOT executable with the runtime written in Coil (`compiler/src/prelude/rt.coil`; `--runtime rust` links `libcoil.a`); `--no-aot` appends the compiled program to the `coil-embed` runner |

## Feature work workflow

1. Draft plan for large language changes (do not edit attached plan files during impl).
2. Parser + AST if syntax changes.
3. Typechecker — new types/constraints/diagnostics (`E####` in coil-website `src/content/docs/language/error-codes.md`).
4. Codegen — HIR lowering to MIR (`mir/from_hir.rs`); new optimizations go in HIR or MIR passes.
5. `machine/` for runtime behaviour; both engines for a new MIR op.
6. coil-website `src/content/docs/` (manual/language; generated API pages in `src/content/reference/`; routes `/docs/…`) + example in `examples/` or `tests/`.
7. Bump archive **minor** for an additive format change, **major** for any other.
8. Granular conventional commits; stage only related files.

## Virtual modules (compiler-provided)

Auto: `prelude`, `prelude::ops`, `prelude::math`.

Check `compiler/src/builtin_docs/` for signatures and `compiler/src/prelude/`
for embedded implementations (`task`, `process`, `signal`). Follow a sibling
native from its `common/src/host.rs` ID through typechecking, grant checks
and runtime dispatch. Update `///` docs and verify a focused caller. For a
gated API also test a missing grant. Keep userland dependencies such as
`math`, `io::sync` and `tests` in coil-stdlib.

Prefer compiler builtins over userland for core type machinery.

**API shape:** inherent and trait methods over free functions for type-tied ops (`map.insert(k, v)` not `insert(map, k, v)`). Virtual-module free fns are fine for host primitives (`io::read`); stdlib and new language surface should default to methods.

## Useful tools

| Tool | Use |
|------|-----|
| `coil dissect file.coil --fn pat` | MIR dump without running (`--hir`, `--effects`, `--ast`, `--expand`) |
| `coil debug file.coil -x script --batch` | Debugger, on the MIR interpreter (see coil-debug skill) |
| `coil fmt [--check] path` | Pretty-print `.coil` (AST; keeps `//` / `///` comments) |
| `poop` | Instruction/HW counter baselines |
| `valgrind` | Leaks, callgrind |
| `heaptrack` | Allocation tracing |

## Additional resources

- Engines: [docs/internals/native.md](../../../docs/internals/native.md), [docs/internals/mir-interp.md](../../../docs/internals/mir-interp.md)
- Debug tables: [docs/internals/debug-info.md](../../../docs/internals/debug-info.md)
- Crate/file detail: [reference.md](reference.md)
- Writing `.coil` programs: **coil-language** skill
