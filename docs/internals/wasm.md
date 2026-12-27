# coil on WebAssembly (wasm32-wasip1)

`coil` builds for `wasm32-wasip1`, the target the website playground runs in
the browser (inside a Web Worker, with a WASI shim that serves the stdlib and
the user's files from memory). The same build runs under any WASI host:

```
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1 -p coil
node --no-turbo-fast-api-calls scripts/wasi_coil.mjs \
    target/wasm32-wasip1/release/coil.wasm --root .deps/coil-stdlib/src hello.coil
```

`scripts/wasi_coil.mjs` preopens the current directory as `.` and the temp
directory as `/tmp`, so pass paths relative to the current directory. Node 22
needs `--no-turbo-fast-api-calls`: it can collect garbage inside a WASI fast
API call (`path_open`) and segfault walking the frames.

Release builds publish it as `coil-wasm32-wasip1.wasm` (edge and `v*` tags).

## What differs from a native build

| Area | On wasm |
|------|---------|
| Engine | The MIR interpreter runs comptime, and programs and `coil test` unless the host loads compiled code ("Compiled code in the playground" below): no native code, and no fibers, so generators and tasks park their frames on the heap ([mir-interp.md](mir-interp.md), step 7). A `.ccoil` holds every body's MIR. |
| `Value` | The word is a `u64`, not a pointer: wasm32 pointers are 32 bits, and ints and floats need all 64. `Value::bits()` reads the whole word on every target; build a `Value` from a `u64` with `Value::from(u64)`, never through `as *mut u8`. |
| FFI | No dynamic libraries (`machine/src/ffi/nolib.rs` stands in for libloading). A packaged program calls C linked into its module: the C library and `--link-static` libraries ("Linking C" below). Loading any other library fails. |
| Threads | No OS threads, except in a program packaged with them ("Threads" below). The reactor starts no workers (`host_threads::TARGET_NO_THREADS`): `join`, a `recv` on an empty channel and the end of `main` run queued `thread::spawn` jobs on the current thread. A spawned thread therefore runs when something waits for it, not at once; output interleaving differs from native. A wait nothing can satisfy fails (`JoinFailed`, `Disconnected`) instead of hanging. Auto-par runs sequentially. |
| Tasks | Work as natively: tasks share one thread anyway. A task cannot wait under a native callback (an `extern` callback, say): it panics. |
| Sockets | `io::net` calls fail with `IoError::Other` (WASI preview 1 has no sockets). |
| Files | Work against whatever the WASI host preopens. Symlinks are not supported. |
| Terminal | `io::tty`: nothing is a terminal; raw mode fails with `NotATerminal`. |
| stdio | WASI cannot `dup`, so a stdio stream owns descriptor 0/1/2; closing the stream never closes the process's own stdio. |
| Nesting | The compiler runs on the host's call stack, which cannot grow, so the limits are lower than native (`parser::PARSE_NESTING_LIMIT`, `OPERATOR_CHAIN_LIMIT`, `INFER_RECURSION_LIMIT`): `E0125` past 400 nested brackets (native 4000), past 1000 levels in the checker (native 2000) and past 700 chained binary operators and `as` casts (native: none). Measurements are in [limitations.md](limitations.md), "Deep expressions". |
| `coil test` | Runs the test runner in the `coil` binary (no `coil-test` to re-exec). `coil mutate` is not available. |
| `coil dissect` | Runs in the `coil` binary too (`coil-dissect` is a library as well as a binary). The playground's Inspect panel uses it. Other helpers (`fmt`, `lsp`, `verify`, `debug`) are not in the wasm build. |
| Child processes | The `process` module compiles, but starting a program fails (`ProcessError::Spawn(IoError::Other)`). |
| Process ids | `std::process::id` panics on wasm; code that mixes in the pid (temp names, seeds) uses 0 there. |

## Tests

CI's `wasm` job runs clippy for the target, builds `coil.wasm` and runs every
corpus under Node (`scripts/test_corpora.py --wasm PATH`). A test file that
needs something wasm lacks says so in its header and is skipped there:

```
// @needs sockets
```

Known features: `sockets`, `symlinks`, `ffi`, `processes`, `threads` (threads that run at the same time and take turns, such as a request and reply loop between two of them), `unix` (Unix-only behaviour such as signals; false on Windows and wasm), and `wasm` (a file about the wasm build's own limits, such as its operator-chain limit; it runs only there). An unknown name fails the file.

## Packaged programs

`coil package --target wasm32-wasip1 app.coil` writes `app.wasm`: one
module that runs the program under any WASI preview 1 host
(`wasmtime app.wasm`, `node` with `node:wasi`, a browser shim). The module
is the program and the runtime written in Coil, compiled to wasm functions
("How a module is built" below): no Rust code and no interpreter.
`wasm32-wasip1-threads` and `wasm32-unknown-emscripten` packages are built
the same way ("Threads", "Emscripten").

What differs from a native build is the table above (C only when linked
into the module, no sockets or child processes; files only where the host
preopens them), and "What it cannot have" below.

- **Link kit.** A WASI package needs none, except to link C. An Emscripten
  package needs the target's kit (`spool target add`), found in
  `COIL_TARGETS_DIR`, `targets/` beside `coil`, `$COIL_HOME/targets` or
  `~/.coil/targets`.
- **Grants and arguments** work as for native packages: grants are fixed when
  it is packaged (`-A`, `--allow-read`, ...), and the program's arguments are
  the host's (`wasmtime app.wasm a b`). The host decides which directories
  the program can reach (`wasmtime --dir .`).
- `--no-aot`, `--runner`, `--ffi-native`, `--target-cpu` and `--emit obj|lib`
  are refused for these targets. `--link-static` and `--link-arg` link C into
  the module ("Linking C").
- CI's `wasm codegen parity` job packages each file of `tests/` and compares
  the module's output and status under Node with native `coil`
  (`scripts/wasm_codegen_parity.py`; `// @skip wasm-codegen <why>` skips a
  file), and packages a cross-section of `examples/` with the exports, frame
  loop and C calls below (`scripts/wasm_package_smoke.sh`).

### Linking C

A program that calls C links the C into its module (#3515). The C library
(`extern "c"`, `extern "m"`: wasi-libc) needs only `--allow-libc`; any
other library is a static library built for `wasm32-wasip1`
(`clang --target=wasm32-wasip1`, the WASI SDK) that `--link-static
NAME=libNAME.a` names.

- **The link.** `src/package_wasm.rs` (`link_c`) runs lld (`find_lld`:
  `COIL_LLD`, the release's `targets/lld`, or one on `PATH`) over the
  program's libraries, `libc.a` and `libcompiler_builtins.a` into a module
  of C alone, which exports each C function the program calls and the few
  the runtime takes from it (`coil_rt::c_exports`). The two archives come
  with the wasm32-wasip1 kit (`scripts/build_target_kit.py`). The program and the runtime go into that
  module as they go into an empty one otherwise
  (`coil-wasm/src/module.rs`, `Linked::absorb`): one memory, one shadow
  stack and one function table. The C library's allocator and the
  runtime's both take pages with `memory.grow`, and each tolerates the
  other's between two of its own. The end of the program runs the C
  library's exit handlers, so buffered `stdio` is written. A program that
  calls no C function links nothing.
- **Calls** are wasm calls. Compiled code gives the function its arguments
  as native code does (`coil-wasm/src/externs.rs`): numbers from its
  locals, and strings, arrays and structs packed by the runtime
  (`coil_rt::ffi_*`).
- **Callbacks.** A Coil function passed to C (a `fn` argument, with or
  without a `userdata`) is a thunk: a C function of the callback's type
  that hands its arguments as words to `coil_rt::cb_run`. Packaging makes
  one for each function the program can pass, and one per signature for a
  closure, which takes the closure from the `userdata`.
- **The wasm32 C ABI** (clang's): integers of 32 bits or less, pointers and
  `bool` as `i32`, 64-bit integers as `i64`, `float` and `double` as
  themselves; a struct of one scalar as that scalar, any other struct by a
  pointer to a copy, and a struct result of more than one scalar through a
  pointer passed first. Arguments after `...` go in a buffer on the shadow
  stack, each at its own size and alignment, whose address is the last
  argument: a Coil `int` is 64 bits, so `printf` takes it with `%lld`. Where the declaration has
  a 64-bit integer for C's 32-bit one (`int` for a C `int`, or a
  `userdata`, which Coil passes as the closure's word, for a `void *`),
  the call cuts the argument and widens a result as signed; any other difference is a packaging error. A callback
  takes and returns `int` as `int64_t`, as natively.
- **Not yet:** a struct after `...` (#3709), and `extern struct` fields of type
  `ptr` or `string` (their layout is the 64-bit one). C on
  `wasm32-unknown-emscripten` is linked by emcc ("Emscripten" below); on
  `wasm32-wasip1-threads` it is refused.

### Exported `extern fn`s

A program's `extern fn`s are exports of its module, by their C names, so a
page or another host calls them after startup (#3516). The host
instantiates the module with its WASI imports and calls `_start`: the
program's `main` runs (a program with no `main` runs only its startup),
and `_start` then returns instead of exiting, with the runtime attached
for the calls. Each call runs the body on that runtime as a native
library's C entry does (`coil-wasm/src/exports.rs`: the arguments as words
on the shadow stack, the signature word, the body's id), through
`coil_rt::wasi_export`. A class crosses as a handle, which `coil_handle_release` gives back.

| Coil | wasm |
|------|------|
| `int`, a class (`coil_handle`) | `i64` (a `BigInt` in JavaScript) |
| `float` | `f64` |
| `bool` | `i32` |
| `string`, `ptr`, an `extern struct` | `i32`, an address in the module's memory |

A string argument is a NUL-terminated string in the module's memory: the
host takes room with the exported `coil_wasm_alloc(n)` and gives it back
with `coil_wasm_free(p, n)`. A string result is an address whose text
stays valid until the next call returns one. A struct result is written
through a trailing `T *out`, as in C. A call after a panic returns 0.
`scripts/wasm/exports_host.mjs` is a Node host for
`scripts/wasm/exports.coil`; `tests/coil_runtime_wasm_cli.rs` and
`scripts/wasm_package_smoke.sh` run it.

### Frames a page drives

A browser draws only once the code returns, so a `while` loop in `main`
ends each turn with `task::next_frame()` (#3516). The page calls the
module's `coil_wasm_drive_frames()` before `_start`: `main` then starts as
a task of a scope that `_start` itself waits on (`coil_rt::wasi_drive`), and `next_frame` waits on a condition
of that run. When no task is ready and some wait for the frame, the
scheduler takes what IO and timers have ready without blocking, then ends
the frame (`ST_FRAME`): `_start` returns with
the runtime attached. Each `coil_wasm_frame()` notifies the condition
and runs to the next end of a frame: 1 while `main` runs, 0 once it
returned, -1 once it panicked (printed as `main`'s panic). The tasks'
parked calls stay with the runtime between frames, and exported `extern fn`s can be called between them. Tasks park their
frames here anyway, so nothing new parks.

Without `coil_wasm_drive_frames` (wasmtime, a plain WASI host), and in
every other runtime, `next_frame` yields as `task::yield_now` does and
`main` runs to its end. `scripts/wasm/frames_host.mjs` drives
`scripts/wasm/frames.coil` as a page would, in `scripts/wasm_package_smoke.sh`.

### Threads

`coil package --target wasm32-wasip1-threads` (#3519) packages for WASI
hosts that run wasi-threads: each thread is a new instance of the module on
one shared memory, started through `wasi.thread-spawn`. In the browser,
`coil package --target wasm32-unknown-emscripten --threads` does the same
with Emscripten's pthreads: a pool of 8 web workers made before `main`.

- **A thread** (`coil_rt::wasi_pthread_create`, `wasm_thread`) gets a block
  of its own with its state (what a module without threads keeps in fixed
  places: its runtime texts, the park fields, what it woke last) and its
  shadow stack. wasm globals are per instance: the stack pointer, the stack
  budget and the address of that state. Sleeping and waking are
  `memory.atomic.wait32` and `notify` (`coil_wasm_wait`, `coil_wasm_notify`),
  and the locks and conditions of the runtime are Coil over those two.
- **The data** is passive: an active segment would be copied again over
  live data by every new instance. The first instance copies it in, guarded
  by a word past it (`DATA_IN`).
- **Workers.** WASI says nothing about processors: without
  `COIL_MAX_WORKER_THREADS` the pool has 2.
- **The browser's memory.** The script creates the shared memory at the size
  the module was linked with: packaging raises that `initial` to what the
  program needs (`package_wasm::fit_script_memory`). `main` stays on the
  page's thread, so the page still drives frames; a join there waits as
  Emscripten waits on that thread, by spinning. A browser gives shared memory
  only to a page served cross-origin isolated
  (`Cross-Origin-Opener-Policy: same-origin`,
  `Cross-Origin-Embedder-Policy: require-corp`): without it the page prints
  those headers. V8 compiles a function first with its baseline compiler and
  switches only on the next call, so a thread that spends its whole run in
  one call of a long loop runs it unoptimized; work split into calls speeds
  up as expected.

C is not linked into a `wasm32-wasip1-threads` package yet (`--link-static`,
`extern "c"`); Emscripten links it with threads too. wasmtime runs the WASI
package with `-W threads=y -S threads=y` up to version 39; the command line
of 51 refuses `-S threads`. `scripts/wasm/threads_parity.py` (CI's `wasm
codegen parity` job) runs the tests that use threads on it against the build
without threads; `scripts/wasm/emscripten_smoke.sh` runs the browser build's
examples, the tests that need threads and the frame loop under Node, with and
without threads.

### Emscripten

`coil package --target wasm32-unknown-emscripten` packages a program for
the browser (#3515). It writes `APP.wasm` and `APP.js`, the script that
loads it; with `-o APP.html` (the default output) also a page that loads
that, with a `<canvas id="canvas">` and the program's output in a `<pre>`.
The page calls `coil_wasm_drive_frames()` before `main` and
`coil_wasm_frame()` from `requestAnimationFrame` until it returns 0 or -1,
so a frame loop runs as above, and `node APP.js` runs the program under
Node. An `extern fn` is `Module._name` in the script. emcc is needed only
for a program that calls C.

The program and the runtime written in Coil are compiled as for WASI and
added to a small C module emcc linked, `coil-web.wasm`
(`scripts/wasm/web_base.c`, built by `scripts/wasm/build_web_base.sh` and
shipped in the target's kit with its script, `coil-web.js`), the way a WASI
program is added to its C libraries:

- The module exports a `coil_wasi_NAME` for each WASI function the runtime
  calls, over Emscripten's C library and file system: descriptor 3 is `/`
  and 4 is the working directory. The compiled runtime calls those where a
  WASI module calls its imports.
- Emscripten's allocator hands out memory from the end of its data up, and
  the program's data follows that end. `__wasm_call_ctors`, which the script
  calls first, is replaced by a function that moves the end past the program
  (`coil_web_reserve`) and then calls the original. From then on both share
  memory through `sbrk`: the runtime takes its pages with `coil_web_pages`.
- `main` (`__main_argc_argv`) is replaced by one that hands over the
  arguments, runs the program and writes out a last line without a newline
  (`coil_web_flush`), since Emscripten prints whole lines.
- The stack is WASI's, 1 MiB at the bottom of memory (`--stack-first`;
  Emscripten's 64 KiB is too little), the export names stay whole
  (`DECLARE_ASM_MODULE_EXPORTS=0`), and memory grows.

A program that calls C (`--link-static`, `--link-arg`, or the C library)
has that module linked again by emcc, from `coil-web.o` with the flags in
`coil-web-flags.txt`, both in the kit too. With `--threads` the four files
are the kit's `coil-web-threads*`.

emcc is `COIL_EMCC`, else `emcc` on `PATH`; it brings
Emscripten's C library, and its script replaces the kit's. A `--link-arg` can name a port (`--link-arg -sUSE_SDL=3`
links SDL 3), so every C function the program calls is linked, whatever
its `extern` block's library; each is exported through wasm-ld
(`-Wl,--export=`), since in `EXPORTED_FUNCTIONS` a name Emscripten's own
JavaScript libraries define (`SDL_Init`, of its SDL 1) would export that one
instead. A function an `extern` block declares and the program never calls
is left out. Calls and callbacks are as above.

```
coil package --allow-dload SDL3 --root ../coil-sdl/src \
    --target wasm32-unknown-emscripten --link-arg -sUSE_SDL=3 -o demo.html demo.coil
```

`scripts/wasm/emscripten_smoke.sh` packages examples each way and runs
them under Node against native `coil`, drives `scripts/wasm/frames.coil`
through `scripts/wasm/emscripten_frames.cjs`, which does what the page
does, and runs `scripts/wasm/c_calls.coil` with a library emcc builds; CI's
`wasm codegen parity` job runs it with emsdk 7.0.5.

## How a module is built

`coil-wasm` compiles MIR to wasm (#3167). A package (`coil_wasm::coil_rt`) is
the program's bodies and the bodies of the runtime written in Coil
(`compiler/src/prelude/rt.coil`, [coil-runtime-aot.md](coil-runtime-aot.md))
that they reach, one wasm function each, in one module that has its own
memory and imports WASI preview 1 alone. A hello world is about 250 kB
(100 kB gzipped).

- **One more backend of the native ABI.** The program's bodies lower in
  `emit.rs` with the packaging host's context and object offsets, which are
  the ones `rt.coil` reads. A `coil_native_*` helper takes the call's
  `NativeCtx` as its first argument; one that stops the call sets
  `NativeCtx::bail`, which the code checks after the call and leaves through
  its bail exit (`coil_native_unwind` with the op's site, then zeros), as
  native code does. No wasm exception handling. Words are `i64` locals, a
  `float` on its bits; a body that returns two words returns two values
  (multi-value), and a tail call is `return_call`. The words a helper takes
  through a pointer go on the shadow stack (`__stack_pointer`), as do a
  body's `defer` homes.
- **The helpers** are thunks to the runtime's body for each
  (`RUNTIME_ENTRIES`), or to a `coil_rt::wasm_<name>` body where native code
  does the work in place (`wasm_int_op`, `wasm_cow_pin`, ...); a host native
  is its family's body. The runtime's bodies (`#[no_alloc]` functions of
  whole words) lower in `coil_rt.rs`, from the bodies `coil_rt::wasm_*`,
  the families, `init`, `finish` and `shutdown` reach. An entry is
  `(i64, i64) -> i64`, as the runtime calls a function value through
  `coil_rt_callN`. A `defer` pad is a function of its own that reads the
  homes the runtime recorded (`coil_rt::defer`), whose address its entry
  passes in `ret_hi`.
- **Control flow** is structured from the CFG as Ramsey's "Beyond Relooper":
  reverse postorder, dominator tree, loop headers and merge nodes, φ copies
  on each edge through temporaries.
- **In place, as native code does.** Counts of words whose type says they
  are objects are updated in the header (the runtime only for a last owner,
  an object another heap may name, or a word outside the heap's span). An
  indexed array gets a word view at its first access, kept in locals and
  dropped when the value is set again or after any call; element loads,
  number and object stores and `len` go through it. Pushes into an array of
  words with room, product slot loads and stores, enum tags and payloads,
  and unit variants (the heap's table) need no call either.
- **The map table's ops** run in place when their key mode is a constant
  (`coil-wasm/src/emit/maps.rs`, as `coil-native`'s `lower_map_op`;
  [native.md](native.md), "Map table ops"). wasm has no 64-bit high multiply,
  so the module gets one function of its own, `fold_mul`, ahead of the bodies.
- **Vector loops, as native code runs them.** A `VecLoop` of number lanes
  (a reduce, a map of stores, a map-push) is a loop in the body
  (`coil-wasm/src/emit/lanes.rs`, as `coil-native`'s `native_reduce`,
  `native_store` and `native_push`): a guard shows every element it reads
  or stores in its array's view (bounds and offsets within `±2^40`, so no
  sum overflows), then each lane computes all its values, folds and
  stores. A trap in lane `p` leaves it untouched and runs the rest from
  `p`, with the fold so far, on the runtime's lane code
  (`coil_native_vector`), which raises it; an access the guard cannot show
  runs the whole op there. `float` arrays the loop only loads and stores
  floats of may hold `f32`s: one loop per mix of storage. Stores and
  order-free int folds (`and`, `or`, `xor`, a min or max, and a sum of terms
  in `±2^52` from a fold in `±2^61`, at most 256 pairs a run) take pairs of
  lanes on SIMD128 `i64x2` / `f64x2` vectors; a pair that would trap runs
  lane by lane. Byte scans stay on the runtime, as in native code.
- **Data.** One memory: the shadow stack below 1 MiB, then the context, the
  runtime's state, the heap's state and class tables, the program's strings
  as objects, its constants, statics, the panic sites and the entry table,
  laid out as `define_coil_main` lays them out natively; each stretch that
  is not zeros is a data segment. `_start` runs `coil_rt::wasi_start` (the
  arguments, the environment and the preopened directories, then `init`),
  the program, `finish` after a panic, `shutdown`, and `proc_exit` with the
  status.
- **The C library is Coil** (the wasi block of `rt.coil`, `comptime if
  target::os() == "wasi"`). What the POSIX parts of the runtime call in C is
  a `coil_rt::wasi_<symbol>` body with Linux's records and flags: a C heap of
  power-of-two classes on `memory.grow`, `mmap` as fresh pages (nothing is
  given back), `write`/`read` on `fd_write`/`fd_read`, clocks, entropy,
  `getenv`/`setenv` on the module's own environment, and `open`, `statx`,
  directories, `rename`, `unlink`, symlinks under the directory the host
  preopened that holds the path (`.` for a relative one). Sockets, child
  processes and the current directory fail with `ENOSYS`, so the program
  gets an `Err` (`Other` for a `connect`, `listen` or `bind`, an address
  checked first by `wasi_inet_pton`); a program that handles a signal is told
  it is `Unsupported`; and every descriptor is ready for a wait on it.
  Doubles' `pow` is the C library's (Arm's algorithm, `wasi_pow`; its tables
  are `coil-wasm/src/pow_data.rs`, in the module only when something reaches
  it), within one unit in the last place of a native `pow` that multiplies
  fused; `fmod` is musl's, exact. A WASI import is an `extern` named
  `coil_wasi_<name>`; what the module does in place is `coil_wasm_*`
  (`memory.grow`, `memory.copy`, the state block).
- **Generators and tasks park their frames.** With no stacks to switch, a
  generator's body parks at each yield (`coil-wasm/src/park.rs`,
  `park::plan_yields`): it stores its words in a park record and returns,
  and a resume calls its entry again, which reloads them and goes on at the
  yield (`coil_rt::wasm_gen_run`, in `fiber_run`). The entry goes to the op
  it parked at through the header of each loop the op is in (`br_table` on
  the site), so the flow stays reducible. The helpers are
  `coil_rt::wasm_park_*`; the context's park fields are named by
  `coil_wasm_park_at`. A program that spawns tasks parks every frame that may
  wait (`park::plan`: a body that yields, waits, resumes a generator, makes an
  indirect call or calls a body that may park): a task's wait (`sched_block`)
  parks its frames back to the scheduler's loop, and `wasm_task_run` calls the
  task's entry again with the chain of records (each record holds the record
  of the callee that parked with it) and gives the waiting op its wake, or a
  cancel to unwind. A call that may park is never a tail call. The root runs
  the loop in place, as natively. An op of the host's that waits (I/O, a
  channel) runs again when its task goes on. A generator that waits on a task
  parks its own frames (`GEN_WAITS`, or `GEN_INNER` when a generator it
  resumed waits) and lets its resumer's park too; the resume then runs again
  with the task and enters the generator where it waited. A `defer`, a `drop`
  or a function C calls has the runtime's frames below it, which cannot park
  (`no_park` counts them): a task that waits there keeps its frames, and the
  other tasks run above it on the wasm stack (`sched_loop`, `T_HELD`) until it
  is ready. It goes on once what runs above it has returned; two that wait for
  each other that way stop the program with a message.
- **The stack budget.** An engine's stack overflow cannot be caught by the
  program, so compiled code keeps a budget of 384 KiB (under wasmtime's
  default 512 KiB), from which each call takes an estimate of its frame
  (`emit::Lower::frame_cost`). Past it the program panics with a stack
  overflow. The runtime's bodies that the program's code may run under
  (`coil_rt::calls_out`: a call of a function value, a `drop`, a task) take
  theirs from it too. A runtime body's values share locals where they do not
  live at once (`roots::share_locals`), which keeps those frames small.
- **Without threads, jobs run where they are waited for:** the module starts
  no worker (`G_WORKERS` 1), so a join, a `recv` on an empty channel and the
  end of `main` run the queued `thread::spawn` jobs one after another on a
  context of their own (`run_queued`). A wait nothing queued can end stops
  with a message. Threads that must run at the same time (a task that goes on
  while a thread blocks, say) do not.
- **Memory.** Counting (with the cycle collector, `coil_rt::cycles`, in the
  table when a type can close a cycle), Arena, NoFree and MarkSweep, and a
  strategy of the program's own: its hooks are bodies of the runtime
  (`coil-wasm/src/hooks.rs`).
- **The tracing collector's roots** (`--memory gc`, `coil-wasm/src/roots.rs`).
  wasm locals cannot be read from outside their function, so in such a
  program each function that may be on the stack while a collection runs has
  a frame on the shadow stack with a slot for every value that may be an
  object and is live across, or an operand of, an op that may collect. Each
  write of the local is also a write to its slot; the frame starts as zeros
  and goes with the function's own. The runtime's bodies get the same when a
  call through the table is reachable from them (`collecting`): only there
  can a safepoint run under them. The collector then reads the shadow stack
  from the global stack pointer (`coil_wasm_sp`, saved by
  `wasi_coil_rt_save`) up to its top as it reads a native stack,
  conservatively, and everything after that is `rt.coil`'s as it is
  elsewhere: the statics, the blocks its own allocator gave (which park
  records are, so a suspended generator's or task's words are found there)
  and the objects reached. A resume writes the slots of what it reloads.
  Loops check for a due collection on their back edges. A slot keeps its
  last value until the next write or the return, so an object can stay
  longer than its last use, as natively.
- **What it cannot have** stops the package with a list of what is missing:
  a C library with WASI threads, a struct after `...` in a C call, a body the
  emitter refuses (results of more than two words), a helper or C function
  with no body here. `COIL_WASM_REACH=1` names the chain of runtime bodies
  that reaches a missing C function. The `$words` call twins
  (`mir/wide_ret.rs`) are left out, and auto-par is off.
- **Tests.** `tests/coil_runtime_wasm_cli.rs` packages examples, runs them
  under Node (`COIL_TEST_NODE`, or `node` on `PATH`; without one it passes
  with a note) and compares stdout and status with `coil`, generators and
  threads among them; it also checks that the module imports WASI alone,
  that rings of objects are collected, that tasks take turns, that powers
  agree with `f64::powf`, that sockets fail, that `--memory gc` keeps what
  frames, generators, tasks and closures hold while the garbage goes, and
  that what the module lacks stops the package.

## Compiled code in the playground

`coil` built for wasm compiles a program's bodies too (`coil FILE`, `coil
run`, and `coil test`, whose default engine there is then native), into a
module of their own (`coil_wasm::compile_standalone`), and runs them mixed
with the MIR interpreter on its own Rust runtime.

- **The handshake.** The module imports what it needs from the running `coil`
  instance: `env.memory`, `env.__indirect_function_table`, the globals
  `env.__stack_pointer` and `env.table_base`, every `coil_native_*` helper
  by name, and each host native it calls straight as `direct.<table index>`
  (the function at that index of `coil`'s table). `coil.wasm` exports a
  growable table and its stack pointer for this (`build.rs`). Its data sits
  in a buffer `coil` allocates (and keeps), so its address is known when the
  code is compiled. It goes through a file only such a host
  provides, `/.coil-wasm-code` (`coil_wasm::loader`): `coil` writes the
  number of entry functions (a little-endian `u32`) and the module, the host
  grows the table, instantiates the module with its entries at the old end
  and answers with that index (an `i32`, `-1` when it did not load). A host
  without the file, or `COIL_WASM_CODEGEN=0`, interprets. The website's
  `run-coil.mjs` is such a host; it compiles the module synchronously,
  which browsers allow in a Web Worker.
- **Offsets.** Context offsets are `machine::native::WASM_ABI`'s
  (`WASM_ABI_VERSION` 5) and object offsets `machine::native::wasm_layout`'s,
  which probes real objects.
- **Mixed with the interpreter.** A body the emitter refuses (generators that
  return two words, results of more than two words, wide lane operations,
  bodies with no entry id and their callers, irreducible flow) runs on the
  interpreter: compiled code calls it through `coil_native_call_pc`, and the
  interpreter's direct `Call` of a compiled body enters its code. A panic in a
  compiled body with `defer`s hands its homes to the body's cleanup pad, which
  runs on the interpreter (`coil_native_defer_pc`). A call past the stack
  budget (`coil_wasm::STACK_BUDGET`, 256 KiB) runs on the interpreter with
  every call it makes (`coil_native_interp_pc`), whose frames are on the heap.
- **Parking.** Compiled frames park as the interpreter's do
  (`machine::native::parks`): each on the way out stores its values and homes
  in a park record (`coil_native_park_frame`), which takes its callee's state,
  and a resume enters the outermost frame again (`coil_native_park_take`,
  `coil_native_park_how`).
