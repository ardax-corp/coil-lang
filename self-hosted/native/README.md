# native

Makes a machine code object of a program that [`link`](../link) made, with
[Armature](https://github.com/ardax-corp/armature) as the backend: no Cranelift and nothing of the
Rust compiler is in it. So far for x86-64 Linux, ahead of time only. There is no JIT yet, so
`run`, `test` and `debug` of `tools/coil.coil` stop with an error that says so.

- `native::program` makes the object: the program's functions, then those of the runtime they
  need, and the data. The runtime is `compiler/src/prelude/rt.coil`, as for the other engines,
  compiled by our own compiler (`native::runtime`).
- `native::body` turns a function's MIR into Armature's graph, `native::frame` says where its
  values are: up to `WORDS` words and `FLOATS` floats in registers across blocks, those worth most, and the
  others in the frame. `native::ranges` finds the arithmetic that cannot overflow, and
  `native::code` is what they write the graph with.
- `native::fast` has the short ways of what programs do most (an element, a push, a count, a
  new object), in Coil. `native::plain` compiles a function on plain numbers, which the runtime
  and the memory strategy are, and puts such a function in place where it is called.
- `native::hooks` has the functions of the program's memory strategy.
- `native::loops` and `native::vectors` make loops on vectors and searches in bytes.
- `native::edges` keeps values in their registers between blocks.
- `native::calls` has calls of C and by C, `native::start` the start of the program and its
  threads, `native::tables` the data the runtime reads, `native::names` the symbols.
- `native::runtimes` and `native::kept` keep the optimized runtime and its machine code in a folder.
- `native::driver` reads the command line of `tools/coil.coil`.

To make a program, with Armature beside this repository:

    coil package -A --root src --root ../link/src --root ../opt/src --root ../compiler/src \
        --root ../syntax/src --root ../mir/src --root ../../../armature/src \
        --root ../../../coil-stdlib/src -o build tools/build.coil
    ./build --root ../../../coil-stdlib/src --prelude ../../compiler/src/prelude --opt \
        hello.coil hello.o
    cc -o hello hello.o -lm

The flags are those of `link/tools/build.coil`. `--runtime DIR` keeps the runtime in DIR: the
first program makes it, which takes about a second, and each adds the machine code of what it is the first to
use. Empty DIR after a change to the compiler, the optimizer or this package. The
object is the same with and without it.

`tools/compare.py` builds the corpus as archives, which `coil run` runs, and as objects, runs
both, and compares what they print and how they end. The memory strategies are
`--memory gc|arena|none`.

What is missing:

- Other machines and systems, and the JIT.
- Debug information; a backtrace has the functions and lines, as the runtime keeps them.
- `coil test --coverage` and what else needs probes.
- A generator always has a stack of its own.
- `#[memory(MarkSweep)]` does not collect in one test of pressure (`tests/mem/marksweep_collect.coil`).
