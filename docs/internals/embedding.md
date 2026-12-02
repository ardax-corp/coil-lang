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
| The host owns `main` | Not possible: `coil-rt` defines `main` and installs the program once (`install_aot`) | `--emit obj` / `--emit lib` still bring the runtime's `main` |

`machine::Isolate` ([isolate.rs](../../machine/src/isolate.rs)) is the
instance the plan builds on: its own heap and statics, `call(offset, args)`,
a step budget, a heap cap, an output sink, `reset`, and panics caught into a
flag. Comptime and `coil-test` use it today.

What stops a second runtime or a teardown: process-wide `OnceLock` state
(AOT entries, host groups, the FFI link, the standard host table, program
args, task and job hooks), the `thread::Shared` frozen arena (never freed),
the process-wide chunk directory and heap ids 1..=254, and `exit` / `abort`
on some runtime paths.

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
| 1 | `extern fn` exports, runtime lifecycle, `--emit lib` without `main`, header, status codes, f32 in FFI | in progress |
| 2 | Strings, slices, structs and handles across the boundary; call by name; richer callbacks | |
| 3 | Per-runtime state instead of `OnceLock`s, per-runtime frozen arena, teardown, several runtimes, budgets and run-time grants | |
| 4 | Loaded modules on the JIT (interpreter fallback), code cache, whole-program hot reload | |
| 5 | Host job-system hook, `workers = 0`, bounded cycle collection per frame, allocator hooks, stats | |
| 6 | spool `kind = "lib"` / `"module"`, debug server for loaded modules, DWARF for AOT objects | |

Per-module reload needs the held linkable-`.ccoil` work and comes after
phase 4 only if whole-program reload is too slow.
