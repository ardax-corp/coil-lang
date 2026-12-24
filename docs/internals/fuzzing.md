# Fuzzing

`scripts/fuzz/` holds two fuzzers that look for compiler and engine bugs no
hand-written test thought of. Neither needs anything beyond Python 3 and a
built `coil`.

| Script | Finds | Oracle |
|--------|-------|--------|
| `fuzz.py` (with `gen.py`, `reduce.py`) | wrong output, a wrong or missing panic, an ICE, a crash or a hang on a valid program | a Python model of the language, and every configuration agreeing with it |
| `illtyped.py` (with `gen.py`) | an ill-typed program that compiles, or a type error reported at the wrong place or with expected and found swapped | the inserted statement is certainly ill-typed, and the error must name its line |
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

The core generator also makes generic functions (`fn f<T>`, `<T: Weigh>`,
`Box<T>`), a trait with default methods implemented for `int`, classes, a
generic class and used as `Vec<Weigh>` trait objects, a class holding a class
and a `Vec` of them, a payload enum with class, `Option` and `Vec` payloads,
nested patterns over them, and assignments to nested places
(`q.ps[i].x += e`).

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

### Generators

`--gen` picks the program generator:

| `--gen` | Module | Programs |
|---------|--------|----------|
| `core` (default) | `gen.py` | the constructs above |
| `data` | `gen_data.py` | `HashMap` (insert, remove, lookups, iteration in insertion order), string building, slicing and search, `float` and `float32` arithmetic and formatting (Rust `{:?}`), `Vec` sort, slices and growth. Carries the part of the stdlib it uses, so it needs no `--root` |
| `comptime` | `gen_comptime.py` | a `core` program whose pure functions are also called from `comptime f(…)` and `const C: int = f(…);`: compile-time evaluation must agree with the run |

`comptime` only calls functions that are pure by the compiler's static effect
summary (no output, no closures or generator values, no calls that return a
`Result`), so a `reject` with E0134 there is either a generator gap or an
effect summary that is wrong about a pure function. Non-`core` findings are
not reduced (`reduce.py` works on the `core` AST).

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

## Type error fuzzing

`illtyped.py` takes a `core` program, inserts one statement that is certainly
ill-typed (a string added to an `int`, a wrong argument count, an unknown name or
method, a non-`bool` condition, a wrong payload, …) after a random
statement of a function body, and compiles it. A finding is a program that
compiles, an error with the wrong code, or a parse error (E0001), an error whose location is
not the inserted line, or a mismatch whose `expected` and `found` are swapped.
Warnings are ignored.

```sh
python3 scripts/fuzz/illtyped.py --coil target/release/coil --seeds 0:600 -j 4
python3 scripts/fuzz/illtyped.py --coil target/release/coil --replay 17
```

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
| [#3607](https://github.com/ardax-corp/coil-lang/issues/3607) | a call with too many arguments to a function defined later went unreported |
| [#3608](https://github.com/ardax-corp/coil-lang/issues/3608) | a self-recursive call with a missing argument was not checked against the signature |
| [#3609](https://github.com/ardax-corp/coil-lang/issues/3609) | a `while` condition mismatch reported expected and found swapped |
| [#3610](https://github.com/ardax-corp/coil-lang/issues/3610) | a trait method on an enum receiver counted as unknown effects (E0134 in `const`) |
| [#3611](https://github.com/ardax-corp/coil-lang/issues/3611) | a local `Vec` returned inside a variant counted as a write to an argument |
| [#3617](https://github.com/ardax-corp/coil-lang/issues/3617) | an argument written by the callee was not pinned when a later argument kept it |
| [#3618](https://github.com/ardax-corp/coil-lang/issues/3618) | the count pair of a share's word was cancelled: a leak |
| [#3622](https://github.com/ardax-corp/coil-lang/issues/3622), [#3623](https://github.com/ardax-corp/coil-lang/issues/3623), [#3624](https://github.com/ardax-corp/coil-lang/issues/3624), [#3632](https://github.com/ardax-corp/coil-lang/issues/3632) | nested patterns: a binding in a constant match, nested niche payloads, a variant pattern on an `int` |
| [#3625](https://github.com/ardax-corp/coil-lang/issues/3625), [#3626](https://github.com/ardax-corp/coil-lang/issues/3626), [#3628](https://github.com/ardax-corp/coil-lang/issues/3628) | trait objects: a pack in dead code, compound elements of a literal, a pack sharing the class object |
| [#3627](https://github.com/ardax-corp/coil-lang/issues/3627), [#3631](https://github.com/ardax-corp/coil-lang/issues/3631), [#3637](https://github.com/ardax-corp/coil-lang/issues/3637) | generics: a body planned at another function's parameter type, arguments run out of order, a forward call's result never checked |
| [#3629](https://github.com/ardax-corp/coil-lang/issues/3629), [#3630](https://github.com/ardax-corp/coil-lang/issues/3630) | assignment to a nested place: the place read before the value, E0801 for a compound assignment ending a body |
| [#3633](https://github.com/ardax-corp/coil-lang/issues/3633) | a folded call that panics while compiling showed in the leak report |
| [#3642](https://github.com/ardax-corp/coil-lang/issues/3642) | a store whose value writes a call result's temp: the temp was read before it was bound (ICE) |
| [#3639](https://github.com/ardax-corp/coil-lang/issues/3639), [#3640](https://github.com/ardax-corp/coil-lang/issues/3640), [#3644](https://github.com/ardax-corp/coil-lang/issues/3644), [#3645](https://github.com/ardax-corp/coil-lang/issues/3645) | effects: a trait default method and a bounded generic instance counted as unknown, a fresh argument to a mutating parameter and a write into a fresh local's field object counted as mutate (E0134 in `const`) |
| [#3646](https://github.com/ardax-corp/coil-lang/issues/3646) | a `const` through a call the automatic region plan wraps: the region hooks were refused while compiling |
