# The wasm engine (`coil-wasm-interp`)

Code that runs while compiling (consts, macros, call folding) runs on the
same runtime as every program: the one written in Coil. `coil-wasm` makes a
module of the code and that runtime (`docs/internals/wasm.md`), and this
crate runs the module inside the compiler. It has no dependencies and knows
nothing of Coil.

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
compare with the branch on it. That makes it about as fast as the MIR
interpreter was: `fib`, `nsieve` and `binary_trees` take 0.98, 0.9 and 0.87
times as long.

Wasm's rules are checked where they matter for safety (memory bounds, table
bounds and types, division, the depth of calls). The module is not validated:
its own compiler made it. A module that breaks the rules of the stack is an
`Invalid` trap or a wrong value inside its own memory.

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

## Checking it

`cargo test -p coil-wasm-interp` has small modules written by hand. The test
corpus runs on it with

```sh
cargo build --release -p coil -p coil-wasm-interp --example run
scripts/wasm_codegen_parity.py target/release/coil --host target/release/examples/run \
    --root examples/src --root ../coil-stdlib/src
```

which compares each program's output with the native one's.
