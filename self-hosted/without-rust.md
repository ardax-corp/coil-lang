# Coil without Rust

What is left to do until the branch `feature/self-hosted` has no Rust in it, and in which order.
State at 000f7b0, on 2 January 2027.

Done is the heart of it: the compiler, the optimizer and the backend are in Coil, they compile
themselves (`bootstrap.py`), and the corpus passes on x86-64 Linux. What still needs Rust is what
stands around them.

## The rule

A part in Rust goes when what users have of it works without it, on each system that a release is
made for. Until then it stays, unchanged: `main` still ships it. What only served the Rust
compiler itself goes without a replacement.

## What is there

About 318,000 lines of our own, 53,000 of them tests, and 82,000 of Cranelift in `third_party`.

| In Rust | Lines | In Coil |
|---|---:|---|
| `parser`, `compiler`, `comptime` | 217,000 | `syntax`, `compiler`, `opt`, `mir`, `link`. Not there: fork-join of loops (`--auto-par`), `--fold-calls`, `--cow-report`, `compiler::verify`, the facts that the language server asks for |
| `coil-native`, `coil-runtime`, `coil-host`, `third_party` | 105,000 | `native`, for `package` on all desktop systems and `run` on x86-64 Linux |
| `coil-wasm`, `coil-wasm-interp` | 13,000 | nothing makes wasm. Code that runs while compiling has `compiler::run` |
| `src` (`coil`), `coil-args`, `coil-cli`, `reporting`, `common` | 23,000 | `command` and `native::driver` |
| `coil-test` | 7,000 | `native::suite`, `native::mutate`, on x86-64 Linux |
| `coil-debug` | 5,000 | `native::debugger`, on x86-64 Linux |
| `coil-dissect` | 500 | `native::dissect` |
| `coil-load`, `coil-embed` | 700 | `native::module`, `native::loader` with `compiler/src/prelude/load.coil` |
| `tests/*.rs` and the tests in the crates | 53,000 | the corpus in `tests/` and the tests of the packages here |
| spool's `coil-fmt`, `coil-doc`, `coil-lsp`, `coil-verify` | 20,000 | nothing. They are built on the crates `parser` and `compiler` of this repository |

spool and wire are in Coil. They only run `coil`, so they need its command line to stay as it is.

## The parts

Each is a row of pull requests into `feature/self-hosted`. A to C come one after the other, the
others can go beside them.

### A. The command line, on x86-64 Linux

`coil` takes what today's takes and answers the same.

1. (Done: [`command`](command).) A table of the commands and their flags, which parsing, `--help`, `completions` and the
   errors for a wrong flag come from. `coil FILE`, `--version`, and `fmt`, `doc`, `lsp`, `verify`
   and `wire`, which run the programs of those names.
2. (Done.) The profiles (`--release`, `--profile`, `-g`, `--contracts`). A program is optimized
   without asking, as today. Modules are first looked for in `src`.
3. (Done.) `--package`, `--dep`: the modules of each dependency by the name that the project gives
   it.
4. (Done.) What a tool reads: `--log-json`, `--log-lsp`, `--deny-warnings`, `test --json` with
   warnings, `builtin-docs`.
5. (Done.) `dissect`, with the text forms of our own.

Done when spool's tests pass with this `coil`, and `spool build`, `run`, `test` and `check` work
in a project with dependencies.

### B. `package`

1. (Done.) The C libraries of a program: `--link-static`, `--link-arg`, `--ffi-native`, `natives`.
2. (Done.) `--emit obj|lib|shared` for a program in C, with the header. `--target-cpu`, the link
   kits with lld, `targets`, a machine that a file describes, Android and iOS.
3. (Done.) The cache of compile-time results (`--comptime-cache`, `--comptime-offline`,
   `--comptime-refresh`).

Done when what `tests/package_cli.rs` and `tests/cross_target_cli.rs` check passes.

### C. Archives and hosts that load them

(Done.) `compile`, `run X.ccoil`, and the library that loads a module into a host
(`coil loader`, once `coil-load`), which spool's `kind = "module"` and wire's `coil.ccoil` need. An
archive has a format of our own: an image that only has to be put in memory. A release need not
carry the library: any `coil` writes it, for each target.

Checked with the tests in Rust of the command line (`tests/*_cli.rs`), which run the program that
`CARGO_BIN_EXE_coil` names: with the self-hosted `coil` there, all pass but those of what goes
without a replacement (below) and of gdb in a program that a host loaded (#3949).

### D. Other systems

`run`, `test`, `mutate` and `debug` on ARM Linux, macOS and Windows (#3914, #3929), then debug
information there (#3928). `bootstrap.py` has to work on each of them, as a release is built there.

### E. WebAssembly

`package --target wasm32-wasip1`, `-threads` and `wasm32-unknown-emscripten`, from the same MIR,
then `coil` itself as `coil.wasm`, which the playground of the website runs. The engine that runs
wasm inside the compiler (`--engine wasm`) goes: the compiler has its own machine for code that
runs while compiling, and a second answer to compare with comes from `-O0` and, until it is gone,
from the Rust compiler.

### F. The tools in spool

`coil-fmt` and `coil-doc` on `syntax`, then `coil-lsp` and `coil-verify` on `compiler`. The
parser has to keep comments for the first two. The corpus is their test: `fmt --check` of every
file says the same as today's.

### G. What the compiler does not do yet

Fork-join of loops and calls (`--auto-par`), calls with known arguments computed while compiling,
`--cow-report`, and the programs that run slower than through Cranelift (#3912). A cache of whole
programs, which makes the second run of one start at once (#3907).

### H. Tests and scripts

What a test in Rust checks and the corpus does not becomes a test in Coil: the command line is
run with the module `process`. `scripts/` and the CI cells run one compiler and no cargo. The
fuzzer compares `-O0` with the optimized program.

### I. The end

1. The release and `edge` are built by `bootstrap.py` from the pinned seed (#3927).
2. The crates, `third_party`, `Cargo.toml` and what in `scripts/` and `.github/` is for them go,
   in one pull request that only deletes.
3. `compiler/src/prelude` and `compiler/src/builtin_docs` move out of the crate, and the packages
   here to the top of the repository.
4. `AGENTS.md`, `docs/internals`, the skills and the website say what is there then.

## What goes without a replacement

- `--engine wasm` and the cells of CI that compare engines.
- `-O1`, `-O3`, `-Os` as levels of their own: there is optimized and not.
- `--opt-stats`, `--clone-budget`, `COIL_HIR_BISECT`, `COIL_MIR_VERIFY` (`native::bodies` always
  checks) and the unit tests of passes that no longer exist.
- `dissect --spills` and `--boxes`: the first counts for Cranelift, and the compiler here makes no
  boxes for lack of a layout.
- `--no-aot` and `--runner`, and with them `coil-embed`: a package that carries a compiler, for
  programs that had no native code. All have it now.
- `--check-native`: `--ffi-native` always looks for the file it names, and for its digest where
  one is pinned.
- `--include-tests`: `coil test` makes the programs of tests itself.
