# native

Makes a machine code object of a program that [`link`](../link) made, with
[Armature](https://github.com/ardax-corp/armature) as the backend: no Cranelift and nothing of the
Rust compiler is in it. `tools/coil.coil` is the command `coil`: `package` makes a program, `run` runs it
from memory, `debug` runs it so under a debugger, `test` runs files of tests so, and `mutate` tests
the tests.

- `native::program` makes the object: the program's functions, then those of the runtime they
  need, and the data. The runtime is `compiler/src/prelude/rt.coil`, as for the other engines,
  compiled by our own compiler (`native::runtime`).
- `native::body` turns a function's MIR into Armature's graph, `native::frame` says where its
  values are: up to `WORDS` words and `FLOATS` floats in registers across blocks, those worth most, and the
  others in the frame. `native::ranges` finds the arithmetic that cannot overflow, and
  `native::code` is what they write the graph with.
- `native::fast` has the short ways of what programs do most (an element, a push, a count, a
  new object, a lookup or an insert in a map), in Coil. `native::plain` compiles a function on plain numbers, which the runtime
  and the memory strategy are, and puts such a function in place where it is called.
- `native::values` makes the code that a function value carries, so that a call which gives all
  arguments enters it without the runtime.
- `native::constants` puts arrays of known numbers that nothing writes to among the data of the
  program, and small arrays of numbers that no one else sees in the frame. `native::buffers` reads
  and writes the cells of a `SharedBuffer` in place.
- `native::hooks` has the functions of the program's memory strategy.
- `native::loops` and `native::vectors` make loops on vectors and searches in bytes.
- `native::views` has a loop look at its arrays once, before it: where their elements are and
  how many. `native::homes` lets a loop keep to itself which objects it holds, and writes it down
  for the clean-up only on the way out with a panic.
- `native::turns` leaves out tests whose answer is known on the way there, and `native::cold` puts
  what seldom runs behind the rest. `native::edges` keeps values in their registers between
  blocks, and `native::shapes` puts operations in the order in which Armature makes one
  instruction of several.
- `native::bodies` checks a function and turns it into graphs, and `native::crew` does that, the
  passes and the machine code on several threads, and keeps the code.
- `native::calls` has calls of C and by C, `native::start` the start of the program and its
  threads, `native::tables` the data the runtime reads, `native::names` the symbols.
- `native::runtimes` and `native::kept` keep the optimized runtime and its machine code in a folder.
- `native::machine` is what the program is made for, `native::stubs` the machine code no graph can
  say, for each processor, and `native::conventions` how C functions get their arguments.
- `native::processor` is what the processor of `--target-cpu` can do beyond the plainest one.
- `native::linker` makes the command that links a program, with the C compiler of this machine or
  lld and a kit (`native::kits`). `native::host` makes what a program in C links or loads
  (`--emit obj|lib|shared`), with its header, and `native::natives` looks for C libraries.
- `native::out` is what they all write to: an object file, or an image of a program for memory.
- `native::debug` tells Armature's DWARF writer what the code came from. `native::trail` keeps
  the place in the source of each operation while `native::code` writes a graph, `native::places`
  carries the places through the passes, which know nothing of them, and `native::marked` makes
  the machine code and says where each place starts in it.
- `native::module` is the file of a compiled program (`.ccoil`), and `native::loader` makes the
  library that loads one into a program in C. `native::hosts` lists what a host may call.
- `native::jit` puts an image in memory and runs it. It needs no code but the C library's, and no
  compiler or linker on the machine that runs it. `native::system` is what differs between the
  systems there: pages, threads' stacks, libraries.
- `native::stops` lets a debugger stop a program: what the program calls before each operation, and
  the record each frame has of where it is and what its locals are. `native::watch` runs such a
  program in this process up to the next place to stop, `native::look` writes values as text,
  `native::session` has the breakpoints and what can be asked. `native::debugger` is the command
  `coil debug`, `native::repl` what somebody types to it, and `native::dap` what an editor says.
- `native::suite` is `coil test`, `native::children` the processes it works in,
  `native::headers` what the first lines of a file ask for, `native::order` the order of the
  tests. `native::contracts` writes tests of the contracts, `native::examples` finds the examples
  in docs. On Windows, which has no copies of a process, `native::work` tells a new one what to do
  and `native::carried` is a compiled program in a file, for it to take up.
- `native::coverage` adds up which lines the tests ran, from the probes that `link::probes` puts
  in a program and that count in memory all copies of the process share (`native::counters`).
- `native::mutate` is `coil mutate`, and `native::sites` finds what it changes in a source.
- `native::driver` makes of the command line, which [`command`](../command) reads, what
  `tools/coil.coil` does.

`../bootstrap.py` makes the command `coil` from all this, with the revision of Armature that it
names, and no Rust compiler. To make the smaller tool that writes an object, with that Armature
beside this repository:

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

`--jobs N` threads make the code of the program's functions from their MIR, one for each core
without the flag; the compiler up to MIR and the optimizer run on one, and with debug information
the graphs are made on one too. `--cache DIR` keeps that code in DIR, by
Armature's own cache, for the next time a function is the same. The object is the same with
any number of threads and with and without the folder. Change `PASSES` of `native::crew` with
its passes, and Armature's version changes with Armature. A function names others by their
place in the program, so one more function at the front makes most of them new.

The command itself makes and maps code, so it needs two more grants:

    coil package -A --allow-libc --allow-memory (the roots above) --root ../command/src \
        -o coil tools/coil.coil
    ./coil run --root ../../../coil-stdlib/src --prelude ../../compiler/src/prelude \
        --runtime DIR hello.coil -- its arguments

Without `--prelude` it takes the folder `prelude` beside itself, and then a folder `runtime`
there, if it is one, for `--runtime`. It makes faster code unless `-O0` says not to: its profiles
(`native::driver::settled`) become the flags `--opt`, `--contracts` and `-g 0` that the parts of
the compiler read.

`tools/compare.py` builds the corpus as archives, which `coil run` runs, and as objects, runs
both, and compares what they print and how they end. With `--jit COIL` it takes `COIL run`, the
command above, in place of the objects. The memory strategies are
`--memory gc|arena|none`. `--fold-calls off` leaves the calls with known arguments in an optimized
program, as a benchmark wants it.

## Debug information

`--strip-symbols none` puts debug information (DWARF) in the object of a program for Linux, as
`coil package` of the Rust compiler does; without it there is none, and the code is the same as
ever. gdb, `addr2line` and `objdump -l` then know the functions, files and lines, functions that
the optimizer put in place show as frames of their own, and the tables for the unwinder let a
debugger go up the stack. The runtime's functions have their names and nothing else.

gdb can print the locals of a program made with `-O0`: numbers and `bool` as they are, and
everything else as the word that it is. A value that takes more than one word is not there. In
faster code there are none.

    ./coil package --prelude ../../compiler/src/prelude --strip-symbols none -O0 hello.coil -o hello
    gdb -ex 'break hello.coil:3' -ex run -ex bt -ex 'info locals' hello

## `coil debug`

    ./coil debug --prelude ../../compiler/src/prelude hello.coil
    ./coil debug --prelude ../../compiler/src/prelude -x commands.txt --batch hello.coil

runs the program from memory under a debugger, with the commands and the output of today's
(`docs/internals/debugger.md`): `break` with conditions, `step`, `next`, `finish`, `stepi`, `bt`,
`info locals|registers|memory`, `print a.b[1]`, `list`, `disassemble`. It is not optimized, and
each operation first asks whether to stop, so it takes more time than `coil run`. The debugger and
the program take turns on one thread, each with a stack of its own. Other threads that the program
starts run on and do not stop.

With `--dap` and no file it is for an editor: it speaks the Debug Adapter Protocol over the standard
input and output, with the requests that today's answers.

It tells a few things otherwise than today's: a local is there from the line that makes it, a
value of more words is whole (`two = (1, 2.5)`), the cases of an enum in a field have their names,
and generic functions have locals. An object that the program let go of after its last use shows as
the number of its old address, as it does there.

## Tests

`./coil test` takes the flags above and those of today's `coil test`: `--seed`, `--no-shuffle`,
`-j` (files at a time, each on one thread), `--wall-timeout`, `--cell`, `--contract-runs`, `--no-doc-tests`, `--doc-tests-only`,
`--fail-fast`, `--show-output` and `--json`, whose output and order are the same for the same seed.
The process makes the runtime once. A copy of it (`fork`) compiles each file, and a copy of that
runs each test, so a crash ends one test and nothing is compiled or read twice. On Windows `coil`
is started anew for each instead: one for a file leaves the program in a file for those that run
its tests, and the runtime comes from the folder `runtime`.

`--coverage` says which lines of the project (the files below the current folder, but for
`.deps/`) the tests ran, and writes `target/coverage/lcov.info`; `--coverage-out FILE` writes
another file, and `--coverage-per-test FILE` the lines of each test as JSON. Each block of a
function gets one probe for each line it runs something of, before the optimizer, which then
leaves the function as it is: the count is of the source, not of what became of it, and such a
program is slower. Without the flag a program has no probes and is the same as before. The lines
of a function that nothing calls count as not run; those of a generic one that nothing uses, which
is not compiled, are where its statements begin (`native::unmade`). Threads count without a lock, so a line that several run at
once may show fewer times than it ran, but never none.

`./coil mutate [PATH]` runs the tests once with the lines counted, then changes the sources in one
place at a time (`<` to `<=`, `+` to `-`, a condition to its opposite, a number to another) and
runs, for each change, the tests that pass its line until one fails. What no test notices is
listed, and the score is the share that some test did. Each change is compiled in a copy of the
process, which has the runtime already, and nothing on the disk changes. It takes `--files GLOB`,
`--operators LIST`, `--timeout-factor N`, `--wall-timeout SECONDS`, `--min-score PERCENT`,
`--contract-runs`, `--json`, `--seed`, `-j` and `-v`. A line, or the whole function when it is
the line where that begins or the one above, stays as it is with `// coil:no-mutate`.

It does not have `// @spills`, and contract tests of a function that an attribute macro wrote.

## For a program in C

`--emit obj`, `lib` or `shared` makes an object, a static library or a shared one of the
`extern fn`s of a program, and a header for C (`docs/internals/embedding.md`). Only those functions
can be seen from outside, and `coil_start` and `coil_stop`. The machine code is that of the
program otherwise, and the runtime is inside.

## A compiled program

    coil compile game.coil -o game.ccoil
    coil run game.ccoil -- its arguments
    coil loader -o libcoil_load.a

`coil compile` writes the program and its runtime as an image for one machine, this one or that of
`--target` (`native::module` says what is in the file). `coil run` only has to put it in memory: no
compiler takes part, and a small program starts in about 10 ms. The file says which C libraries the
program wants. Those that `--dload-pin` or `--dload-trusted` allowed while compiling may be opened;
for another one `coil run` needs the flag. An image for another machine, a file that is cut off and
one from a coil whose files look different are refused.

`coil loader` writes the library with which a program in C loads such files, and its header
`coil_load.h` beside it: `coil_runtime_load`, `coil_runtime_reload`, and what a linked program has
(`docs/internals/embedding.md`, phase 4). It is written in Coil (`compiler/src/prelude/load.coil`)
in the plain form that the runtime is written in, needs no runtime, and has about 40 KB. So there
is none to ship for each system: `--target` makes that of another one.

Different from what the Rust compiler makes:

- gdb does not see the functions of a program that a host loaded (#3949).
- On macOS and Windows neither is there yet, as `coil run` is not. The library is made for both, but
  was only run on Linux.
- There is no cache of compiled programs yet: `coil FILE` compiles each time (#3907).

`--target-cpu NAME` makes a program for that processor and later ones. Without it a program for
x86-64 runs on those of `x86-64-v3`, as before, and one for another machine everywhere.
`coil run`, `test` and `debug` use what this processor can do.

## Other machines

`--target TRIPLE` of both tools makes a program for another machine, on any that runs them:

| Target | State |
|---|---|
| `x86_64-unknown-linux-gnu`, `-musl` | all of the corpus |
| `aarch64-unknown-linux-gnu`, `-musl` | as on x86-64, under qemu: every fourth program (gnu), 40 programs (musl) |
| `x86_64-pc-windows-gnu` | as on x86-64 Linux, under wine: every fourth program |
| `riscv64gc-unknown-linux-gnu` | as on x86-64, under qemu: every fourth program |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | links with lld; no program was run yet |
| `wasm32-wasip1` | all of the corpus that WASI has what it needs for, in Node |
| `wasm32-wasip1-threads` | the tests of tasks and threads, in Node |
| `wasm32-unknown-emscripten` | 13 examples, a page's frames and C, each with and without threads, in Node |

`coil run`, `test`, `mutate` and `debug` are for the machine that `coil` itself is made for.
`../across.py` makes it here for another one, which then only links it, and CI runs the packages'
tests and the corpus so on ARM Linux, Windows and macOS.

`tools/cross.py --target TRIPLE` makes the corpus for a target with a link kit
(`docs/internals/cross-targets.md`) or a C compiler, runs it with qemu or wine, and compares it
with the same programs for this machine. `tests/host/process_unix.coil` and
`process_spawn.coil` fail now and then under qemu, whose `posix_spawn` does not say that there is
no such program.

`coil targets` lists the machines and the kits that are there. `--target FILE` takes a machine
that a file describes.
### WebAssembly

`package --target wasm32-wasip1` writes a module that imports WASI preview 1 and nothing else.
There is no linker: Armature writes the whole module. The same graphs are made as for a
processor, and the runtime is the same `rt.coil`, whose block for WASI is its C library
(`docs/internals/wasm.md`). What is different:

- Nothing can switch stacks. A function in which a generator yields, and with tasks each one
  that may wait, leaves and is called again later (`native::waits`).
- The host's stack ends where the host says, and nobody can ask where. Each function takes as much of the
  stack in memory as it may take of that one, so the check at its start holds for both.
- There is one thread, no process and no socket. With `wasm32-wasip1-threads` each thread is an
  instance of the module on one memory, in which it has a block for its state and its stack
  (`WS_THREAD` in `rt.coil`), and the operations on shared words are atomic. Such a program has no C.
- C is linked into the module with LLVM's linker (`native::weblink`): `--link libgeo.a`, and C's own
  library from the folder `wasm32-wasip1` of a link kit, which `COIL_TARGETS_DIR` names or a
  release of coil has. `scripts/wasm/system_kit.sh` makes one of the packages of a Linux distribution.
  The C is linked twice: first alone, to read the types of its functions, since the program may say
  `int` where C has 32 bits, then with the object that Armature makes of the program
  (`native::webc`). The runtime takes its memory from C's library then. A program that calls no C has
  no linker and nothing of this.

`package --target wasm32-unknown-emscripten` writes `APP.wasm`, the script `APP.js` that loads it and the
page `APP.html`; `-o APP.js` writes no page, and `--threads` has each thread in a web worker. The
runtime is the one for WASI, and the functions of WASI and the memory come from
Emscripten's C library by way of `scripts/wasm/web_base.c` (`native::emscripten`).
`scripts/wasm/build_web_base.sh` puts that in the folder `wasm32-unknown-emscripten` of a link kit, with
what it needs of Emscripten. LLVM's linker makes the module of it (`native::pagelink`). emcc is only needed
there and for a program that calls C or has a `--link`, which may also be a flag such as
`--link=-sUSE_SDL=3`. COIL_EMCC names it, or else it is the one on PATH.

A module shows its `extern fn`s to the host, which calls them once `_start` is back, and the
functions a page drives `main` with, one turn for each `task::next_frame()` (`native::page`).

`test --target wasm32-wasip1 --host "COMMAND"` runs each test as a module with that command.
`../check.py corpus --wasm` does it with the corpus in Node, and with `--threads` on
`scripts/wasi_threads.mjs`, where each thread is a worker. `../check.py pages` runs programs for web
pages in Node too.

What is missing:

- Debug information for WebAssembly.
- Debug information for Windows and macOS, and types of classes and enums in it.
- A generator always has a stack of its own.
- `#[memory(MarkSweep)]` does not collect in one test of pressure (`tests/mem/marksweep_collect.coil`).
