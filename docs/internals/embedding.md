# Embedding Coil in a host application

Status and plan for a host application (a game engine, a tool) that owns
`main` and runs Coil inside it. The work happens on `feature/embed`, branched
from and merged into `feature/native`, one PR per step. Decided 2026-12-02:
embedding is a primary target beside standalone programs (it was a
nice-to-have since 2026-10-07), and replaces the question in #2279.

## Today

| Direction | Mechanism | Limits |
|-----------|-----------|--------|
| Coil calls the host | `extern` blocks, direct calls, bound at link time in AOT ([native.md](native.md#host-calls)) | C types; no 32-bit float yet (#2997) |
| The host calls Coil | C callbacks: a top-level function passed as a function pointer gets a thunk (`coil_cb_thunk_*`) | At most 5 scalar or string parameters; only during a Coil call into the library on that thread, else `coil_native_callback` aborts |
| The host owns `main` | `extern fn` exports and the runtime lifecycle (phase 1, below) | One runtime per process; exports take what a callback takes |

`machine::Isolate` ([isolate.rs](../../machine/src/isolate.rs)) is the
instance the plan builds on: its own heap and statics, `call(offset, args)`,
a step budget, a heap cap, an output sink, `reset`, and panics caught into a
flag. Comptime and `coil-test` use it today.

What stops a second runtime or a teardown: process-wide `OnceLock` state
(AOT entries, host groups, the FFI link, the standard host table, program
args, task and job hooks), the `thread::Shared` frozen arena (never freed),
the process-wide chunk directory and heap ids 1..=254, and `exit` / `abort`
on some runtime paths.

## Phase 1: exports and the runtime lifecycle

```coil
static let total: int = 0;

extern fn update(float dt, int frame) -> int {
    total = total + frame;
    return total;
}
```

```
coil package game.coil --emit lib -o libgame.a   # also writes game.h
cc host.c libgame.a -o host <the system libraries it prints>
```

```c
#include "game.h"
int main(void) {
    coil_runtime *rt = coil_runtime_new();   /* runs the program's startup */
    for (int f = 0; f < 4; f++) update(0.016, f);
    coil_runtime_free(rt);
}
```

- **Syntax.** `extern fn name(...) { body }` at the top of the entry file. The
  parser gives the function the attribute `parser::ast::EXPORT_ATTR`, which
  source cannot spell (`#[extern]` is a parse error); `coil fmt` prints it back
  as `extern fn`. In a Coil program it is an ordinary function too.
- **Signature.** What a C callback takes: up to five `int`, `float`, `bool`,
  `ptr` or `string` parameters and an `int`, `float`, `bool`, `ptr` or no
  result, not generic, not a generator (`Compiler::record_export`, E0119).
  A C string argument becomes a Coil string for the call.
- **Code.** `coil_native::aot` takes `AotEntryPoints`: `main` (the object
  defines `main`, calling `coil_rt_main`, only when the program has one) and
  the exports. Each export is a C function of its name whose body is the
  callback thunk's (`thunk_body`) calling `coil_native_export` instead of
  `coil_native_callback`. A program with exports makes every extern call
  through the callback trampolines (`Plan::ffi_callbacks`), so host code Coil
  calls may call an export back.
- **Calls.** `coil_native_export`: inside a C call Coil made, it is a callback
  on that call's driver. Otherwise it runs on the runtime attached to the
  thread (`machine::embed`): a driver made for the call over the runtime's
  heap and statics, as `Isolate::call` does, through `Driver::callback`. With
  no runtime attached, or while that runtime runs another call, it returns 0
  and records why (`coil_last_error`); it never aborts.
- **Lifecycle** (`coil-rt`): `coil_runtime_new` installs the linked code
  (once per process: a second call returns null), starts the package without
  running a `main` (`coil_cli::start_linked_package`, `Embedded::start`: the
  start body runs only the startup in a library) and attaches the runtime to
  the calling thread. `coil_thread_attach` / `coil_thread_detach` move it;
  the host keeps one thread in it at a time. `coil_runtime_free` runs the
  remaining finalizers, joins the program's threads and stops the workers.
- **Panics.** A panic in an export is reported as any panic is (stderr) and
  the call returns 0. The runtime then refuses calls (`coil_runtime_panicked`)
  until `coil_runtime_clear_panic`; statics and heap are as the panic left
  them. Package-start errors come back from `coil_runtime_new` as null and a
  message rather than `exit`.

## Design

One C API (`coil.h`), two loaders behind it:

- **Linked** (shipping): the program is compiled AOT and linked into the
  host as a static library. Function addresses come from the link.
- **Loaded** (development, mods): the host loads a `.ccoil` and the runtime
  JITs it (the MIR interpreter where JIT is not allowed), and reloads the
  whole program with a state handoff.

The boundary:

- **Exports:** an `extern fn` with a body is a C-ABI symbol the host calls.
  It reuses the callback thunks and the extern type mapping.
- **Imports:** `extern` blocks, resolved against the host's own symbols when
  linked, or against a table the host passes when loaded.
- **Values:** C types by value, strings and slices borrowed for the call,
  Coil objects as counted handles.
- **Errors:** every export returns a status (`ok`, panic, budget, heap cap);
  a panic never unwinds into C.
- **Threads:** the host attaches its threads; the runtime's own workers are
  optional and can run on the host's job system.

## Phases

| Phase | Content | Status |
|-------|---------|--------|
| 0 | Docs say what works; #2279 closed with this plan | done |
| 1 | `extern fn` exports, runtime lifecycle, `--emit lib` without `main`, header, panics as status (f32 in FFI: #2997, the FFI plan) | done |
| 2 | Strings, slices, structs and handles across the boundary; call by name; richer callbacks | |
| 3 | Per-runtime state instead of `OnceLock`s, per-runtime frozen arena, teardown, several runtimes, budgets and run-time grants | |
| 4 | Loaded modules on the JIT (interpreter fallback), code cache, whole-program hot reload | |
| 5 | Host job-system hook, `workers = 0`, bounded cycle collection per frame, allocator hooks, stats | |
| 6 | spool `kind = "lib"` / `"module"`, debug server for loaded modules, DWARF for AOT objects | |

Per-module reload needs the held linkable-`.ccoil` work and comes after
phase 4 only if whole-program reload is too slow.
