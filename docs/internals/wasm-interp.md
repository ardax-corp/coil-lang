# The wasm engine (`coil-wasm-interp`)

Coil's second engine. Code that runs while compiling (consts, macros, call
folding) runs on it, and so do `coil FILE --engine wasm` and `coil test
--engine wasm`, all that a `coil` built for wasm runs, and `coil mutate`.
`coil-wasm` makes a module of the code and the runtime every program has
([wasm.md](wasm.md)), and this crate runs the module inside the process. It
has no dependencies and knows nothing of Coil.

Why a module and not native code: a module is a sandbox. It reaches its own
memory and the calls its host answers, so a step budget, a memory limit and
a list of allowed calls hold whatever the code does, and it runs the same
where no machine code can be made (the compiler as a wasm module).

## Parts

| File | What |
|------|------|
| `module.rs` | Reads a module: types, imports, functions, table, globals, data. |
| `code.rs` | Translates a function when it is first called. |
| `run.rs` | Runs the translated code: `Instance`, `Host`, `Trap`. |
| `memory.rs` | An instance's memory. |
| `wasi.rs` | The WASI preview 1 calls Coil's runtime makes, on `std`. |

It reads what `coil-wasm` writes: one memory, one table, the MVP with bulk
memory, sign extension, saturating conversions and the SIMD instructions
the vector loops use. Another feature is an error that names it.

## How code runs

Wasm code works on a stack. The translator gives each stack position and
local a register of the frame, and writes operations of three operands,
`d = a op b`. It tracks where each value on the stack came from, so
`local.get`, `local.set` and constants mostly take no operation, and joins a
compare with the branch on it.

Wasm's rules are checked where they matter for safety (memory bounds, table
bounds and types, division, the depth of calls). The module is not validated:
its own compiler made it. A module that breaks the rules of the stack is an
`Invalid` trap or a wrong value inside its own memory.

## The reference output

At `-O 0` the engine runs **raw MIR**: bodies as `from_hir` lowered them, with
no MIR pass run (`compiler::native_mir::start_raw_capture`), and HIR
unoptimized too. That output is the reference. `optimize_mir` skips the folds
and loop passes at `-O 0`, but `sroa` and `phi_sroa` run at every level, and a
bug in either would show on both sides of a comparison.

At every other level the module is made of the bodies Cranelift compiles, but
without `$words` twins and auto-par, so each engine and level says something
different:

| Compared | A difference is |
|---|---|
| `--engine wasm -O N` against the reference | a pass's (HIR or MIR) |
| Native code at `-O N` against `--engine wasm -O N` | a backend's lowering |
| Every engine against the reference, at once | a program that is not deterministic |

`coil test --engine wasm` runs at `-O 0` unless `-O` says otherwise.

What WASI lacks a program lacks here too: sockets, processes, C libraries and
OS threads. Such a test file says so in its `// @needs` line
([test-runner.md](test-runner.md)).

## What a host can do

- **Answer the imports**: `Host::call`, by the import's index. `Wasi` is a
  host for a whole program.
- **Watch a function** (`Module::watch`): `counts` charges each call of it
  and each turn of its loops to `Instance::fuel`, and at none left the call
  ends in `Trap::Fuel`. Only the program's own functions count, so a budget
  means the same whatever the runtime does inside. `hook` asks
  `Host::enter` before each call, which can answer in its place.
- **Bound the memory**: `Instance::max_bytes`; growing past it is
  `Trap::Limit`.
- **Go back**: `Instance::save` and `restore`. After a trap the memory is as
  the program left it, so what may fail is run after a `save`. The caller
  names the part of the heap that was never written, which is most of the
  memory, and it is not copied.

An instance's memory is taken at once and given as it is written: the
runtime asks for its heap's whole region at the start.

## Who uses it

| Where | What |
|---|---|
| `coil-host/src/engine.rs` | A whole program or test case as a module: `coil FILE --engine wasm`, `coil test --engine wasm`, `coil.wasm`. |
| `coil-host/src/engine/page.rs` | The same module handed to the page `coil.wasm` runs in, whose engine compiles it ([wasm.md](wasm.md), "Programs in the playground"). |
| `comptime/` | Consts, macros and folds ([comptime.md](comptime.md)): a module per compiled expansion, with a step budget, a memory cap and a list of host natives it may call. |

## Checking it

`cargo test -p coil-wasm-interp` has small modules written by hand. The test
corpus runs on it with

```sh
cargo build --release -p coil -p coil-wasm-interp --example run
scripts/wasm_codegen_parity.py target/release/coil --host target/release/examples/run \
    --root examples/src --root ../coil-stdlib/src
```

which compares each program's output with the native one's.
