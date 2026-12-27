# The runtime written in Coil

`coil package` links a program with a runtime written in Coil
(`compiler/src/prelude/rt.coil`): no Rust code in the executable, only the C
library (`kernel32`, `ws2_32` and `bcrypt` on Windows).
`--runtime rust` links the Rust runtime (`libcoil.a`) instead: the same
backend and the same object layouts. A program the Coil runtime cannot run
(see [Limits](#limits)) fails to package, and the message names that flag;
nothing changes the runtime on its own.
`--runtime rust` is deprecated: `coil package` warns when it is passed, and
the Rust runtime goes once the Coil runtime covers the remaining
[Limits](#limits). New runtime work goes into `rt.coil`.

## Shape

- **One module.** `rt.coil` is an embedded module, as `mem/slab.coil` is.
  It uses the raw memory primitives and the `LAYOUT_*` constants the Rust
  runtime also reads (`common/src/memory.rs`), so both agree on every object
  layout. Each body is a plain function with the context first, `#[no_alloc]`
  and on whole words.
- **How native code reaches it.** Each `coil_native_*` helper and host
  group the Rust runtime exports resolves to the Coil body that
  implements it, defined in the same object.
- **The context.** Native code keeps `NativeCtx` in its pinned register.
  The runtime makes one per thread and fills the fields native code reads
  (`bail`, `stack_limit`, `statics`, `strings`, allocation cursors); its own
  state is behind the `rt` field.
- **Unwinding.** A panic is the calling convention native code already has:
  a helper sets `ctx.bail`, every frame returns through its cleanup pads,
  and the entry reports `panic: <message> at <location>` with the backtrace
  lines the packager wrote out.
- **Startup.** The packager writes the string table, constants, static
  values and the site table into the object as data. The generated `main`
  sets up the context and the heap, runs the program and exits with its
  status.
- **Fail closed.** After compiling, the packager reads the object's undefined
  symbols. Any runtime symbol without a Coil body stops the build with a list
  of the symbols and the functions that use them. Nothing falls back to Rust.

## What it covers

On `wasm32-wasip1` the same bodies make a standalone module with
`--runtime coil`, over a wasi block of `rt.coil` in place of the C library;
it has every built-in memory strategy, and what it covers there is in
[wasm.md](wasm.md), "On the runtime written in Coil".

On Linux, macOS (both x86-64 and AArch64) and Windows (x86-64, MinGW) it covers counts,
copy on write, `drop` (also of what is still live when `main` ends),
strings, vectors, maps, matrix math, file I/O and the `fs` and `env`
natives, contracts, function values of every shape, generators, tasks
(spawn, join, cancel, timers, channels, I/O waits that park only their
task), OS threads (spawn, join, cancel, channels, locks, atomics, shared
buffers), auto-par, the cycle collector, the tracing collector
(`--memory gc`), `gc` handles, the `mem` natives,
arena regions, `io::capture`, `#[realtime]` checks, module values restored
at startup, pending `defer`s after a panic, the terminal (`io::tty`), child
processes, signals, TCP and UDP sockets with name lookup, and calls to C
libraries (variadic ones, structs by value, function pointers, callbacks,
also from a thread C started), and libraries for a C host
(`--emit lib|obj`, `extern fn`, the embedding API). A program that needs a
helper or host native without a Coil body fails to package with the list.

`common/src/memory.rs` lists what has a body: `RUNTIME_ENTRIES` the helpers,
`RUNTIME_HOST_FAMILIES` the host natives. A family is one body that takes
the native's id and arguments (`host_fs(ctx, id, how, args, n)`), and only
the families a program calls are linked, so a program with no files carries
no file code. `RUNTIME_TEXTS` holds the runtime's own messages, which
`rt.coil` names as `MSG_<name>`.

The runtime compiles as a program of its own
(`src/package_app/coil_runtime.rs`), always optimized, and its MIR joins the
program's when the object is made. None of the program's flags reaches it,
so its MIR is kept in `~/.cache/coil/runtime`, named by the compiler build,
the constants its strategy turns on and the target. The first package for a
target compiles it (about 5 s); later ones read it, and spend most of their
time on the program. A release's `coil` carries the one its host's programs
take (`coil targets --write-runtime`, `scripts/embed_runtime.py`), so its
first run compiles none. `coil FILE` reads it on a thread of its own while the
front end runs.

The parity script (below) counts the programs the Coil runtime
refuses and what they need. Its `--target`, `--cc` and `--runner` options
build the Coil side for another target and run it under an emulator.

The heap region is 64 GiB of reserved addresses, or what half of that and
so on fits under an address limit (`ulimit -v`), down to 16 MiB.

Threads share one heap region. Each has its own context, statics, nursery
and allocation cursors; a value crosses by pointer once everything it
reaches is marked (`LAYOUT_FLAG_XHEAP`: counted atomically, copied before a
write), or as a copy when it holds an object written in place. A slot freed
on another thread than the one that made it joins the freeing thread's
free list; a worker hands its lists to the pool between jobs. `main`, tasks
and threads run on 256 MiB of reserved stack, so recursion goes as deep as
on the Rust runtime.

In a library (`--emit lib`, `HOST_CHUNKS`) whose host called
`coil_set_chunk_allocator`, the chunks are the host's and lie anywhere
(`host_chunk`). The table of chunks is indexed by address in both cases, over
all 48 bits of it here, with each chunk's number beside it for what walks the
heap in order. `mem::os` maps through the host as well.

The cycle collector (`cycles`) is linked when a type of the program can
close a cycle. A thread that allocated its room asks for it at the next
safepoint. It walks the shared heap from the objects of such types, takes
the owners it finds off each count, and what has none left outside goes: a
`drop` first runs with the whole set still owned, a generator suspended in
the set is closed, and what is still garbage after that is freed. The
settings of `#[allocator(Counting, ..)]` (`capacity`, `gc_threshold`,
`growth_factor`, `max_depth`) are in the state block the object carries.
The heap is every thread's, so the others stand still while it looks. A
thread stops at a safepoint; a long loop without one (`long_headers`) polls
`G_STILL`, which says a collector waits, in a program that spawns threads and
has a collector (`Plan::stills`). One that blocks in C stands still already.
A thread that cannot be stopped in 10 ms puts the collection off;
`gc::collect()` keeps trying for a second. The `drop` of a garbage object (and
the defers of a generator) run on the thread that made it, whose number is in
the object's header (`HEADER_OWNER`): another thread's collection leaves it to
that one, or to whoever collects once no job is in flight. The list of
`gc::Weak` handles is one for all threads.
Objects of a `#[memory(Arena)]` region are ordinary slots on the region's
list, which its end frees.

The tracing collector (`trace`, `--memory gc`) marks and sweeps the shared
heap while every other thread stands still: `all_still` asks each for its
next safepoint, and one that blocks in C stands still already. Objects are
born with the immortal count and a mark byte in the header; one of a type
with a `drop` is counted as ever and is a root. The other roots are the
statics, every object that is not the collector's, and, word by word, the
stacks of threads, tasks and generators from where they stand (`coil_rt_save`
notes the stack pointer and the registers a callee keeps) and the runtime's
own blocks. For the last, the runtime's calls of `malloc` and its siblings go
through `gc_malloc` and the like in such a program (`RUNTIME_TRACE_ALLOC`):
what `calloc` gives is on a list and is looked at, what `malloc` gives is an
object's buffer. The sweep clears weak handles, takes the owner a dead
object was off each resource it held, and runs their `drop`s once the other
threads go on.

Strings share buffers as in `machine::memory::strbuf`: an append at the end of
a buffer's taken bytes claims the next ones (`concat`), a slice is a view
(`string_part`), and a small view that would keep a large buffer alive is
copied where it is stored (`string_keep`).

Under `--memory none` nothing is counted, freed or collected: the count
operations are left out of the runtime (`KEEPS_ALL`), a write to a shared
value always copies it, and native code's own frees stay off
(`LAYOUT_HEAP_FREE_GATE`). A scope's end still runs the `drop`s its value
owes, by the Rust runtime's rule (`early_drops`): all of them, or none
when one may keep a part of what it drops. `gc::collect()` does nothing there
and under `--memory arena` (`NO_COLLECT`).

Under both (`JOB_HEAPS`) a thread's job allocates in chunks of its own, which
go back to the pool with all that is in them when the job ends
(`job_heap_new`, `job_heap_end`): its result is copied out first, and what it
sends or a cell keeps is copied out of its heap as it crosses (`x_cross`). A
job that opened a library or left something running keeps its chunks. The
jobs of a `task::scope` or of auto-par, whose caller waits, lend their values
by pointer (`x_lend`). A strategy with slot hooks of its own has one heap for
all threads.

A few operations take the Rust runtime's shortcuts. `RcReuse` leaves a
last owner's slot for the allocation that follows (`take`). `vec_fill` and
`vec_extend_range` copy in one step, and equal words next to each other gain
or lose their owners at once (`own_words`, `drop_elements`). A `Vec<float32>`
packs its elements (`pack_singles`). Native code frees an instance in place
when the object's class tables (`coil_rt_classes`, `class_plans`) know its
fields; registering a class's `drop` takes it out of them (`class_by_call`).

A signal's C handler (`sig_note`) only writes its number to a pipe; a
thread of the runtime reads it and runs the program's handlers. When one
asks for a stop, that thread sets every context's stack limit to -1, so
each running function unwinds through its cleanup at its next check, and
waits (streams, channels, children, tasks) look at the stop too. Bodies C
calls (`RUNTIME_CODE_BODIES`: signal handlers, `atexit` functions, the
thread that reaps children) take their address from the backend
(`coil_rt_code_<name>`).

A C call the backend cannot make itself goes through `ffi`, which reads the
program's own tables (extern signatures, struct layouts) and places the
arguments, then through a short piece of machine code of the backend.
A callback C receives is a thunk of the backend; `cb_enter` finds the
context of the thread through a thread-specific key and makes one for a
thread C started. A panic in a callback returns zero to C and goes on when
the C call returns to Coil, with the whole trace; on a thread C started it
ends the program.

A library for a C host ([embedding.md](embedding.md)) holds its runtime in
the same object: no `libcoil.a` to link. `RUNTIME_EMBED_ENTRIES` names the
body of each C API function. `coil_runtime_new` copies the context the
library was built with into a runtime of its own (heap, statics, pool,
handles), runs the startup on that runtime's stack and attaches it to the
thread. An `extern fn`'s wrapper calls `export` with its signature word: the
arguments become Coil values, the function runs on the runtime's stack, and
a panic leaves the runtime panicked instead of ending the process. The
runtime's own buffers go through `em_malloc` and its siblings, which use the
host's byte allocator when it gave one.

Functions and tables get a section each, so the link drops what a program
does not reach. The executable carries no archive, only the native lock
`coil natives dump` reads: a stripped hello world is 190 KB, against 1.5 MB
on the Rust runtime.

What differs between systems is in one part of `rt.coil`, "The target
system", as top-level `comptime if target::os()` blocks: the C functions
declared, the constants and a few helpers of one name each. The POSIX
systems share most of it. Windows has versions of its own on `kernel32`,
`ws2_32` and `bcrypt`: reserved address space, waits on handles and
sockets, console modes and events, `CreateProcessW` with quoted arguments.
A `comptime if` block sees only the names of blocks before it; ordinary
functions see all. The fibers' machine code follows each C ABI, and on
Windows it also moves the thread's stack bounds, which the system checks.

## On the JIT

`coil FILE` and `coil run X.ccoil` run the program in process on the runtime
written in Coil (`src/package_app/jit.rs`), the default; `--runtime coil`
names it. `--runtime rust` takes the Rust runtime and warns that it is
deprecated. The Rust runtime also runs the program, with no warning, under
a flag only it serves (`--mir`, `--cow-report`, `--opt-stats`,
`--early-free check`). When the runtime was not named
and the Coil runtime refuses the program (the cases below), `coil` prints
`note: running on the Rust runtime: <why>` and runs itself again on the Rust
runtime (`jit::fall_back`, an `exec` of the same command line, a child process
on Windows, with
`COIL_JIT_FALLBACK` set). Nothing of the program ran before, and the second
run shows no diagnostics (the first did) and neither reads nor fills the
build cache. With `--runtime coil` a refusal is an error. `COIL_JIT_RUNTIME=rust` in
the environment makes the Rust runtime the default, with no warning: the
tests of the Rust runtime and its JIT set it (`tests/native_jit_cli.rs`,
`code_cache_cli.rs`, `root_snapshot_cli.rs`); it also silences the warning
`--runtime rust` gives, there and on `coil package`.

A panic in a `drop` that a release or the collector runs, or in a `defer` a
generator's close runs, ends the program at once on both runtimes: it is
reported, the status is 1, and no `defer` of the program runs (`run_owed` in
`rt.coil`; under an embedding host the panic stays for the caller). `-g` is
honoured by the panic report as on the Rust runtime: under `-g0` it names
no location and no function.
The program, its native start and the runtime's bodies make the module
`coil package` makes (`coil_native::define_linked`, generic over the module),
here a `JITModule` (`coil_native::jit_coil`), and its `main` runs on the
arguments after `--`, the file's path first. The process ends with the
program's status; a panic is reported as the executable reports it.

No helper of the Rust runtime is bound. The C functions come from the process
(`dlsym`, and `atexit`, which glibc keeps in its static part, from the
process's own copy). A runtime symbol (`coil_native_*`, `coil_host_group_*`,
`coil_rt_*`) that no body defines, or a C function the process does not have,
is recorded while the module finalizes, and the program does not start: the
message lists what it needs, as a package's does. A C library other than the
system's is opened as the grants on the command line allow; one they do not
allow, or that is not there, stops the program before it starts.

An archive runs as its source does: it keeps its `extern fn`s, the library of
each C function it declares and the hooks its memory strategy brings (archive
major 11, `externs` and `strategy_hooks`).

On Windows the C functions come from the C library `coil` itself links
(`ucrtbase` or `msvcrt`, read from its import table), then from the DLLs a
package links with (`kernel32`, `ws2_32`, `bcrypt`, `advapi32`, `ntdll`). A
packaged program reads its arguments from the process's command line, which on
the JIT is `coil`'s: `run_main` passes the program's own, in UTF-8, with the
complement of their count (`init` in `rt.coil`).

Only the runtime functions the module reaches are compiled: the runtime's
bodies are lowered first and held (`Plan::defer_rt`), the rest of the module
is defined through a recording module (`coil_jit::Recording`), and a walk from
the functions its code and data name, and the ones a symbol exports, through
what each reached body names in turn picks the ones to compile. They compile
on the backend's threads, each taking the runtime's small bodies in place
there (`Job::inline`). A hello world reaches about 650 of the runtime's 750
functions (the dispatcher of host calls, the panic report and the scheduler
are always reached), so the start-up gain is small; the code cache is what
makes a second run fast.

The module goes to the code cache (`~/.cache/coil/code`, `src/code_cache.rs`)
as an image of the whole module (`coil_jit::encode`, `load_coil`): every
function and data declaration in id order, each function's code and
relocations, and each data object with its relocations. The key is the
program's archive with the compiler build, the host's CPU and the `COIL_*`
variables (`code_cache::coil_key`); the runtime's source and its constants
are part of the build and the archive. `coil FILE --runtime coil` takes the
archive from the build cache, so a second run of an unchanged program
compiles nothing: it maps the image and looks the C functions up again. An
image is kept only for a module that runs (nothing unbound or refused).

The module's state is its data, so a module runs once. `CoilJit::symbol` also
finds a library's embedding API (`coil_runtime_new`, `coil_runtime_free`).

| hello world (4 busy cores) | Rust runtime | Coil runtime |
|---|---|---|
| warm (build and code cache) | 0.007 s | 0.009 s |
| cold (`--no-build-cache`) | 0.5 s | 0.9 s |

The cold run is the front end (about 0.35 s), the runtime's MIR from its cache
(0.05 s), lowering the runtime (0.1 s) and compiling the 650 functions it
reaches. A cache of the runtime's compiled functions across programs (keyed by
each function's IR with the names it uses in place of ids) would take most of
the last two away.

## coil test

`coil test` (`coil-test/src/coil_runtime.rs`) runs each case as a program of
its own on this JIT, unless `--engine` asks for the Rust runtime. The file compiles as for the Rust
runtime, with a body per case (`__coil_case_<n>`,
`Pipeline::set_test_wrappers`) that calls the case and prints how it ended
last on stdout: a marker for a return, or a marker and the `Err` text. The
archive gets a start per case (`coil_native::case_starts`), and the
module's `main` calls the start in the word `coil_test_start`, which
`coil run ARCHIVE --runtime coil --test-case K` sets from the table
`coil_test_starts` before `main` runs. Each case is a process of its own, so
its statics, heap and output are its own; the first one compiles the module
and the rest take it from the code cache. The harness strips the marker,
so the report, the `Err` text, the output, panics and the status are those of
`coil test` on the Rust runtime.

A file with no case and no `main` runs its static initializers: on the JIT the
C `main` starts a start with nothing to call. A doc example is a program with a
`main`. What the archive does not hold goes on the command line: the source's
path (`--test-source`), next to which a C library may be, and the flags that
grant one (`--allow-dload`, `--dload-pin`, `--dload-trusted`,
`--ffi-search-path`).

With `--coverage` the MIR has probes (`mir::coverage`) and `coil_native_probe`
counts them: `define_probe` in `coil-native` gives it a body that adds 1 to the
probe's `u32` in the table the word `coil_test_probes` points at. The table is
in a file the harness sized, mapped shared (`--test-state FILE`,
`src/package_app/test_state.rs`), so the counts of a case that crashes are
there too. The file's first word says that the case started, from when
`--wall-timeout` counts. In any other program `coil_native_probe` is a trap nothing calls.

Step budgets and spill counts are the in-process engines' and are not
collected. `output` of a case is its stdout, then its stderr, not interleaved.

Under the rc-check cells (`coil-test` built with `rc-check`) the runtime is
compiled with `COUNT_CHECK` (`COIL_RT_COUNT_CHECK=1`): at the program's end
every object still in a chunk must have a count of 1 or more or be immortal,
or the program reports how many do not and exits 1. That is what this
runtime can know without the Rust heap's bookkeeping: the Rust check of every
count at each safepoint (`Heap::rc_check`, which counts the references it
finds by a trace) and the live-object count of the leak cells have no
counterpart, and a cycle nothing collected still has its counts.

## Runtime bodies in place

The program's MIR never calls the runtime's bodies by name: the backend
lowers an operation (a count, a closure call, a push) to a call of its
helper (`coil_native_*`), which the object defines as the Coil body. So
the runtime's bodies join the program's in Cranelift, not in MIR, and that
is where they are inlined (`coil-native` `inline_runtime_calls`, with
Cranelift's inliner):

- Each runtime body is lowered first, then optimized on its own. One can
  be taken in place when it has no loop, names no stack position
  (`coil_rt_save`, the fibers' switches, the frame or stack pointer, the
  pinned register's write), makes no tail call, asks the C library for no
  memory (`malloc`, `calloc`, `realloc`: a growth is a slow path) and has
  at most 48 instructions (`RT_INLINE_INSTS`), or 72 when it calls nothing
  (`RT_INLINE_LEAF_INSTS`). In place, a call would have the caller save
  registers on every way, which a slow case moved to a body of its own is
  there to spare.
- A call of such a body outside a cold block takes it in place, in program
  code and in the runtime's own bodies, with the calls it makes in turn,
  until 2048 instructions are added to a program function (a quarter of
  that to a runtime body). Cranelift's optimizations then see the constant
  arguments of the call site (`how`, a count of words).
- It is on at `-O standard` and `-O aggressive` (`AotEntryPoints::inline_runtime`);
  `-O size`, `-O 1` and `-O 0` keep every call. The JIT on this runtime
  follows the same rule for a source file and inlines for an archive.

Hot paths in `rt.coil` are written for it: a fast path that calls nothing
out of line (a slow case goes to a body of its own, as `free_slot_noted`
and `list_grow_push` do), so its frame saves no register, and a test a
branch rather than a chain of `||` or `&&`. A body marked `#[inline(always)]` that returns no value has
no `return` in it: the HIR inliner then gets its early exits wrong.

## A strategy's own hooks

A `#[memory_strategy(..)]` class may bring hooks of its own
([memory.md](memory.md)). The backend defines each as `coil_strategy_<name>`
(`define_strategy_entries`), as it does for the Rust runtime, and
`rt.coil` calls it where a `HOOK_*` constant is `true`. All are `false` in
the source. For a program with hooks the runtime is compiled with theirs on
(`compiler::macros::set_rt_strategy`), as a cache entry of its own, so any other
program pays nothing.

| Hooks | Called for |
|-------|------------|
| `alloc`, `take_young`, `free_young` | an object's slot (`slot`, `free_slot`) |
| `alloc_bytes`, `realloc_bytes`, `free_bytes` | every block the runtime would take from `malloc`, its own too |
| `stack`, `free_stack` | the stacks of generators, tasks and lookups |
| `cycle_keep`, `cycle_walk` | the cycle pass, once the owners outside it are known (`cy_kept`, `cy_policy`) |

`cycle_walk` drives the cursor of `mem::slab` (`cycle_cursor`) over rows and
edges as the Rust runtime does. A walk that breaks its rules keeps
everything. A hook that takes no context gets the function that runs its
memory natives (`st_service`).

## Limits

- C functions have to be linked into the executable or by name
  (`--ffi-native`, `--link-static` or the C library): nothing opens a library
  at run time. Shared libraries are the OS loader's
  ([native.md](native.md#shared-extern-libraries)), which on Windows does not
  look in the executable's `lib/`.
  A program that names a system library
  of another system is refused, where the Rust runtime panics at start.
- `coil_runtime_load` is `coil-load`'s and not in such a library.
- Of the variables the Rust runtime reads it knows `COIL_HASH_SEED`,
  `COIL_BACKTRACE` and `COIL_MAX_WORKER_THREADS`. The rest report on or check that runtime
  (`COIL_NATIVE_STATS`, `COIL_RC_LEAKS`, `COIL_ROOT_PARITY`): package with
  `--runtime rust` to use them.
- A strategy's `alloc_old`, `free`, `scan` and `next_slot` are never called
  (the build says so): this heap has no old space and gives no pages back.
- Garbage that owes a `drop` stays while a job is in flight when the thread
  that made it does not collect, or was past the heap's 255th.
- Under `--memory gc` the threads share one heap, so a job's garbage goes at
  a collection: a `join` collects once the threads that ended allocated
  512 KiB (and half of what lives).
- AArch64 Linux has run under qemu only. On Windows only the MinGW target is
  tested.
- The JIT runs on this runtime by default
  ([On the JIT](#on-the-jit)): it compiles the runtime functions the program
  reaches at a cold start (about 0.3 to 0.4 s on top of the program; a cached
  module starts at once) and runs one program per process. `coil package
  --no-aot` and `coil compile` keep that module in the package and the
  archive ([Runner](native.md#runner), [embedding.md](embedding.md), phase 4),
  where `coil-embed` and `coil-load` map it. The MIR
  interpreter keeps the Rust runtime; `coil test` takes this one
  ([coil test](#coil-test)).
- Object layouts are shared: a layout change is a separate, archive-versioned
  change to both runtimes.

## Tests

- `tests/coil_runtime_cli.rs`: regression tests, part of the workspace suite
  on every system. `tests/signal_handlers_cli.rs`, `tests/hir_ffi_cli.rs` and
  the embedding tests of `tests/package_cli.rs` run their programs on both
  runtimes. `tests/coil_runtime_jit_cli.rs` runs programs on the JIT on the
  Coil runtime, a second run from the code cache and
  `coil test`.
- `scripts/coil_runtime_parity.py`: packages programs on both and compares
  stdout, stderr, the exit status and the files left.
  `tests/coil_runtime/programs/` is its own corpus: small programs, with the
  arguments, files and environment of each run on `// @run` lines. With
  `--jit` it compares `coil FILE --runtime coil` against the package on the
  Coil runtime (cell `coil-runtime-jit`).
- `harness coil-runtime` (opt-in CI, [test-runner.md](test-runner.md)): that
  script over `tests/` and `examples/`.
  With `--memory gc` (or `none`, `arena`) after its `--` it compares them
  under that strategy.
- `scripts/coil_runtime_spool.py`: the whole of Spool, built and used on both.
- The `Coil runtime` workflow runs the first two and Spool on Linux and
  Windows (label `ci:extended`, nightly on main) and on both kinds of Mac
  (label `ci:macos` only).
