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
| Threads | No OS threads, except in a program packaged for `wasm32-wasip1-threads` ("Threads" below). The reactor starts no workers (`host_threads::TARGET_NO_THREADS`): `join`, a `recv` on an empty channel and the end of `main` run queued `thread::spawn` jobs on the current thread. A spawned thread therefore runs when something waits for it, not at once; output interleaving differs from native. A wait nothing can satisfy fails (`JoinFailed`, `Disconnected`) instead of hanging. Auto-par runs sequentially. |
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
("On the runtime written in Coil" below), with no Rust in it.

What that module cannot have yet (signals, a memory strategy of the
program's own) is packaged with the **runner** instead, with a note that
lists what is missing: `coil-embed` built for `wasm32-wasip1`, which runs the
program's MIR on the interpreter, with the program inside it, and the
program's bodies compiled to wasm functions ("Compiled code" below).
`--runner PATH`, `--no-aot` and
`COIL_WASM_CODEGEN=0` (the interpreter alone) ask for the runner; `--runtime
coil` makes a missing part an error. Emscripten packages are built the same
way ("Emscripten" below); the targets with threads are the runner's.
What differs from a native build is the table above (C only when linked
into the module, no sockets, child processes or OS threads; files only
where the host preopens them).

- **Runner.** `cargo build --release --target wasm32-wasip1 -p coil-embed`
  (about 1.3 MB). On wasm `coil-embed` depends on `coil-mir-interp`, not
  `coil-native`, and installs the MIR with `coil_mir_interp::install_section`.
  `coil package` finds it as `coil-embed.wasm` in the target's kit directory,
  `wasm32-wasip1/` under `COIL_TARGETS_DIR`, `targets/` beside `coil`,
  `$COIL_HOME/targets` or `~/.coil/targets`, or takes `--runner PATH`.
  Releases publish it as `coil-embed-wasm32-wasip1.wasm`.
- **Where the program goes.** A module cannot carry bytes after its end the
  way an ELF or PE file can, and a WASI program cannot read its own module.
  `src/package_wasm.rs` adds the package (the archive with its MIR section and
  the usual trailer) as one more active data segment at the end of the
  module's initial memory, raises the memory's minimum by the pages it needs,
  and bumps the data count. wasi-libc's heap ends at `__heap_end`, where the
  initial memory ended at link time, and grows with `memory.grow` past the new
  minimum, so nothing allocates over it. The runner learns the address and
  length from its payload slot: a static that starts with the magic
  `coil-wasm-pkg:v1`, which packaging finds in the module's data and fills in
  (an unpackaged runner holds a sentinel and refuses to start).
- **Grants and arguments** work as for native packages: grants are fixed when
  it is packaged (`-A`, `--allow-read`, ...), and the program's arguments are
  the host's (`wasmtime app.wasm a b`). The host decides which directories
  the program can reach (`wasmtime --dir .`).
- `--ffi-native` and `--emit obj|lib` are refused for this target.
  `--link-static` and `--link-arg` link C into the module ("Linking C"); a
  program that calls any other library packages with a note and fails at
  the call.
- CI's `wasm codegen parity` job packages each file of `tests/` and compares
  the module's output and status under Node with native `coil`
  (`scripts/wasm_codegen_parity.py COIL native`), and packages a
  cross-section of `examples/` with the runner, interpreted and compiled
  (`scripts/wasm_package_smoke.sh`).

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
  with the wasm32-wasip1 kit. The program and the runtime go into that
  module as they go into an empty one otherwise
  (`coil-wasm/src/module.rs`, `Runner::absorb`): one memory, one shadow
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
- **Not yet:** a struct after `...`, and `extern struct` fields of type
  `ptr` or `string` (their layout is the 64-bit one). C on
  `wasm32-unknown-emscripten` is linked by emcc ("Emscripten" below).

On the runner (`--runner PATH`, `--no-aot`) the link is of the runner
itself: `link_runner` links `crt1-command.o`, `coil-embed.o` (its Rust code
as one relocatable object, from `scripts/wasm/build_runner_object.py`), the
libraries and the C library again, and `coil_wasm::add_c_calls` appends a
call stub per signature and 16 thunks per callback signature, which
`machine::install_wasm_link` finds through the runner's link slot
(`coil-wasm-ffi:v1`).

### Exported `extern fn`s

A program's `extern fn`s are exports of its module, by their C names, so a
page or another host calls them after startup (#3516). The host
instantiates the module with its WASI imports and calls `_start`: the
program's `main` runs (a program with no `main` runs only its startup),
and `_start` then returns instead of exiting, with the runtime attached
for the calls. Each call runs the body on that runtime as a native
library's C entry does (`coil-wasm/src/exports.rs`: the arguments as words
on the shadow stack, the signature word, the body's id): through
`coil_rt::wasi_export`, or `coil_native_export` in the runner. A class
crosses as a handle, which `coil_handle_release` gives back.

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
`scripts/wasm/exports.coil`; `tests/coil_runtime_wasm_cli.rs` runs it, and
`scripts/wasm_package_smoke.sh` with the runner.

### Frames a page drives

A browser draws only once the code returns, so a `while` loop in `main`
ends each turn with `task::next_frame()` (#3516). The page calls the
module's `coil_wasm_drive_frames()` before `_start`: `main` then starts as
a task of a scope that `_start` itself waits on (`coil_rt::wasi_drive`; the
runner's is `Driver::start_frames`), and `next_frame` waits on a condition
of that run. When no task is ready and some wait for the frame, the
scheduler takes what IO and timers have ready without blocking, then ends
the frame (`ST_FRAME`, the runner's `STATUS_FRAME`): `_start` returns with
the runtime attached. Each `coil_wasm_frame()` notifies the condition
and runs to the next end of a frame: 1 while `main` runs, 0 once it
returned, -1 once it panicked (printed as `main`'s panic). The tasks'
parked calls stay with the runtime between frames, and exported `extern fn`s can be called between them. Tasks park their
frames here anyway, compiled or interpreted, so nothing new parks.

Without `coil_wasm_drive_frames` (wasmtime, a plain WASI host), and in
every other runtime, `next_frame` yields as `task::yield_now` does and
`main` runs to its end. `scripts/wasm/frames_host.mjs` drives
`scripts/wasm/frames.coil` as a page would, in `scripts/wasm_package_smoke.sh`.

### Threads

`coil package --target wasm32-wasip1-threads` (#3519) packages for WASI
hosts that run wasi-threads: each thread is a new instance of the module on
one shared memory, started through `wasi.thread-spawn`. Its runner is
`coil-embed` built for that triple (the `wasm32-wasip1-threads` kit). The
runner imports a shared memory and its stack and thread-local block are per
instance, as rustc's target sets them up; wasm globals are per instance too,
so compiled code's globals need nothing more. `machine/build.rs` sets
`cfg(coil_wasm_threads)` for the triple (stable rustc reports no
`target_feature = "atomics"` there), and with it the reactor starts its
workers as natively. Without `COIL_MAX_WORKER_THREADS` the pool has 2
workers, since WASI reports one core.

Packaging can't add an active data segment to a shared memory, since every
new instance would copy it again over live data. The package goes in as a
passive segment, and a new start function copies it in once, guarded by a
word past it (an atomic compare-exchange), then calls the runner's own start
function (its `__wasm_init_memory`). The code generator reads the runner's
data from its passive segments through where that function copies them
(`Runner::passive_addresses`).

In the browser, `coil package --target wasm32-unknown-emscripten --threads`
packages on the Emscripten runner built with threads
(`coil-embed-threads.wasm` and its script in the Emscripten kit, from
`scripts/wasm/build_emscripten_threads.sh`). Rust's prebuilt standard library
for that triple has no atomics, so the script builds it again on a pinned
nightly (`-Zbuild-std`) with atomics and links with `-pthread` and a pool of
8 web workers made before `main`. The runner imports its shared memory, which
the script creates at the size it was linked with: packaging raises that
`initial` to what the package needs (`package_wasm::fit_script_memory`).
`main` stays on the page's thread, so the page still drives frames; a join
there waits as Emscripten waits on that thread, by spinning. A browser gives
shared memory only to a page served cross-origin isolated
(`Cross-Origin-Opener-Policy: same-origin`,
`Cross-Origin-Embedder-Policy: require-corp`): without it the page prints
those headers. V8 compiles a function first with its baseline compiler and
switches only on the next call, so a thread that spends its whole run in one
call of a long loop runs it unoptimized; work split into calls speeds up as
expected (four threads, 3.7 s to 1.45 s in Chromium on four cores).

Not yet on either target: linking C (`--link-static`, `extern "c"`) and
`--runtime coil`, both refused. wasmtime runs it with `-W threads=y
-S threads=y` up to version 39; the command line of 51 refuses `-S threads`.
`scripts/wasm/threads_parity.py` (CI's `wasm codegen parity` job) runs the
tests that use threads on it against the build without threads;
`scripts/wasm/emscripten_smoke.sh` with the threaded runner as its fourth
argument runs the browser build's examples, the tests that need threads and
the frame loop under Node.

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
`coil-web-flags.txt`, both in the kit too.

What needs the runner (above) gets `coil-embed` built for the target
(`cargo build --release --target wasm32-unknown-emscripten -p coil-embed`
with emsdk on `PATH`), which emcc links: `coil_embed.wasm` and the script
that loads it, `coil-embed.js`, beside it (in the target's kit,
`coil-embed.wasm` and `coil-embed.js`). Packaging places the program in
the runner's memory as for WASI. Its runtime is the wasm one (`cfg(target_family = "wasm")`: one thread,
parked tasks, no fibers); Emscripten's own libc and its JavaScript give
the system calls. What differs from WASI:

- emcc links the runner with `--stack-first` and WASI's 1 MiB stack
  (Emscripten's 64 KiB is too little), keeps its export names whole
  (`DECLARE_ASM_MODULE_EXPORTS=0`) and lets memory grow.
- The runner's data statics are not exported, so packaging finds
  `COIL_WASM_ABI` and `COIL_WASM_DIRECT` through `COIL_WASM_MARKS`, a
  struct of their addresses after a magic, and reads memory across the
  data segments Binaryen split.
- Emscripten's `malloc` grows from the end of the data up through all of
  memory, over the program packaging placed there: before the program
  starts the runner allocates and keeps one block that covers it
  (`reserve_package`).
- A stdio stream uses descriptor 0, 1 or 2 itself, as on WASI: closing a
  copy would write out the terminal's partial line. Emscripten prints
  whole lines, so a last line without its newline gets one; the runner
  writes it out when the program ends or returns to the page.

For a program that calls C the runner is linked again by emcc, not lld: from `coil-embed.o` and
`libcompiler_builtins.a` with the flags rustc gave emcc (`emcc-flags.txt`),
all three written by `scripts/wasm/build_runner_object.py --triple
wasm32-unknown-emscripten` and shipped in the kit.

Either way emcc is `COIL_EMCC`, else `emcc` on `PATH`; it brings
Emscripten's C library, and its script replaces the kit's. A `--link-arg` can name a port (`--link-arg -sUSE_SDL=3`
links SDL 3), so every C function the program calls is linked, whatever
its `extern` block's library; each is exported through wasm-ld
(`-Wl,--export=`), since in `EXPORTED_FUNCTIONS` a name Emscripten's own
JavaScript libraries define (`SDL_Init`, of its SDL 1) would export that one
instead. A function an `extern` block declares and the program never calls
is left out; declaring it works, a call fails (`MISSING_SYMBOL`, `machine/src/ffi/call.rs`). Calls,
stubs, callbacks and adapters are as above.

```
coil package --allow-dload SDL3 --root ../coil-sdl/src \
    --target wasm32-unknown-emscripten --link-arg -sUSE_SDL=3 -o demo.html demo.coil
```

`scripts/wasm/emscripten_smoke.sh` packages examples each way and runs
them under Node against native `coil`, drives `scripts/wasm/frames.coil`
through `scripts/wasm/emscripten_frames.cjs`, which does what the page
does, and runs `scripts/wasm/c_calls.coil` with a library emcc builds; CI's
`wasm codegen parity` job runs it with emsdk 7.0.5.

### Rebuilding MarkSweep packages

The MarkSweep lifecycle fixes apply to applications packaged with the
current `coil` and its matching WASI target kit. Each `.wasm` embeds its
runner. Updating the kit leaves existing applications unchanged. Older
packages can retain objects across repeated collections when a sweep
would run a callback. This can also happen with an older compiled runner
even when the packager supplied a callback proof.

Repackage the original source with the same imports, grants and build
options. For example, with the current kit installed, run
`coil package app.coil --target wasm32-wasip1 --memory gc -o app-new.wasm`.
Keep `--no-aot` for interpreter-only builds. If specifying `--runner`,
use the matching unpackaged `coil-embed.wasm`. If you only have the
application module, request a rebuilt module from its producer.

Rebuilding does not make every callback eligible. The synchronous sweep
checks below still apply. A sweep that cannot prove the whole callback
batch safe retains the objects, potentially until shutdown.

## Compiled code

`coil package --target wasm32-wasip1` compiles the program's MIR to wasm
(`coil-wasm`, #3167): one wasm function per body, merged into the runner.
`--no-aot` (or `COIL_WASM_CODEGEN=0`) turns it off, leaving every body on
the interpreter;
`COIL_WASM_REFUSALS=1` lists the bodies left to the interpreter, and why.

- **Parity.** CI's `wasm codegen parity` job
  (`scripts/wasm_codegen_parity.py`) runs every corpus file natively and as
  a package on the runtime written in Coil under Node, and compares stdout
  and the exit code. `// @skip wasm-coil <why>` skips a file.

- **One more backend of the native ABI.** Compiled code calls the runtime's
  `coil_native_*` helpers, which the runner exports, with the call's
  `NativeCtx` as the first argument; a helper that stops the call sets
  `NativeCtx::bail`, which the code checks after the call and leaves through
  its bail exit (`coil_native_unwind` with the op's site, then zeros), as
  native code does. No wasm exception handling. Words are `i64` locals, a
  `float` on its bits; a body that returns two words returns two values
  (multi-value), and a tail call is `return_call`. The words a helper takes
  through a pointer go on the runner's shadow stack (`__stack_pointer`,
  exported by `coil-embed/build.rs`), as do a body's `defer` homes.
- **Control flow** is structured from the CFG as Ramsey's "Beyond Relooper":
  reverse postorder, dominator tree, loop headers and merge nodes, φ copies
  on each edge through temporaries. A body with irreducible flow runs on the
  interpreter.
- **Merging, not linking.** `coil_wasm::compile` reads the runner (its
  types, imports, function table, globals and exports) and appends the
  functions after its own, so no index moves: per body its function and an
  entry wrapper of the runtime's `NativeEntryFn` type `(ctx, *const u64) ->
  u64`, which goes in the function table (grown to hold it), plus one global,
  the stack budget. Context offsets come from the runner itself:
  `machine::native::WASM_ABI`, exported as `COIL_WASM_ABI`, which packaging
  reads from the runner's data, so they are the wasm32 build's
  (`WASM_ABI_VERSION` 5).
- **Mixed with the interpreter.** A body the emitter refuses runs on the
  interpreter. Packaging writes a code table after the package (magic
  `CWC1`: each compiled body's entry id and table index, then the panic sites
  the code names) and its address in the runner's code slot
  (`coil-wasm-cod:v1`). `coil_mir_interp::install_section_mixed` installs
  those entries in place of the interpreter's, and the interpreter's direct
  `Call` of a compiled body enters its code. Compiled code calls an
  interpreted body through `coil_native_call_pc`. A panic in a compiled body
  with `defer`s hands its homes to the body's cleanup pad, which runs on the
  interpreter (`coil_native_defer_pc`).
- **Parking, compiled.** Generators and tasks park their calls on the
  heap here (`machine::native::parks`), and compiled frames park as the
  interpreter's do (`coil-wasm/src/park.rs`). A body *may park* when it
  yields, waits (a host native that is not a leaf), resumes a generator,
  makes an indirect call, or calls a body that may park or that runs on the
  interpreter; each such op starts a block of its own. A call that parks
  sets `NativeCtx::park` (or leaves `parked` set, `bail` at `BAIL_PARKED`):
  each compiled frame on the way out stores every value and its homes in a
  park record (`coil_native_park_frame`), which takes its callee's state,
  and returns; the interpreter keeps a compiled callee's state with its
  frames. A resume enters the outermost frame again: the entry takes its
  record (`coil_native_park_take`), reloads the values and goes to the op
  it parked at through the header of each loop the op is in (`br_table`
  on the site), so the flow stays reducible. There a call runs again and
  its callee goes on with its own state; the op that parked takes how the
  resume goes on (`coil_native_park_how`: a word, a retry, or the unwind
  of a close or a cancel). Indirect calls enter the value's body as a
  direct call (`coil_native_call_apply`), so a wait in a closure parks too.
  A call that may park is never a tail call. Before a yield, a generator
  with counted homes copies them into its park record and names them in
  `gen_homes`, as native code names its frame's.
- **Stack.** An engine's stack overflow cannot be caught by the program, so
  compiled code keeps a budget, `coil_wasm::STACK_BUDGET` (256 KiB, under
  wasmtime's default 512 KiB), from which each call takes an estimate of its
  frame. A call past it runs on the interpreter with every call it makes
  (`coil_native_interp_pc`), whose frames are on the heap: a wasm package
  recurses as deep as the interpreter does.
- **In place, as native code does.** Counts of words whose type says they
  are objects are updated in the header (the runtime only for a last owner,
  an object another heap may name, or a word outside the heap's span;
  wasm32 objects may be 4-aligned, so no alignment test). An indexed array
  gets a word view (`coil_native_view`) at its first access, kept in locals
  and dropped when the value is set again or after any call; element loads,
  number and object stores and `len` go through it. Pushes into an array of
  words with room, product slot loads and stores, enum tags and payloads,
  and unit variants (the heap's table) need no call either. The object
  offsets come from `machine::native::wasm_layout`, which probes real
  objects as native code's offsets do; packaging cannot probe the wasm32
  build, so they are written down as `WASM32_LAYOUT`, carried in
  `WASM_ABI`, and the runner compares them with its own probe before it
  runs compiled code (and names the probed values when they differ).
- **Host natives, as native code runs them.** The map table's ops run in
  place when their key mode is a constant (`coil-wasm/src/emit/maps.rs`, as
  `coil-native`'s `lower_map_op`; [native.md](native.md), "Map table
  ops"): `map_len`, `map_live`, `map_probe` from a key's home, `map_find`,
  `map_upsert` and `map_put` (an absent key registered, and for a put
  appended with its value, when no growth is due and the storage has room),
  a string's `hash` (its cached word, or its bytes hashed here and cached)
  and `hash_combine`. wasm has no 64-bit high multiply, so the module gets
  one function of its own, `fold_mul`, ahead of the bodies. Anything else
  is the host call: straight to the native's function for a plain native
  whose result is a number (the runner lists its candidates as
  `COIL_WASM_DIRECT`, function table indices in its data, which packaging
  resolves through the element segment and checks against the
  `HostValueFn` type), else `coil_native_host`.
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
  floats of may hold `f32`s: one loop per mix of storage, as native code
  takes them. Stores and order-free int folds (`and`, `or`, `xor`, a min or
  max, and a sum of terms in `±2^52` from a fold in `±2^61`, at most 256
  pairs a run) take pairs of lanes on SIMD128 `i64x2` / `f64x2` vectors;
  a pair that would trap runs lane by lane. Byte scans stay on the
  runtime, as in native code; the runner is built with `+simd128`
  (`.cargo/config.toml`), so its scans and lane code vectorize. Scalar
  element loads and stores of byte and `f32` arrays go through their view
  in place too.
- **Data.** Constant data compiled code reads, a vector loop's or byte
  scan's program for `coil_native_vector`, sits in the code table, which
  packaging places first, at the end of the runner's initial memory (the
  package follows it): its address is known when the code is compiled
  (`coil_wasm::TABLE_DATA`).
- **Compiled code in the playground.** `coil` built for wasm compiles a
  program's bodies too (`coil FILE`, `coil run`, and `coil test`, whose
  default engine there is then native), into a module of their own
  (`coil_wasm::compile_standalone`) rather than one merged into a runner.
  The module imports what it needs from the running `coil` instance:
  `env.memory`, `env.__indirect_function_table`, the globals
  `env.__stack_pointer` and `env.table_base`, every `coil_native_*` helper
  by name, and each host native it calls straight as `direct.<table index>`
  (the function at that index of `coil`'s table). `coil.wasm` exports a
  growable table and its stack pointer for this (`build.rs`). Its data sits
  in a buffer `coil` allocates (and keeps), so its address is known when the
  code is compiled. The handshake goes through a file only such a host
  provides, `/.coil-wasm-code` (`coil_wasm::loader`): `coil` writes the
  number of entry functions (a little-endian `u32`) and the module, the host
  grows the table, instantiates the module with its entries at the old end
  and answers with that index (an `i32`, `-1` when it did not load), and the
  program runs mixed with the interpreter as a package does. A host without
  the file, or `COIL_WASM_CODEGEN=0`, interprets. The website's
  `run-coil.mjs` is such a host; it compiles the module synchronously,
  which browsers allow in a Web Worker.
- **Call twins.** A wasm package leaves out the `$words` call twins
  (`mir/wide_ret.rs`) that take and return small tuples as words: compiled
  code calls only bodies with an entry id, and a twin has none, so each one
  and every caller of it would run on the interpreter (99% of the bodies
  refused over `tests/` before). MarkSweep packages keep them for the
  managed pair returns below; `COIL_WASM_WIDE_TWINS=1` keeps them in any
  package, for the scripts that test mixed packages. The `$own` twins
  (`rc_insert::owning_tail_twins`: a body that owns its parameters, for a
  call whose argument dies there) get an entry id of their own
  (`package_wasm::twin_entries`, the twin's label + 1) when every call
  enters them with the base's arity and result words, one or two; a twin
  no call enters once counts are inserted is dropped
  (`rc_insert::drop_unused_twins`).
- **Managed pair returns.** In standalone MarkSweep packages a zero-argument
  function returning a boxed pair may have a direct-call `$words` twin.
  It receives a distinct package dispatch ID only when the original entry
  is unambiguous, every return supplies two heap references and every use
  directly receives both typed words. Source sites still use the original
  function ID. This lets ordinary compiled callers use the existing parked
  generator census. Mixed and incomplete chains retain their usual checks.
- **Direct yields after a mixed call.** A standalone compiled main may
  explicitly collect after an interpreted helper returns. The runner checks
  the main spill, call records and absence of live interpreter buffers.
  A sole interpreted main can also explicitly collect when its register
  and empty scratch buffers account for every live interpreter registration
  and no compiled caller, loan or argument remains outstanding.
  With no scheduler owners, the driver checks each heap coroutine against
  the active handles. Each suspension needs its own direct yield record
  with matching entry, generation, state and homes. The interpreter must
  publish its entire single frame and scratch buffer, with no child call,
  pending send or mixed caller state. Compiled generators supply their
  complete register and home spills independently. Finished handles
  must have no remaining frame. Missing records or an insufficient snapshot
  budget defer collection. This does not authorize pressure polls or waits.
- **Delegated yields.** In this mixed main census a compiled generator
  with a single typed `yield from` site may offer its child's handle via
  `coil_wasi_offer_delegate_v1`. The runner records the child's suspension
  generation and state. The driver must find the same independent child
  publication in the heap walk. A resume through an alias invalidates the
  link. Tracing cannot sweep a counted delegator, so its verified child
  edge cannot trigger a close. A second level of delegation, an interpreted
  delegator or a missing helper stays conservative.
- **Vector aliases in mixed main.** For explicit collection a local traced
  vector of single pointer words can retain a counted generator when both
  addresses occur in the active snapshot. The vector is itself a direct
  root, so the sweep cannot release its elements. Each generator still
  needs an independent current park or a verified frame-free completion.
  Pinned or shared edges and vectors absent from the active snapshot
  remain outside this exception.
- **Tracing allocations.** The compiled nursery image has a counted
  header. A tracing heap with a bound synchronous proof covering every
  drop body closes the inline gate. Its boxes and instances use the same
  Coil birth policy as the interpreter. Missing and partial proofs keep
  the legacy allocation protocol. Its counted boxes may release children
  on the ordinary release path even when a sweep must decline. This is a
  compatibility limit. It does not guarantee timely collection for older
  payloads. The gate never authorizes callbacks.
- **Synchronous sweep callbacks.** For an explicit MarkSweep request with
  a complete caller snapshot, the packager can supply an optional table
  of scalar drops and their acyclic, direct, zero-argument helpers. The
  runner reconstructs it from final MIR, checks the actual entry and code
  slots, and requires scalar static slots. Old packagers and runners keep
  the callback-free rule. The archive format is unchanged.
  Only integer constants, static loads and stores, addition,
  receiver keepalive, direct integer reads of the held receiver and
  verified helper calls are admitted in straight-line code. A drop may
  also compare integers and branch once. Both arms must reach the same
  return directly or through one straight-line block each. The proof
  covers both arms, including all receiver fields and static slots,
  even when only one arm runs. Helpers stay single-block.
  The runner derives the highest
  field read from the bound body. Before releasing any edges the
  collector checks that each selected receiver is a scalar leaf and
  contains every requested slot. Helpers cannot read the receiver.
  A read through another object or a field write still prevents the
  synchronous sweep. No parking,
  indirect calls, recursion, nested collection, resurrection, explicit
  panic or managed allocation is admitted. Pressure collection cannot
  enter callbacks.

  Synchronous admission requires empty callback and deferred-release
  queues. Returning a temporary hold also drains pending zero counts and
  ownership handoffs. Their descendants lie outside the projected batch,
  so outstanding work stays on the ordinary release path.
  Before mutation the collector checks the entire selected set against
  Coil's release hooks and cleanup sequence. Every counted edge in this
  path must reach a certified local leaf instance. Repeated edges consume
  separate counts and the last release determines callback order. A single
  uncertified callback blocks the entire sweep. The driver holds the whole
  batch through invocation and claims each drop immediately before entry.
  On a checked addition overflow it skips later claims, releases the holds
  and exits with the language error. Terminal host traps cannot return to
  this cleanup. A subsequent sweep always requires fresh publication.
  Run `scripts/wasm_sync_drop.sh COIL RUNNER_WASM STDLIB_ROOT` for the
  ordered, mixed-eligibility, deferred-release and overflow cases.
- **Explicit finalizer calls** use the same `coil_native_claim` as MIR before
  calling a compiled, non-suspending `drop` with one receiver and a single
  result word. A zero claim skips the call and returns zero. The caller
  retains its frame for panic cleanup, even in tail position. A call that
  could park stays on MIR because resuming it would repeat the claim.
- **Three-word vector operations.** Packaged runners with the respective
  typed wide helpers can append, read or replace a flat `(HeapRef, HeapRef, I64)`
  lane element. The [handoff notes](reclamation-handoff.md#three-word-vector-append)
  cover scratch buffers, borrowed reads and repeated owners.
- **Not compiled yet** (they run on the interpreter): generators that
  return two words, results of more than two words, other wide lane
  operations, bodies with no entry id and their callers (MarkSweep `$words`
  twins), and other explicit `drop` calls. `COIL_WASM_REFUSALS=1` names
  them, and `scripts/wasm_codegen_parity.py --max-refused N` fails a run
  that refuses more.

## On the runtime written in Coil

`coil package --target wasm32-wasip1 app.coil` writes a
module with no Rust code and no interpreter in it: the program's bodies and
the bodies of the runtime written in Coil (`compiler/src/prelude/rt.coil`,
[coil-runtime-aot.md](coil-runtime-aot.md)) that they reach, compiled to wasm
functions in one module that has its own memory and imports WASI preview 1
alone. A hello world is about 250 kB (100 kB gzipped), against about
2 MB for the runner's package.

- **Building it** (`coil-wasm/src/coil_rt.rs`). The program's bodies lower
  as for the runner (`emit.rs`, with `Env::coil_rt` set), with the packaging
  host's context and object offsets, which are the ones `rt.coil` reads. Each
  `coil_native_*` helper they call is a thunk to the runtime's body for it
  (`RUNTIME_ENTRIES`), or to a `coil_rt::wasm_<name>` body where native code
  does the work in place (`wasm_int_op`, `wasm_cow_pin`, ...); a host native
  is its family's body. The runtime's bodies (`#[no_alloc]` functions of
  whole words) lower in the same file, from the bodies `coil_rt::wasm_*`,
  the families, `init`, `finish` and `shutdown` reach. An entry is
  `(i64, i64) -> i64`, as the runtime calls a function value through
  `coil_rt_callN`. A `defer` pad is a function of its own that reads the
  homes the runtime recorded (`coil_rt::defer`), whose address its entry
  passes in `ret_hi`.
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
  gets the `Err` the runner's gives (`Other` for a `connect`, `listen` or
  `bind`, an address checked first by `wasi_inet_pton`), and every
  descriptor is ready for a wait on it. Doubles' `pow` is the C library's
  (Arm's algorithm, `wasi_pow`; its tables are `coil-wasm/src/pow_data.rs`,
  in the module only when something reaches it), bit for bit what the
  runner's gives and within one unit in the last place of a native `pow`
  that multiplies fused; `fmod` is musl's, exact. Locks are no-ops on one
  thread. A WASI import is an `extern` named `coil_wasi_<name>`; what the
  module does in place is `coil_wasm_*` (`memory.grow`, `memory.copy`, the
  state block).
- **Generators and tasks park their frames.** With no stacks to switch, a
  generator's body parks at each yield as compiled code parks for the
  runner (`coil-wasm/src/park.rs`, `park::plan_yields`): it stores its words
  in a park record and returns, and a resume calls its entry again, which
  reloads them and goes on at the yield (`coil_rt::wasm_gen_run`, in
  `fiber_run`). The helpers are `coil_rt::wasm_park_*`; the context's park
  fields are named by `coil_wasm_park_at`. A program that spawns tasks parks
  every frame that may wait, as for the runner (`park::plan`): a task's wait
  (`sched_block`) parks its frames back to the scheduler's loop, and
  `wasm_task_run` calls the task's entry again with the chain of records
  (each record holds the record of the callee that parked with it) and
  gives the waiting op its wake, or a cancel to unwind. The root runs the
  loop in place, as natively. An op of the
  host's that waits (I/O, a channel) runs again when its task goes on. A
  generator that waits on a task parks its own frames (`GEN_WAITS`, or
  `GEN_INNER` when a generator it resumed waits) and lets its resumer's
  park too; the resume then runs again with the task and enters the
  generator where it waited. A `defer`, a `drop` or a function C calls has
  the runtime's frames below it, which cannot park (`no_park` counts them):
  a task that waits there keeps its frames, and the other tasks run above
  it on the wasm stack (`sched_loop`, `T_HELD`) until it is ready. It goes
  on once what runs above it has returned; two that wait for each other
  that way stop the program with a message.
- **The stack budget** is the runner's (`emit::Lower::frame_cost`), 384 KiB
  here. The runtime's bodies that the program's code may run under
  (`coil_rt::calls_out`: a call of a function value, a `drop`, a task) take
  theirs from it too, so recursion through a function value ends in the
  stack overflow panic and not in the host's error. A runtime body's values
  share locals where they do not live at once (`roots::share_locals`), which
  keeps those frames small.
- **Threads run where they are waited for**, as the runner's reactor runs
  them: the module starts no worker (`G_WORKERS` 1, as
  `em_set_worker_threads(0)`), so a join, a `recv` on an empty channel and
  the end of `main` run the queued `thread::spawn` jobs one after another
  on a context of their own (`run_queued`). A wait nothing queued can end
  stops with a message. Threads that must run at the same time (a task
  that goes on while a thread blocks, say) do not.
- **Memory.** Counting (with the cycle collector, `coil_rt::cycles`, in the
  table when a type can close a cycle), Arena, NoFree and MarkSweep.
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
- **What it cannot have** is packaged with the runner and a note that lists
  it, or stops the package under `--runtime coil`: a C function with no wasi
  body, a helper with no body, a body the emitter refuses (results of more
  than two words), signals and a strategy of the
  program's own (its hooks are bodies the native backend compiles into each
  allocation, count and slab operation; nothing here does).
  `COIL_WASM_REACH=1` names the chain of runtime bodies that reaches a
  missing C function.
- **Not there yet.** Signals, a memory strategy of the program's own,
  and recursion past compiled code's stack budget (no interpreter
  to continue on: it panics with a stack overflow). Auto-par is off for
  this package.
- **Tests.** `tests/coil_runtime_wasm_cli.rs` packages examples, runs them
  under Node (`COIL_TEST_NODE`, or `node` on `PATH`; without one it passes
  with a note) and compares stdout and status with `coil`, generators and
  threads among them; it also checks that the module imports WASI alone,
  that rings of objects are collected, that tasks take turns, that powers
  agree with `f64::powf`, that sockets fail as they do on the runner, that
  `--memory gc` keeps what frames, generators, tasks and closures hold while
  the garbage goes, and that what the module lacks stops the package.
