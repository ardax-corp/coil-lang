# AOT without the Rust runtime (plan, #3488)

Status: plan, 2026-12-21. Route chosen by Dimitar on 12-21 ("both: closed
profile until replaced"). The closed `--runtime-free` profile
(`coil-native/src/runtime_free/`, [runtime-free-thread.md](runtime-free-thread.md))
keeps building the programs it already proves. Beside it, the ordinary
native backend learns to link against a runtime written in Coil instead of
`libcoil.a`. Once that path builds and passes every fixture the closed
profile has, the closed profile is retired.

## Why a second path

The closed profile is a separate verifier and lowering (about 33,000 lines)
that admits only MIR shapes it has a proof for. Each new program shape
needs new pattern code, which is how the scheduler fixtures went: three
fixtures needed four fixes in shape matching, not in semantics. It cannot
become the general path, because every program that uses one more
construct is refused until someone writes its pattern.

The ordinary backend already compiles every program. What makes its output
need Rust is a small, measurable set of imported symbols. Replacing those
symbols one family at a time, in Coil, keeps every program compiling and
moves the boundary in steps that can each be measured.

## What hosted AOT needs from Rust today

`coil package --emit obj` on the 115 programs in `examples/` (release
build of 4aa92d3), counting the relocations in `.text`:

- Every program also links `coil_rt_main`: it installs the linked code,
  decodes the embedded package (strings, statics, entry tables) and runs
  `main` on a `machine::Runtime` with a Rust heap.
- Helpers (`machine::native::helper_symbols`, 64 in all): 33 distinct ones
  appear. The common core used by more than 98 of 115 programs is `unwind`,
  `store_index`, `rc`, `index`, `defer`, `collect`, `string`, `host`,
  `view`, `len`, `alloc`, `enum_tag`, `free_early`, `fn_entry`,
  `call_value`, `panic`, `array_push`, `vector`, `str_view`,
  `array_reserve` and `stringify` (21). Then `cow` (15), `set_field` (13),
  `resume` / `yield` / `coro_done` (10), `rc_take` / `rc_reuse` /
  `offer_slot` (4), `ipow` (2), `fn_entry_pair` (1).
- Host groups (`coil_host_group_K`): 39 distinct. The common core used by
  more than 98 programs is groups 1, 6, 8, 10, 11, 32, 33, 34, 36, 45, 47,
  57, 59 and 82 (14): I/O kinds, GC and heap host operations, vectors,
  string bytes, unwind resume, bulk vector operations and regions. Then
  84 (11), 3-7 and 29-30 (5-7: files, threads), and a long tail of 21
  groups used by one program each.
- A program uses 12 to 42 of these symbols, median 35.

So a hello world and a typical program need the same core of about 35
symbols plus startup. That core is the first target.

## Shape of the Coil runtime

- **Where it lives.** Compiler virtual modules under
  `compiler/src/prelude/rt/`, as `mem/slab.coil` and `mem_rc.coil` already
  are. They use the same raw primitives (`mem::raw::load64` / `store64`,
  `mem::os::map`) and the same `LAYOUT_*` constants, which the Rust runtime
  also reads, so both runtimes agree on every object layout while both
  exist.
- **How native code reaches it.** The backend already compiles memory
  strategy hooks into the program object (`define_strategy_entries`). The
  runtime modules compile the same way, and in the new mode each
  `coil_native_*` / `coil_host_group_K` import resolves to the Coil body
  that implements it, defined in the same object. Helpers stay ordinary
  functions, so cross-module inlining can take the small ones.
- **The context.** Native code keeps `NativeCtx` in its pinned register.
  The Coil runtime allocates one per thread and fills the fields native
  code reads (`bail`, `stack_limit`, `statics`, `strings`, allocation
  cursors). Fields only the Rust runtime reads stay zero.
- **Unwinding.** A panic in native code is already a calling convention:
  a helper sets `ctx.bail`, every frame returns through its cleanup pads,
  and the runtime reports at the top. The Coil runtime does the same: its
  `panic` sets the flag and records the message, its entry reports
  `panic: <message> at <location>` from the site table and exits 1.
- **System calls.** The runtime calls the C library through `extern "c"`
  declarations (`write`, `read`, `mmap`, `exit`, `clock_gettime`, ...) on
  Linux and macOS and `kernel32` on Windows, the boundary the wire watch
  plan already approved. No Rust code and no `libcoil.a` is linked.
- **Startup.** The packager writes the string table, static initial values
  and site table into the object as data. A generated `main(argc, argv)`
  stores the arguments, sets up the context and heap, runs the static
  initializer and the program's `main`, flushes output and exits with its
  status.
- **Fail closed.** After compiling, the packager scans the object's
  undefined symbols. Any `coil_native_*`, `coil_host_group_*` or
  `coil_rt_*` symbol that no Coil body defines stops the build with a list
  of the missing symbols and the source functions that use them. Nothing
  falls back to Rust.

## Steps

Each step is one PR against `codex/runtime-free-aot` with a test that
packages programs in the new mode and compares stdout, stderr and the exit
status with hosted AOT. The coverage number after each step is the share
of `examples/*.coil` that link with no Rust symbol.

0. **Surface report.** `coil package --runtime coil --report` lists the
   Rust symbols a program still needs and where they come from, and the
   fail-closed check above. A script prints the coverage table for
   `examples/`. Expected coverage: 0.
1. **Startup, text out, exit.** Generated `main`, context, string table as
   data, `string`, `str_view`, `len`, the I/O write group, `panic` with
   report, exit status. First program: `println("hello")`.
2. **Memory.** `alloc`, `rc`, `free_early`, `collect` on the existing Coil
   slab and `mem_rc` release glue, called directly instead of through the
   Rust `Heap`. Statics as data.
3. **Arrays, vectors, strings.** `index`, `store_index`, `array_push`,
   `array_reserve`, `vector`, `view`, `stringify`, `enum_tag`, the string
   byte group and the bulk vector group.
   Expected coverage after this step: most single-threaded examples.
4. **Calls and cleanup.** `fn_entry`, `call_value`, `defer`, `unwind`,
   unwind resume group, regions.
5. **Copy on write and field updates.** `cow`, `cow_field`, `cow_index`,
   `set_field`, `rc_take`, `rc_reuse`, `offer_slot`.
6. **Generators.** `resume`, `yield`, `coro_done` on parked frames.
7. **Tasks and threads.** The scheduler and the thread group in `rt.coil`,
   on stacks the backend's own switch changes between. #3487 keeps its
   stand-alone scheduler as a draft for reference; new scheduler work goes
   here (Dimitar, 12-21).
8. **The long tail of host groups.** Files, environment, processes, time,
   sockets, as Coil over the C library. Libraries that already wrap them
   (coil-http, coil-tls) need nothing new.
9. **FFI callbacks and exports.** `cb_*`, `export`, the C embedding API
   where it applies.
10. **Gate.** A CI job runs the whole `.coil` corpus and `examples/` in the
    new mode against hosted AOT, as `scripts/scheduler_parity.py` does for
    the scheduler fixtures, on Linux, macOS and Windows.
11. **Retire the closed profile.** `--runtime-free` selects the new mode;
    `coil-native/src/runtime_free/` and `src/package_app/runtime_free.*`
    are removed once its own fixtures (`scripts/runtime_free_*.py`, the
    scheduler fixtures) pass in the new mode.

### Status

On Linux, macOS (both x86-64 and AArch64) and Windows (x86-64, MinGW), `coil package --runtime coil` covers steps 0 to 7: counts,
copy on write, `drop` (also of what is still live when `main` ends),
strings, vectors, maps, matrix math, file I/O and the `fs` and `env`
natives, contracts, function values of every shape, generators, tasks
(spawn, join, cancel, timers, channels, I/O waits that park only their
task), OS threads (spawn, join, cancel, channels, locks, atomics, shared
buffers), auto-par, the cycle collector, `gc` handles, the `mem` natives,
arena regions, `io::capture`, `#[realtime]` checks, module values restored
at startup, pending `defer`s after a panic, the terminal (`io::tty`), child
processes, signals, TCP and UDP sockets with name lookup, and calls to C
libraries (variadic ones, structs by value, function pointers, callbacks,
also from a thread C started), and libraries for a C host
(`--emit lib|obj`, `extern fn`, the embedding API).
`tests/coil_runtime_cli.rs` holds the regression tests;
`tests/signal_handlers_cli.rs` and the embedding tests of
`tests/package_cli.rs` run their programs on both runtimes. A
program that needs a helper or host native without a Coil body fails to
package with the list.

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
the runtime's source and the target. The first package for a target compiles
it (about 5 s); later ones read it, and spend most of their time on the
program.

`scripts/coil_runtime_parity.py` packages programs both ways and compares
stdout, stderr and the exit status; it counts the programs the Coil runtime
refuses and what they need. Its `--target`, `--cc` and `--runner` options
build the Coil side for another target and run it under an emulator.

Threads share one heap region. Each has its own context, statics, nursery
and allocation cursors; a value crosses by pointer once everything it
reaches is marked (`LAYOUT_FLAG_XHEAP`: counted atomically, copied before a
write), or as a copy when it holds an object written in place. A slot freed
on another thread than the one that made it joins the freeing thread's
free list; a worker hands its lists to the pool between jobs. `main`, tasks
and threads run on 256 MiB of reserved stack, so recursion goes as deep as
on the ordinary runtime.

The cycle collector (`cycles`) is linked when a type of the program can
close a cycle. A thread that allocated its room asks for it at the next
safepoint. It walks the shared heap from the objects of such types, takes
the owners it finds off each count, and what has none left outside goes: a
`drop` first runs with the whole set still owned, a generator suspended in
the set is closed, and what is still garbage after that is freed. The
settings of `#[allocator(Counting, ..)]` (`capacity`, `gc_threshold`,
`growth_factor`, `max_depth`) are in the state block the object carries.
Objects of a `#[memory(Arena)]` region are ordinary slots on the region's
list, which its end frees.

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
on the ordinary runtime.

What differs between systems is in one part of `rt.coil`, "The target
system", as top-level `comptime if target::os()` blocks: the C functions
declared, the constants and a few helpers of one name each. The POSIX
systems share most of it. Windows has versions of its own on `kernel32`,
`ws2_32` and `bcrypt`: reserved address space, waits on handles and
sockets, console modes and events, `CreateProcessW` with quoted arguments.
A `comptime if` block sees only the names of blocks before it; ordinary
functions see all. The fibers' machine code follows each C ABI, and on
Windows it also moves the thread's stack bounds, which the system checks.

Not there yet:

- C functions have to be linked into the executable (`--ffi-native`,
  `--link-static` or the C library). A program that names a system library
  of another system is refused, where the ordinary runtime panics at start.
- `coil_set_chunk_allocator` is refused: the heap is one reserved range of
  addresses, not chunks a host could map. `coil_runtime_load` belongs to the
  JIT and is not in such a library.
- `--memory gc` is refused (there is no tracing collector), and so is a
  strategy that overrides the runtime's hooks (`examples/collector`).
- The cycle collector stops only what does not run: it waits while another
  thread runs Coil code, and garbage that owes a `drop` stays until no job
  is in flight.
- Under `--memory none` and `arena` a thread's objects last until the
  program ends, as the threads share one heap; the ordinary runtime gives a
  job's heap back when the job ends.
- A backtrace shows auto-par's worker frames site by site, where the
  ordinary runtime merges them.
- AArch64 Linux has run under qemu only. macOS and Windows are built and run
  by the `Runtime-free AOT` workflow (`tests/coil_runtime_cli.rs`). On
  Windows only the MinGW target is handled.

## Decisions taken in this plan (recommendations, adjustable)

- The new mode links the C library and no Rust code. "Runtime-free" means
  no Rust runtime, as the closed profile already does with its C adapter.
- The runtime is compiler virtual modules, not a stdlib package, because
  every program needs it and the compiler must know its symbols.
- One runtime for all engines is out of scope: the JIT and the MIR
  interpreter keep the Rust runtime until the new mode passes the gate.
- Object layouts do not change for this work. Both runtimes read the same
  `LAYOUT_*` constants; a layout change is a separate archive-versioned PR.

## Risks

- The Rust heap does more than allocate: the cycle collector, conservative
  roots for auto-par and finalizers. The Coil collector takes over the
  first and the last; conservative roots belong to the tracing strategy,
  which is still refused.
- Debug and backtrace output: the hosted runtime prints a backtrace on
  some panics. The new mode prints the same header line first; backtraces
  follow in step 9 or later.
