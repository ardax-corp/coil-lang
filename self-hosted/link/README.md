# link

Makes a program that runs, a `.ccoil` archive, of what [`compiler`](../compiler)
makes of its source. Nothing of the Rust compiler is in it: `coil run` and
`coil package` take the archive as one of their own.

- `link::link` joins programs: it takes the functions that `main` reaches, gives
  each a number, points calls, literals, classes and statics at their numbers in
  the whole, and writes the function that runs first, which tells the runtime of the classes
  and makes the statics. A file of tests gets a `main` that runs them.
- `link::runtime` compiles the parts of the runtime that are in every program, from
  their Coil sources in `compiler/src/prelude`: how text is written, and the functions
  that count and free objects.
- `link::archive` writes the archive, `ArchivedProgram` of `common/src/archive.rs`,
  and `link::bytes` the binary form it is in, that of rkyv 0.8.

A function the compiler refuses makes an error only where the program reaches it.

    coil compile -A --root src --root ../opt/src --root ../compiler/src \
        --root ../syntax/src --root ../mir/src --root ../../../coil-stdlib/src \
        tools/build.coil -o build.ccoil
    coil run -A build.ccoil -- --root ../../../coil-stdlib/src \
        --prelude ../../compiler/src/prelude hello.coil hello.ccoil
    coil run hello.ccoil

`--opt` optimizes the program with [`opt`](../opt). With `--cases` a file of tests also
gets a function for each of them, as `coil test` has them: `coil run --test-case N` runs test N.

`tools/compare.py` builds the corpus with this and with the Rust compiler, runs
both, and compares what they print and leave behind. It also lists what the
compiler does not take yet, by how many programs need it, and checks that the
version of the archive and the names of the runtime's layout are those of the Rust
side.

The compiler makes itself: `tools/itself.py` has it compile its own source, has the
result compile that source again, and checks that both are the same file.

What is missing: generators, tasks and threads, functions for C, locals for a debugger, and
memory strategies other than counting.
