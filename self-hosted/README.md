# Coil in Coil

The parts of the toolchain that are written in Coil, on the branch
`feature/self-hosted`. Each directory is a package of its own.

- [`syntax`](syntax): lexer, parser, syntax tree and error text.
- [`mir`](mir): MIR, its binary form and its checks.
- [`compiler`](compiler): checker and lowering to MIR, for functions of
  numbers and control flow so far.
- [`opt`](opt): makes MIR faster.
- [`command`](command): what `coil` takes on its command line, its help and what shells complete.
- [`link`](link): makes programs that run, with nothing of the Rust compiler in
  them.
- [`native`](native): makes machine code of them with Armature, without
  Cranelift.

What still needs Rust, and in which order that goes, is in [without-rust.md](without-rust.md).

## Make it

    self-hosted/bootstrap.py
    target/self-hosted/coil run --root .deps/self-hosted/coil-stdlib/src examples/classes.coil

makes the command `coil` on x86-64 Linux with no Rust compiler. An earlier build of it makes the
new one; the first time that is the toolkit of the `edge` release, which only makes the compiler
that makes the result. The script has the revisions of Armature and coil-stdlib that this tree is
made with. With `--check` the result also makes itself and has to come out the same byte for byte.
It takes about two minutes on four cores, and with `--cache`, which keeps the code of functions
for the next time, one if most of them are the same.
It finds the runtime's text and keeps the runtime's code in the folders beside it, so neither
`--prelude` nor `--runtime` is needed.

    self-hosted/check.py

runs the tests of the packages, the corpus and the tests in `tests/cli`, which start `coil` as
someone in a shell does. `check.py cli tests/cli/run.coil` runs one file of those.
`known_failures.txt` has what fails in the corpus, and nothing else may. `self-hosted.yml` does all for each pull request here, and keeps
the compiler that it made with the run for a week.

    self-hosted/measure.py

compares the programs of `examples/perf` with those that the `edge` release makes of them, which
has Cranelift: the instructions they run, their size, and the time and memory of the compiler. It
says which are most behind, and in which functions. All of them take about 30 minutes on four
cores, and some named ones a few seconds each. `--coil a=… --coil b=…` compares two builds of our
own.
