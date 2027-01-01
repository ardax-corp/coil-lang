# link

Makes a program that runs, a `.ccoil` archive, of what [`compiler`](../compiler)
makes of its source. Nothing of the Rust compiler is in it: `coil run`
takes the archive as one of its own. (`coil package` takes only source.)

- `link::link` joins programs: it takes the functions that `main` reaches, gives
  each a number, points calls, literals, classes and statics at their numbers in
  the whole, and writes the function that runs first, which tells the runtime of the classes
  and makes the statics. A file of tests gets a `main` that runs them.
- `link::runtime` compiles the parts of the runtime that are in every program, from
  their Coil sources in `compiler/src/prelude`: how text is written, and the functions
  that count and free objects, or those a strategy has in their place.
- `link::memory` finds how the program's memory is managed: `#[memory(..)]` or
  `#[allocator(..)]` on its `main`, or `--memory` (`docs/internals/memory-strategy.md`).
  A strategy may be a class of the program (`#[memory_strategy(key)]`), whose functions
  then stand for the runtime's. It takes these attributes out of the source, since the
  compiler has no use for them, and puts spaces there so that all else keeps its place.
- `link::nofree` takes the counts out of a program under `NoFree`, and lets an object
  with a `drop` go where its function is plainly done with it.
- `link::exports` has the `extern fn`s of the program's file, which a host calls through
  the C ABI, and their signatures (`docs/internals/embedding.md`).
- `link::locals` has the names of locals for a debugger, and where in the source each is one.
- `link::probes` puts probes in the functions of some files, which count the lines that run
  (`link::link_counted`), and lists the lines of the functions that nothing calls.
- `link::archive` writes the archive, `ArchivedProgram` of `common/src/archive.rs`,
  and `link::bytes` the binary form it is in, that of rkyv 0.8.

A function the compiler refuses makes an error only where the program reaches it.

    coil compile -A --root src --root ../opt/src --root ../compiler/src \
        --root ../syntax/src --root ../mir/src --root ../../../coil-stdlib/src \
        tools/build.coil -o build.ccoil
    coil run -A build.ccoil -- --root ../../../coil-stdlib/src \
        --prelude ../../compiler/src/prelude hello.coil hello.ccoil
    coil run hello.ccoil

What the program may do is said with the flags of `coil` (`-A`, `--allow-net`, `--allow-dload m`),
and nothing is allowed without them; `--file-flags` takes the `// @flags` line of the file too.
`--memory` names a strategy as `coil --memory` does, for a program whose `main` and
`// @memory` line name none. `--opt` optimizes the program with [`opt`](../opt). With `--cases` a file of tests also
gets a function for each of them, as `coil test` has them: `coil run --test-case N` runs test N.

`tools/compare.py` builds the corpus with this and with the Rust compiler, runs
both, and compares what they print and leave behind. It also lists what the
compiler does not take yet, by how many programs need it, and checks that the
version of the archive and the names of the runtime's layout are those of the Rust
side.

`tools/libs.py` does the same for the repositories beside coil-lang, the packages here
and `examples/projects`, each with the roots of its `coil.toml`, and prints a line for each.

The compiler makes itself: `tools/itself.py` has it compile its own source, has the
result compile that source again, and checks that both are the same file.

What is missing:

- Locals of more than one word for a debugger.
- An `extern fn` cannot take or give an `extern struct` (`link::exports`); in the program
  itself they are taken, and the archive names the C functions and the structs.
- A strategy class whose functions use its static fields: the compiler refuses such a class.
- Under `NoFree`, the Rust compiler finds more objects that it can let go early. Those
  have their `drop` at the end here.
