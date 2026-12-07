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
| Engine | The MIR interpreter runs programs, `coil test` and comptime: no native code, and no fibers, so generators and tasks park their frames on the heap ([mir-interp.md](mir-interp.md), step 7). A `.ccoil` holds every body's MIR. |
| `Value` | The word is a `u64`, not a pointer: wasm32 pointers are 32 bits, and ints and floats need all 64. `Value::bits()` reads the whole word on every target; build a `Value` from a `u64` with `Value::from(u64)`, never through `as *mut u8`. |
| FFI | No dynamic libraries: `machine/src/ffi/nolib.rs` stands in for libffi and libloading. `extern` declarations compile; loading a library or calling through FFI fails with `FfiError::Unsupported`. |
| Threads | No OS threads (no `atomics` target feature). The reactor starts no workers (`reactor::NO_THREADS`): `join`, a `recv` on an empty channel and the end of `main` run queued `thread::spawn` jobs on the current thread. A spawned thread therefore runs when something waits for it, not at once; output interleaving differs from native. A wait nothing can satisfy fails (`JoinFailed`, `Disconnected`) instead of hanging. Auto-par runs sequentially. |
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
(`wasmtime app.wasm`, `node` with `node:wasi`, a browser shim). There is no
wasm code generator: the module is `coil-embed` built for `wasm32-wasip1`,
which runs the program's MIR on the interpreter, with the program inside it.
What differs from a native build is the table above (no FFI, sockets, child
processes or OS threads; files only where the host preopens them).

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
- `--ffi-native`, `--link-static`, `--link-arg` and `--emit obj|lib` are
  refused for this target; a program that makes FFI calls packages with a note
  and fails at the call.
- CI's `wasm` job packages a cross-section of `examples/` and compares each
  module's output under Node with native `coil`
  (`scripts/wasm_package_smoke.sh`).
