# compiler

Coil source to MIR, on the parser in [`syntax`](../syntax) and the MIR data in
[`mir`](../mir). It compiles functions of numbers, strings, enums
of those and control flow. A function with anything else in it is left out with
the reason, not reported as wrong, so it can run over any program.

```coil
use compiler::compile::compile;

let program = compile(source);
print(program.errors("main.coil") + program.report())?;
```

`compile_with(source, find)` takes the text of other modules from `find`, which
gets a path like `a/b`.

| Module | Does |
|--------|------|
| `compiler::load` | the program's file and the modules it names, parsed |
| `compiler::check` | names and types; errors with the codes and words of the Rust compiler |
| `compiler::constant` | values known when compiling: constants, and whether a loop can end |
| `compiler::build` | the typed tree (`compiler::hir`), with `while`, `+=` and `++` spelled out |
| `compiler::assigned` | reads of a local that has no value yet |
| `compiler::print` | the typed tree as `coil dissect --hir` prints it |
| `compiler::lower` | the typed tree to MIR, through `compiler::ssa`, which places the phis |
| `compiler::counts` | who owns each object: the reference counts |
| `compiler::tidy` | copies, phis of one value and empty blocks removed, numbers in order |
| `compiler::compile` | all of that |
| `compiler::splice` | puts compiled functions into the MIR another compiler made of the program |

## What it takes

Functions whose parameters, result and locals are `int`, `float`, `bool`,
`byte`, `string`, `()` or an enum of those, made of `let`, `const`, assignments,
arithmetic, joins, comparisons, `.len()` of a string, `.show()`, casts, calls of such functions, `if`, `while`, `for` over a range,
`match`, `if let`, `while let`, `?`, `??`, `break`, `continue` and `return`.

Functions, enums and constants may stand in other modules. A `const`, or a
`static let` that nothing writes, is its value where it is used. `test` blocks
are functions, `assert!` is what the macro of `tests` expands to, and `raise e`
is `return Err(e)`. A constant may stand below its first use, which the Rust
compiler refuses. The built-in modules (`string`, `io`) are not known yet: a
function that calls one is left out.

An enum is one of the program's or an `Option` or `Result`, with at most one
payload a case. It is two words everywhere, the payload and the tag, also as a
parameter and for `Option` of a number enum, where the Rust compiler makes an
object. `Option<string>`, `Result<(), string>` and `Result<string, string>` are
one word, with the case in the pointer. An enum whose cases have numbers (`Low = 3`) is its number. Guards,
`A | B` patterns, cases with named fields, generic enums and enums with a
`drop` are still refused. `tools/compare.py --why` counts what the corpus needs next.

The counts follow `docs/internals/memory.md`: a parameter is the caller's, a
result is given away with a count, and the last use lets go. What an unwinding
panic would release (`homestore`) is not written yet: it only matters to a
program that goes on after a panic.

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
enums as objects. Where there is no such body it is put beside it, as
`name$coil`, for our other functions to call. A program that leaves objects
behind where the Rust compiler's does not is a difference too: today those are the
three test files of `tests/strings` that go on after a panic.
MIR text is not compared: the Rust
compiler folds constants even at `-O 0`. `errors.py` compares the errors on the
`compile_fail` files; after a wrong import this compiler stops at that mistake,
without the ones that follow from it.

`tools/bench.py` times both compilers from source to MIR on generated programs.
Its numbers favour this one: the Rust compiler also checks classes, traits,
generics and effects, and compiles the runtime with every program.
