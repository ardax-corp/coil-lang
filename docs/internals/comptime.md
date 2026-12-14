# Comptime: code that runs while compiling

Coil runs code while it compiles in a few forms. All of them use one
compile-time host (`MacroHost`, installed by `comptime::install()`) that runs
MIR on the interpreter ([MIR interpreter](mir-interp.md)), the same limits and
the same IO grants. This page maps the forms and the stages and
links to the details, most of which are in [Macros](macros.md).

Design: the Claude Doc "Coil comptime: compile-time code with IO" (rev 11,
2026-10-20). It was built on the `feature/comptime` branch in 15 steps
(coil-lang#1809).

## Forms

| Written | Runs | Gives | Details |
|---------|------|-------|---------|
| `const X = f();` that does not fold | after codegen (`Pipeline::compute_consts`) | a value, restored from a heap snapshot | [Compile-time consts](macros.md#compile-time-consts) |
| `comptime e` | as a hidden const `__comptime_<offset>` | a value | [Compile-time expressions](macros.md#compile-time-expressions) |
| `comptime { … }` in an expression | as a hidden `fn __comptime_<offset>_body()` read by a hidden const | a value | [Compile-time expressions](macros.md#compile-time-expressions) |
| `comptime { … }` at the top level | in the expansion stage, before typechecking | `Code`: items that replace the block | [Compile-time blocks](macros.md#compile-time-blocks) |
| `comptime if COND { … } else …` | right after parsing (`target_gate::gate`) | the taken branch's items, spliced in | [Target gating](#target-gating) |
| `derive`, `attr`, `macro` | in the expansion stage | `Code` | [Macros](macros.md) |
| a pure `static let`, a pure call with constant arguments at `-O2`+ | silently, after codegen | a value, or the code unchanged | [Compile-time calls](macros.md#compile-time-calls) |

A macro reads the constant value of an argument with `Expr.int()`,
`float()`, `bool()` and `string()` ([The `macro` module](macros.md#the-macro-module)).
Generated code may declare macros and use them; they run in a later
expansion round ([Pipeline stage](macros.md#pipeline-stage)).

## Target gating

`comptime if` is decided by `compiler/src/target_gate.rs` in
`CachedAst::from_tree`, before anything else sees the tree: before
`lift_startup_consts`, macro expansion and module discovery, so an untaken
branch's `use` items never load a module. A condition is literals, calls of
the built-in `target` module, `==` `!=` `&&` `||` `!` and parentheses (E0156
otherwise); no interpreter runs. The taken branch's items replace the
`comptime if` in its `Program` or `Block` list; the rest are dropped. Every
other `target::f()` call in the file becomes the literal it names, and the
file's `use target…` items are removed (their local names are kept for
macro output: `CachedAst::parse_generated` gates each snippet with them, as
a macro's arguments are source text).

The facts are `HostGrants::target_facts()`: `TargetFacts::host()` (the
compiler's own `cfg!`) or `TargetFacts::for_triple` of `HostGrants::target`
(`coil package --target`), plus `HostGrants::defines` (`--define
NAME[=VALUE]`, a `HostGrantFlags` flag so a test's `// @flags` line can set
it). Both are part of `HostGrants`, so the build cache keys on them. `target`
is not a virtual module: nothing of it reaches the typechecker.

## Stages

1. Parse, then target gating (above). `comptime_expr::hoist` (from `const_fold::lift_startup_consts`)
   turns `comptime e` and value blocks into hidden consts.
2. Expansion rounds (`Pipeline::expand_user_macros`). Macro calls and
   top-level blocks are grouped into expansion programs, which are compiled by
   a sub-pipeline and run on the interpreter. Their output is spliced in, and the
   hoisting runs again on it. A round's output may hold more macro calls
   and macro declarations, so rounds repeat until nothing is pending (at most
   `MAX_ROUNDS`).
3. Typecheck and codegen of the whole program. A const initializer must be
   pure, or have IO its module was granted (E0134 otherwise). A const that
   only opens a process handle (`stdout()`, `declare(…)`) is computed at
   startup instead.
4. `compute_consts`. Every const runs in setup order on the interpreter. The values
   become one `RestoreSnapshot`, and pure calls are folded at `-O2`+. A
   const whose value exists only at run time (a function value, a handle)
   keeps its startup initializer.

The staging rule follows from step 2: a top-level block or a macro runs
before its own module is typechecked, so it can only use code from other
modules. A value block or `comptime e` runs in step 4 and may call its own
module's functions.

## Limits

| Tier | Steps | Heap | Time | On failure |
|------|-------|------|------|------------|
| Explicit (`const`, `comptime`, macros, blocks) | `--comptime-steps` (1B) | `--comptime-mem` (1024 MiB) | `--comptime-timeout` (300 s), checked at IO calls | an error that names the flag |
| Silent (pure `static let`, call folding) | 1M per call, 20M per module | the same | none | the code is left as written |

A folded call that runs out of the silent tier's steps also gets an
E0138 Info at the call (coil-lang#1918): `comptime <call>` would compute it,
at the cost of a longer build (the help gives the time it ran before it
stopped, a lower bound). A call that panics stays quiet, and calls inside a
`const` or `comptime` initializer are not fold sites: they are computed with
the initializer.

`--fold-calls off` (on `coil`, `coil compile`, `coil dissect` and
`coil test`) turns call folding off. Benchmarks build with it, since a
benchmark's `main` is often one pure call with constant arguments.

Details: [Compile-time host](macros.md#compile-time-host).

## IO

Compile-time code gets no IO by default. Each grant is a flag and may be
scoped to one module with `MODULE=`:

| Flag | Allows |
|------|--------|
| `--comptime-read PATH` | reading files under `PATH` |
| `--comptime-write PATH` | writing files under `PATH` (such an evaluation is never cached) |
| `--comptime-env NAME` | reading one environment variable |
| `--comptime-net HOST[:PORT]` | TCP connections to that host |

Results that did IO are kept in the result cache (`--comptime-cache`,
`--comptime-refresh`, `--comptime-offline`). A changed file read is a miss.
The environment, programs and the network are used again only on a miss or
on refresh. Details: [Compile-time IO](macros.md#compile-time-io) and
[Compile-time result cache](macros.md#compile-time-result-cache).

Download pins (`--comptime-pin`) are not built yet; see coil-lang#1755.

## Diagnostics

- E0134: a const or `comptime` could not be computed: an effect without a
  grant, a refused IO call, a panic, a limit, or (for `comptime` only) a
  value that exists only at run time (a function, a handle). The help says
  which.
- E0135 (info): `--comptime-refresh` got a different result than the cached
  one.
- Errors in a top-level block's body are reported in the user's file. A
  name declared in the same module gets help about staging.

## Tooling

- `coil lsp` replays compile-time IO from the result cache only
  (`CacheConfig::replay`). On a miss the environment, programs, the network
  and writes are refused, and the diagnostic says to build the project.
  Reads of granted files still run. Pass the editor the same `--comptime-*`
  flags as the build and start it in the same working directory, so it uses
  the same cache.
- `coil dissect --expand` prints the file after expansion. Each run of
  generated items starts with a comment naming the macro or block and its
  position. The hidden function and const of a `comptime` name the position
  of the `comptime` they came from.
- `--opt-stats` reports how many macro calls and blocks ran, how many reused
  a result, how many consts were computed (and how many came from the
  cache), how many pure calls were tried, and the wall time of each.
  `--opt-stats-json` gives the same numbers as `comptime_*` fields.

## Performance

Release build, 2026-10-21:

- A file with one top-level block that calls a generator module takes 244 ms
  cold and 109 ms with the block's program in the user cache.
- A file with one `assert!` takes 146 ms cold and 21 ms warm. Compiling the
  `assert!` provider costs about 115 ms per process, and loading it from
  disk takes under 2 ms.
- On a second build, a const that read the environment takes its value from
  the result cache and does not read the environment again.

## Supported cases

- A [unit-valued call or expression block](../../tests/comptime/comptime_unit_value.coil)
  runs at compile time and folds to `()`. A [panic](../../tests/comptime/compile_fail/comptime_unit_panics.coil)
  still fails compilation with E0134. A top-level block generates items and must return `Code`.
- A [block-bodied lambda can be called in place](../../tests/functions/lambda_called_in_place.coil),
  including when it captures locals or returns another closure.

## Known gaps

- Download pins (`--comptime-pin`, #1755) are unavailable.
- coil-lang#1810: folded string consts keep `\"` and `\\` undecoded. So
  `Expr.string()` only accepts a literal for now.
- A value block cannot be a statement that expands into several statements.
  It always gives one value.
- A macro is called by its bare name (`name!`). A path (`m::name!`) does not
  parse.
