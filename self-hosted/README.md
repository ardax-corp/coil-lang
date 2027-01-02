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
new one; the first time that is the [seed](#the-seed), which only makes the compiler that makes the
result. The script has the revisions of Armature and coil-stdlib that this tree is
made with. With `--check` the result also makes itself and has to come out the same byte for byte.
It takes about two minutes on four cores, and with `--cache`, which keeps the code of functions
for the next time, one if most of them are the same.
It finds the runtime's text and keeps the runtime's code in the folders beside it, so neither
`--prelude` nor `--runtime` is needed.

    self-hosted/check.py

runs the tests of the packages and the corpus with it. `known_failures.txt` has what fails in the
corpus, and nothing else may. `self-hosted.yml` does both for each pull request here, and keeps
the compiler that it made with the run for a week.

    self-hosted/measure.py

compares the programs of `examples/perf` with those that the `edge` release makes of them, which
has Cranelift: the instructions they run, their size, and the time and memory of the compiler. It
says which are most behind, and in which functions. All of them take about 30 minutes on four
cores, and some named ones a few seconds each. `--coil a=… --coil b=…` compares two builds of our
own.

## The seed

A clean build begins with a compiler that this one made: a release `bootstrap-vN`, which
`bootstrap.lock` names with its SHA-256. `bootstrap.py` checks the file each time before it runs
anything of it, and ends if it is another one or cannot be had. `--provenance`, which CI uses,
also asks GitHub whether `self-hosted-seed.yml` made it on the branch that the lock file names.
Only `--edge` begins with the toolkit that the Rust compiler made.

Without a network, name all three: `--seed COIL`, `--armature DIR` and `--stdlib DIR`.

A new seed is needed once the sources use something of the language that the old one does not
know, so add it to the compiler first and use it after the next seed:

1. Write the next name in `seed.txt` in a pull request. Once that is merged, the workflow makes the
   compiler with the seed that `bootstrap.lock` has until then, runs all its tests, packs it with
   `pack_seed.py` and releases it. `seed.json` in it tells what it was made from.
2. Put the name and the SHA-256, which the release's text has, into `bootstrap.lock` in a second
   pull request.

To go back, put the lines of the seed before there again. Releases of seeds stay, as older
commits need them.
