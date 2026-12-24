# Fuzzing

`scripts/fuzz/` holds two fuzzers that look for compiler and engine bugs no
hand-written test thought of. Neither needs anything beyond Python 3 and a
built `coil`.

| Script | Finds | Oracle |
|--------|-------|--------|
| `fuzz.py` (with `gen.py`, `reduce.py`) | wrong output, a wrong or missing panic, an ICE, a crash or a hang on a valid program | a Python model of the language, and every configuration agreeing with it |
| `mutate.py` | a Rust panic, a crash or a hang of `coil compile` / `coil fmt` on broken source | the compiler must end in a diagnostic or a successful compile |

## Program fuzzing

`gen.py` builds a random, well-typed program as a small AST. The AST prints
as Coil source and also runs on a model written in Python, which gives the
program's expected stdout and whether it panics, and with which message.
Only behaviour the language documents is modelled:

- `int` traps on overflow, `/` rounds toward zero, `%` takes the dividend's
  sign, a shift count outside `0..=63` traps, `**` traps on overflow;
- copy-on-write values: `let b = a` gives `b` its own `Vec` / class object, a
  callee's write to an object argument reaches the caller, a `mut` borrow
  shares, `use (…)` captures a copy, `for x in v` walks the value `v` had
  when the loop began;
- a plain assignment runs its right side before the place
  (`v[i()] = e()` calls `e` first); a compound one reads the place first;
- `Option`, `Result` with `raise` and `?`, a payload enum and `match` with
  and without `default`, tuples and tuple `let`, a class with methods, a
  trait with a bounded generic caller, a generic function, a generator in
  `for`, `if let`, `while let`, strings, `Vec<Vec<int>>`, lambdas and named
  functions as values, bounded recursion, `while` / `for` with `break` and
  `continue`.

Each run is cheap to model, so the generator discards a program whose model
run takes too long (a fuel limit) and draws another from the same seed.

`fuzz.py` runs every program under a set of configurations and compares
each with the model. The default set is `native-O2`, `native-O0`,
`native-O3`, `mir-O0` (`--mir`), `mir-O2`, `arena` (`--memory arena`) and
`gc` (`--memory gc`). Every `coil` run also has `COIL_MIR_VERIFY=1` (the MIR
verifier after each pass, about 1% slower) and `COIL_RC_LEAKS=1` (the leak
report at exit); `--no-run-checks` turns both off. A finding is any of:

- `ice`: a Rust panic, `internal compiler error`, `body without MIR`,
  `has no native code`, a MIR verifier violation;
- `rc-check`: the count check failed (a heap word names a freed object, or a
  count is below the heap words that own it);
- `leak`: the program ended cleanly and the leak report named objects no
  static reaches (grouped by kind). Not checked when the model panics: a
  panic may leave what it unwound past (a known gap, `memory.md`);
- `crash`: the program died on a signal; `timeout`;
- `reject`: a compile error on a program the generator meant to be valid
  (a generator bug, or a compiler gap: both are worth a look);
- `stdout differs`, `unexpected panic`, `missing panic`, `panic message
  differs`.

### Configurations

`--configs` takes configuration names and presets, comma separated:
`default` (the set above), `checks` (`default` and the checkers below,
each one more run of about what `native-O2` costs), `deep` (`checks`,
`native-O1`, `native-noinline`, `early-free-check` and the three main
`rc-check` configs) and `all`.

| Config | Runs | Checks |
|--------|------|--------|
| `native-O1`, `native-noinline` | `-O1`; `--fold-calls off --auto-par off` | other pass pipelines |
| `early-free-check` | `--early-free check` | a freed object still in use aborts |
| `code-image` | `COIL_CODE_IMAGE_CHECK=1` | native code through a code image, run from the copy (a code cache hit) |
| `mir-archive` | `--mir`, `COIL_MIR_ARCHIVE_CHECK=1` | every body through the MIR archive format comes back equal |
| `mir-parked` | `--mir`, `COIL_NO_FIBERS=1` | generators on frames parked on the heap, as on wasm |
| `clone-budget-0` | `--clone-budget 0` | generic calls through shared bodies |
| `auto-par-on` | `--auto-par on`, `COIL_MAX_WORKER_THREADS=4` | automatic fork-join agrees with the model |
| `rc-check`, `rc-check-O0`, `rc-check-mir` | the `rc-check` build of `coil-test` | the cycle collector and `Heap::rc_check` at every safepoint |
| `rc-check-parked`, `rc-check-gc`, `rc-check-arena` | the same with `COIL_NO_FIBERS=1 --engine mir`, `--memory gc`, `--memory arena` | the count check under the other strategies |
| `aot` | `coil package`, then the executable | the AOT path |

The `rc-check*` configs run `coil-test --json --show-output --cell rc-check
prog.coil`: a file without cases runs its `main` as one case, and the JSON
event carries its stdout and stderr. Build the harness first and pass it with
`--rc-check-bin` (the default is `target/rc-check/release/coil-test` when it
exists):

```sh
cargo build --release -p coil-test --features rc-check --target-dir target/rc-check
```

On generated programs a count-check run costs about what a JIT run does: they
keep few objects live, so the heap walk per safepoint is short. A config
holds its flags, its environment and its runner in `CONFIGS`; a generator
whose programs need host access gives `grants` (such as `["--allow-read"]`)
on the program or as `GRANTS` on its module, and only those runs get them.

```sh
# 400 programs on 4 workers, default configurations
python3 scripts/fuzz/fuzz.py --coil target/release/coil --seeds 0:400 -j 4

# ten minutes from a random start seed, every configuration
python3 scripts/fuzz/fuzz.py --coil target/release/coil --time 600 --configs all

# one seed, every configuration's result
python3 scripts/fuzz/fuzz.py --coil target/release/coil --replay 1234

# the program and the model's expectation
python3 scripts/fuzz/gen.py --seed 1234 --expect
```

Findings land in `--out` (default `fuzz-findings/`): `seed-N/prog.coil`,
`seed-N/finding.json` with what each failing configuration printed, and a
`summary.json` grouping seeds by signature (which configurations disagree,
and how). Unless `--no-reduce`, the first seed of each signature is reduced:
`reduce.py` removes functions and statements, unwraps blocks and replaces
expressions with literals or one of their operands, keeping an edit only when
the same configurations still disagree in the same way. It works on the AST,
so the model recomputes the expected output of every candidate, and
`seed-N/reduced.coil` with `reduced.expected` is a ready repro. Reduction
takes one to a few minutes per finding; finish by hand (a few lines usually
go) before filing.

The model is the part to suspect first when every configuration agrees with
each other and not with it: check the behaviour against the docs, and fix
the model (or file a docs gap) when the compiler is right.

### Adding to the generator

A new construct needs an AST node with `src()` (Coil text) and `ev()` (its
value on the model, raising `Panic(kind)` where Coil panics), and a place in
`Gen` that produces it in the right type. Keep constant operands away from
checks that become compile errors when folded (an out-of-range constant
index of a literal array is E0400, a constant shift count out of range is
E0131, a constant out of `0..=255` `as byte` is a compile error). Run a few
hundred seeds on `native-O0` first: anything every configuration rejects or
disagrees on is usually the generator.

## Front-end crash fuzzing

`mutate.py` takes `.coil` files from `tests/`, `examples/` and the stdlib,
applies one to three token-level edits (delete, duplicate, swap or replace a
token range, splice a range from another file, truncate) and runs
`coil compile -A` and `coil fmt --check` on the result.

```sh
python3 scripts/fuzz/mutate.py --coil target/release/coil --count 2000 -j 4
```

Each crash is written to `--out` (default `fuzz-findings/mutate/`) as
`mut-N.coil` with the command and its stderr beside it.

## Bugs found

| Issue | What |
|-------|------|
| [#3590](https://github.com/ardax-corp/coil-lang/issues/3590) | LICM moved a trapping op ahead of output and earlier traps in the loop |
| [#3591](https://github.com/ardax-corp/coil-lang/issues/3591) | a nested `if` expression whose branch ends in a `match` failed to parse |
| [#3592](https://github.com/ardax-corp/coil-lang/issues/3592) | `format("%v", Vec::new())`: E0801 with no location (now E0300 at the argument) |
| [#3594](https://github.com/ardax-corp/coil-lang/issues/3594) | an unused `(int, int)` parameter of an inlined callee with a loop that breaks: ICE at -O1 and above |
| [#3595](https://github.com/ardax-corp/coil-lang/issues/3595) | a trait call on an enum constructor in a match on a constant enum: ICE at -O0 |
