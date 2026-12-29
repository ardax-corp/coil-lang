# compiler

Coil source to MIR, on the parser in [`syntax`](../syntax) and the MIR data in
[`mir`](../mir). It compiles functions of numbers, enums without heap data and
control flow. A function
with anything else in it is left out with the reason, not reported as wrong,
so it can run over any program.

```coil
use compiler::compile::compile;

let program = compile(source, 0);
if program.diagnostics.len() == 0 {
    print(program.report())?;
}
```

| Module | Does |
|--------|------|
| `compiler::check` | names and types; errors with the codes and words of the Rust compiler |
| `compiler::constant` | conditions known when compiling: whether a loop can end |
| `compiler::build` | the typed tree (`compiler::hir`), with `while`, `+=` and `++` spelled out |
| `compiler::print` | the typed tree as `coil dissect --hir` prints it |
| `compiler::lower` | the typed tree to MIR, through `compiler::ssa`, which places the phis |
| `compiler::tidy` | copies, phis of one value and empty blocks removed, numbers in order |
| `compiler::compile` | all of that |
| `compiler::splice` | puts compiled functions into the MIR another compiler made of the program |

## What it takes

Functions whose parameters, result and locals are `int`, `float`, `bool`,
`byte`, `()` or an enum of those, made of `let`, `const`, assignments,
arithmetic, casts, calls of such functions, `if`, `while`, `for` over a range,
`match`, `if let`, `while let`, `?`, `??`, `break`, `continue` and `return`.

An enum is one of the program's or an `Option` or `Result`, with at most one
payload a case. It is two words everywhere, the payload and the tag, also as a
parameter and for `Option` of a number enum, where the Rust compiler makes an
object. An enum whose cases have numbers (`Low = 3`) is its number. Guards,
`A | B` patterns, cases with named fields, generic enums and enums with a
`drop` are still refused. `tools/compare.py --why` counts what the corpus needs next.

A construct the checker does not know refuses its function (`Checker.refuse`),
and errors found in a refused function are dropped: they may come from what it
did not understand.

## Working on it

From this directory, with `coil-stdlib` beside `coil-lang`:

```sh
roots="--root src --root ../syntax/src --root ../mir/src --root ../../../coil-stdlib/src"
coil test tests $roots
coil --allow-read --allow-env $roots tools/dump.coil -- FILE.coil
cargo build --release -p coil
cargo build --release -p compiler --example mir_section --example compile_time
python3 tools/compare.py --every 10
python3 tools/errors.py
python3 tools/bench.py
```

`compare.py` gives the corpus to both compilers. The typed trees must be equal,
the verifier must take the MIR, and each program must print the same with that
MIR in place of the Rust compiler's. A function takes the place of the one
with the same parameters and result: of `name$words` where `name` takes its
enums as objects, and of none, with its callers, where there is no such body.
MIR text is not compared: the Rust
compiler folds constants even at `-O 0`. `errors.py` compares the errors on the
`compile_fail` files.

`tools/bench.py` times both compilers from source to MIR on generated programs.
Its numbers favour this one: the Rust compiler also checks classes, traits,
generics and effects, and compiles the runtime with every program.
