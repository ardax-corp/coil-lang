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
`gc` (`--memory gc`); `native-O1`, `native-noinline` (`--fold-calls off
--auto-par off`), `early-free-check` and `aot` (`coil package`, then run the
executable) are there to add with `--configs`. A finding is any of:

- `ice`: a Rust panic, `internal compiler error`, `body without MIR`,
  `has no native code`;
- `crash`: the program died on a signal; `timeout`;
- `reject`: a compile error on a program the generator meant to be valid
  (a generator bug, or a compiler gap: both are worth a look);
- `stdout differs`, `unexpected panic`, `missing panic`, `panic message
  differs`.

```sh
# 400 programs on 4 workers, default configurations
python3 scripts/fuzz/fuzz.py --coil target/release/coil --seeds 0:400 -j 4

# ten minutes from a random start seed, every configuration
python3 scripts/fuzz/fuzz.py --coil target/release/coil --time 600 \
    --configs native-O2,native-O0,native-O3,native-O1,mir-O0,mir-O2,arena,gc,aot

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
| [#3589](https://github.com/ardax-corp/coil-lang/issues/3589) | `[f(), 1].len()` never called `f` |
| [#3590](https://github.com/ardax-corp/coil-lang/issues/3590) | LICM moved a trapping op ahead of output and earlier traps in the loop |
| [#3591](https://github.com/ardax-corp/coil-lang/issues/3591) | a nested `if` expression whose branch ends in a `match` failed to parse |
| [#3592](https://github.com/ardax-corp/coil-lang/issues/3592) | `format("%v", Vec::new())`: E0801 with no location |
| [#3594](https://github.com/ardax-corp/coil-lang/issues/3594) | an unused `(int, int)` parameter of an inlined callee with a loop that breaks: ICE at -O1 and above |
| [#3595](https://github.com/ardax-corp/coil-lang/issues/3595) | a trait call on an enum constructor in a match on a constant enum: ICE at -O0 |
