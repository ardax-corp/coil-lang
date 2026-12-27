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
| The host calls Coil | C callbacks: a top-level function passed as a function pointer gets a thunk (`coil_cb_thunk_*`) | At most 5 scalar or string parameters; a call on a thread C started (an audio thread) runs on that thread's own runtime and heap ([native.md](native.md), `machine/src/foreign.rs`), not a closure; `#[realtime]` guards a deadline ([realtime.md](realtime.md)) |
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

### Memory strategy for a library without `main`

The compiler captures one family of native count hooks after applying
registered overrides. Counting and NoFree share the RC family. Arena and
MarkSweep each have their own. The linked package carries data only, so
the packager checks the selected family before emitting native code.

Recompile libraries and archives built without `main` if their compiler
captured competing count families. Relink static hosts as well. Replacing
the runtime alone cannot change the headers emitted by native code.
This change leaves the archive format and host ABI unchanged.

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
- **Signature.** Up to 16 parameters of `int`, `float`, `bool`, `ptr`,
  `string` or a class, and one of those or no result; not generic, not a
  generator, not in a module (`Compiler::record_export`, E0119). An array, a
  tuple, an enum or a function has no C form here. The signature is a
  `common::ExportSig`, packed into one word the C entry passes.
- **Code.** `coil_native::aot` takes `AotEntryPoints`: `main` (the object
  defines `main` only when the program has one) and
  the exports. Each export is a C function of its name whose body is the
  callback thunk's (`thunk_body`) calling `coil_native_export` with the
  `ExportSig` word instead of `coil_native_callback`. The object also
  defines `coil_aot_exports` (count, then a name and an entry per export),
  which `coil_export_lookup` searches. A program with exports makes every extern call
  through the callback trampolines (`Plan::ffi_callbacks`), so host code Coil
  calls may call an export back.
- **Calls.** `coil_native_export`: inside a C call Coil made, it is a callback
  on that call's driver (op `CB_EXPORT`). Otherwise it runs on the runtime
  attached to the thread (`machine::embed`): a driver made for the call over
  the runtime's heap and statics, as `Isolate::call` does. Both go through
  `Driver::export_call`. With
  no runtime attached, or while that runtime runs another call, it returns 0
  and records why (`coil_last_error`); it never aborts.
- **Lifecycle** (`rt.coil`): `coil_runtime_new` starts the program without
  running a `main` (the start body runs only the startup in a library) and attaches the runtime to
  the calling thread. `coil_thread_attach` / `coil_thread_detach` move it;
  the host keeps one thread in it at a time. `coil_runtime_free` runs the
  remaining finalizers, joins the program's threads and stops the workers.
- **Panics.** A panic in an export is reported as any panic is (stderr) and
  the call returns 0. The runtime then refuses calls (`coil_runtime_panicked`)
  until `coil_runtime_clear_panic`; statics and heap are as the panic left
  them. Package-start errors come back from `coil_runtime_new` as null and a
  message rather than `exit`.

### A platform's entry point

Some frameworks own `main` and call the program by a name of theirs:
SDL3's `SDL_main`, Android's `android_main` in a native activity, a
console SDK's entry. The program defines that entry as an `extern fn`,
behind `comptime if` where it differs by platform, and no `main`:

```coil
fn run() {}

comptime if target::os() == "android" {
    extern fn android_main(ptr app) {
        run();
    }
} else {
    extern fn SDL_main(int argc, ptr argv) -> int {
        run();
        return 0;
    }
}
```

`coil package --emit lib|obj` builds it like any library. A framework
does not call `coil_runtime_new()`, so the first call of an `extern fn` in
a process where no runtime was made yet (and no loader runs the program)
makes one itself, as `coil_runtime_new()` would, and attaches it to the
calling thread (`em_first` in `rt.coil`'s `export`). Later calls use it;
a call from another thread that has none attached still fails with
`coil_last_error()` saying so. Test:
`package_cli::linked::the_first_call_of_a_platform_entry_starts_the_runtime`.

## Phase 2a: handles, strings, more parameters, lookup by name

```c
coil_handle p = spawn("ana", 10);          /* extern fn spawn(string, int) -> Player */
hit(p, 3);                                 /* extern fn hit(Player, int) -> int */
printf("%s\n", describe(p));               /* extern fn describe(Player) -> string */
coil_handle_release(p);                    /* Player's drop runs */
```

- **Values** (`Driver::export_call`). Parameters are borrowed, as for any
  call. A `string` argument is copied into a new string, rooted for the call
  and dropped after it. A `string` result is copied into the thread's result
  C string (`embed::result_string`), valid until the next export on the
  thread returns one; the Coil string is dropped.
- **Handles.** A class instance crosses as `coil_handle` (`uint64_t`). A
  result's owner (results are owned) moves into the process's handle table
  (`embed::Handles`): slot index plus one in the low 32 bits, the slot's
  generation in the high, so a released handle never names a later object.
  A live slot is one owner, which the cycle collector counts as an owner from
  outside the heap. A handle argument is the slot's object, borrowed; a dead
  handle fails the call (0, `coil_last_error`) before any Coil runs.
- **Release.** `coil_handle_release` may run on any thread: it empties the
  slot and queues the object. The queue is dropped (and due `drop`s run) on
  the attached runtime right away when no call is running, else at the start
  of the next export call. `coil_runtime_free` releases every live handle
  first.
- **Lookup.** `coil_export_lookup(name)` returns an export's C entry from
  `coil_aot_exports`, or null.
- Phase 3 made the table the runtime's and changed the handle's bits.

## Phase 2b: extern structs by pointer

```coil
extern struct Body {
    at: Vec2,
    mass: int32,
};

extern fn step(Body b, float dt) -> Body { ... }   // void step(const Body *, double, Body *out);
```

- **Types.** An `extern struct`'s name is the type of its record anywhere
  (`Checker::parse_type_name_str_with_range`), as an `extern` signature
  already read it. Top-level extern structs are registered before
  signatures (`pre_register_extern_structs`), so a function above the
  declaration may name one.
- **Signature.** `ExportType::Struct(layout id)`. The word has code 7 for
  it; the ids do not fit, so the C entry stores them after its argument
  words (`thunk_body`'s `extra`) and `native::export_words` reads them back
  (`ExportSig::with_struct_ids`).
- **In.** A parameter is `const T *`: `Driver::export_struct_in` makes a
  record of its bytes (`ffi::unpack_struct_from`, the layout the program's
  start installed), owned for the call. Null fails the call.
- **Out.** A struct result adds a trailing `T *out` parameter and the C
  function returns `void`: `export_struct_out` packs the record there
  (`ffi::pack_struct_into`).
- **Header.** `--emit` writes a `typedef struct` per extern struct from
  `Pipeline::archived_struct_layouts`, the layout the runtime uses (C's
  natural alignment).

## Phase 3: several runtimes, teardown, heap limit

```c
coil_runtime *a = coil_runtime_new();       /* attached to this thread */
coil_runtime *b = coil_runtime_new();       /* now b is */
coil_runtime_set_heap_limit(b, 64 << 20);
coil_thread_attach(a);  add(5);              /* a's statics */
coil_thread_attach(b);  add(1);              /* b's own */
coil_runtime_free(a);                        /* a's handles released, drops run */
```

- **Several runtimes.** `coil_runtime_new` may run any number of times. Each has its own heap,
  statics, finalizers and handles. A runtime's calls run on the thread it is
  attached to; the host keeps one thread in a runtime at a time.
- **Handles per runtime.** `embed::RUNTIMES` holds each runtime's table by
  id (ids are never reused). A handle is its slot's index plus one in bits
  0-23, the slot's generation in bits 24-47 and the runtime's id in bits
  48-63. A handle passed to another runtime's call, or to a freed runtime's,
  names nothing: the call fails (0, `coil_last_error`). The running
  runtime is the thread-local `embed::CURRENT`, set for each call.
- **Teardown.** `coil_runtime_free` releases the runtime's live handles,
  drops their objects (their `drop`s run), runs the remaining finalizers,
  joins its threads and empties its table slot. Limits are lifted first, so
  the finalizers run after a call that hit one.
- **Heap limit.** `coil_runtime_set_heap_limit(rt, bytes)` (0: none) sets
  the runtime's heap cap (`Runtime::set_heap_cap`). At a safepoint with the
  heap over it, a full collection runs; if the heap is still over, the call
  panics with "heap limit exceeded". Interpreted code stops at its next step
  charge; compiled code charges no fuel, so the collection hook
  (`Driver::host_collect`) sets the call's trap to `TRAP_BUDGET` and the
  safepoint (entries of bodies that may collect, and their loop headers
  with an op that may allocate) bails
  right after it. `coil_runtime_clear_panic` re-arms the limit.
- **Not yet.** A step budget: compiled code has no step polls, and adding
  them to every loop header costs the hot path; it waits for phase 5's
  per-frame work. Run-time grants (a runtime's own `--allow-*`): the grants
  are checked when the program is built. The frozen arena
  (`machine::frozen`, what `thread::Shared<T>` values live in) is one per
  process and lives until exit, so a runtime's shared values outlive
  `coil_runtime_free`.

## Phase 4: loading a `.ccoil`, reload in place

```c
coil_runtime *rt = coil_runtime_load("game.ccoil");     /* coil compile game.coil -o game.ccoil */
int64_t (*add)(int64_t) = (int64_t (*)(int64_t))coil_runtime_lookup(rt, "add");
add(1);
coil_runtime_reload(rt, "game.ccoil");                   /* after a rebuild: look the entries up again */
```

- **Library.** `coil-load` (`libcoil_load.a`) maps and starts a program:
  it holds no runtime for it and compiles nothing. Each program brings its
  own runtime, the one written in Coil, in its code, with the `coil_runtime_*`
  functions a linked library has. `coil-load` defines the same C API in
  front of them, and `coil_runtime_load` and `coil_runtime_reload`. A host
  links it or a linked program's library, not both.
- **Archive.** `coil compile` writes the program's exports
  (`ArchivedExport`: C name, function key, `ExportSig` word, struct layout
  ids) and, when there is one, the code a host maps (`host_code`, archive
  10.0): the image `coil package --no-aot` appends to its runner
  (`coil_native::coil_image`), made as a library (`coil_runtime_new` in place
  of `main`) for the baseline CPU of the compiling system. The load fails on
  another architecture or system, naming both: compile the `.ccoil` where it
  is loaded. A program the runtime written in Coil cannot run gets no such
  code, and `coil compile` notes why. A program without `main` compiles as a
  library does; the start of one with a `main` runs it.
- **Memory strategy.** Executable MIR must contain one complete family of
  memory hooks matching the archive's resolved policy. Counting and NoFree
  share the RC family. A custom allocator keeps the reserved names of its
  policy when it overrides a hook. The loader checks both native and
  interpreted names and signatures before installing code. Recompile
  archives that carry multiple families. This check assumes trusted
  compiler output. Linked AOT packages carry data only and use the hooks
  compiled into the linked object.
- **Code.** `coil_native::load_coil` maps the image and relocates it for the
  process; the C functions it calls are looked up there. As in a library,
  every extern call goes through the callback trampolines
  (`Plan::ffi_callbacks`), so host code Coil calls may call an export back.
- **Start.** Each load is a module with data of its own, so a process may
  load different programs, or one program several times. Before a program's
  `coil_runtime_new`, `coil-load` gives it the process's settings (allocators,
  thread starter, worker count, forwarded signals) and calls
  `coil_module_init` with a runtime id no other live program has, which its
  handles carry on top (so `coil_handle_release` finds their program), and
  one function to call back. The runtime tells that function each error, for
  the one `coil_last_error`, and asks it for the runtime attached to the
  thread, which only `coil-load` knows.
- **Letting code go.** After `coil_runtime_free`, `coil_module_end` gives back
  what outlives a runtime (its thread-local keys) and says whether the code
  can be unmapped: at once; after two seconds, when a thread the host started
  (or, on Windows, any) said it ended but may still be returning; or never,
  when something may call it later: a signal handler was registered, a child
  process or a name lookup was left running, a terminal or a tied stream is
  put back at exit, C called back on a thread of its own, or a thread still
  runs (`pin` in `rt.coil`). A program that did one of these leaves its code
  mapped, about a megabyte a reload.
- **Reload.** `coil_runtime_reload(rt, path)` loads the new build first; on
  failure `rt` runs the old one still and the call returns 0.
  The new runtime then takes `rt`'s place (the host's pointer and every
  thread's attachment stay valid) and the old one shuts down as
  `coil_runtime_free` would: its finalizers run, its handles and entries name
  nothing, and its code is let go. The heap limit carries over.
  State does not: the host moves what it keeps through `extern fn`s of its
  own (save before, restore after), as the plan's handoff.
- **Not yet.** A loaded program opens no library: a function its `extern`
  blocks name must be in the process already (the host's own, or a library it
  linked), or the load fails and says which one is not. Imports from the host by
  table; a way for hosts that forbid making memory executable; a header of its
  own for a `.ccoil` (the host declares the entries itself, or includes the
  header `coil package --emit lib` writes for the same program with
  `COIL_LOAD` defined, which declares the loader's two functions).

## Phase 5: the host's threads, allocator and collection

```c
coil_set_chunk_allocator(map, unmap, user);   /* before the first runtime */
coil_set_thread_starter(start, user);         /* the engine's job system starts Coil's threads */
coil_set_worker_threads(0);                   /* or none: spawned threads run when joined */
coil_runtime *rt = coil_runtime_load("game.ccoil");
coil_runtime_set_auto_collect(rt, 0);         /* collect cycles only when told to */
/* each frame */
coil_runtime_collect(rt);
coil_stats s;
coil_runtime_stats(rt, &s);                   /* heap bytes, limit, live objects, collections, handles */
```

- **Allocator.** `machine::set_chunk_allocator` (`machine/src/os_pages.rs`) maps
  and unmaps the slab heap's chunks through the host's two functions
  instead of `mmap` / `VirtualAlloc`. It is process-wide and refused once a
  mapping was requested (`MAPPED`): a chunk goes back to the allocator
  that made it. `map` returns zeroed bytes aligned to 4096. Releasing a chunk's free pages (`release_pages`) zero-fills them when
  the host maps, since only the OS can drop pages it gave. The same
  callbacks serve `mem::os` and large strategy buffers. Guarded stacks
  still use OS pages because host chunks may lack page protection.
- **Collection.** `Heap::set_auto_cycles(false)` stops the allocation
  threshold from running the cycle collector (`cycles_due`);
  `Embedded::collect` runs a collection when no call is on the runtime
  (false while one is, or after a panic), after releasing the handles the
  host let go of. Counting still frees acyclic garbage at once; only cycles
  wait for the host.
- **Stats.** `Embedded::stats` (`EmbedStats`, `#[repr(C)]` as
  `coil_stats`): live bytes, the heap limit (0: none), live objects, cycle
  collections run (`Heap::cycle_runs`) and the handles the host holds.
- **Threads.** `machine::host_threads` starts every runtime thread (the
  reactor's workers and spares, the resolver) through `spawn`: the host's
  `StartThreadFn` when it set one, which runs `entry(arg)` on a thread of
  its own (the name and stack size are hints), else `std::thread`. A
  worker started that way is joined through a done flag the entry sets
  (`Joiner::Host`), and a panic in it is caught before it reaches the
  host's frames. `set_worker_threads(n)` fixes the pool size before any
  runtime reads it (`WorkerCap`, which `COIL_MAX_WORKER_THREADS` sets
  otherwise); 0 sets `host_threads::no_threads()`, the switch a target
  without threads (wasm) has as a constant: no workers start, a join runs
  queued jobs on the joining thread, and auto-par finds no room and runs
  inline. Those decisions are the Coil thread policy
  ([thread-policy.md](thread-policy.md)).
- **Not yet.** A time bound on one collection (a collection runs to the
  end); buffers outside the slab (string bytes, array elements, the slab's
  own directory) still come from the runtime library's global allocator,
  which the host cannot replace yet; `process` output readers still use
  `std::thread`.

### Supplying byte storage from C

Register all three callbacks together before loading a runtime or making
an allocation. The generated header declares `coil_set_buffer_allocator`.
The following example delegates to the C allocator on hosts where
`malloc` provides at least eight-byte alignment.

```c
#include <stdlib.h>
#include "game.h"

static void *take(size_t n, void *user) {
    (void)user;
    return malloc(n);
}

static void *change(void *p, size_t old, size_t n, void *user) {
    (void)old;
    (void)user;
    return realloc(p, n);
}

static void give(void *p, size_t n, void *user) {
    (void)n;
    (void)user;
    free(p);
}

int install_buffers(void) {
    return coil_set_buffer_allocator(take, change, give, NULL);
}
```

A return value of one means installation succeeded. Zero means a missing
callback or a provider already selected. Calls can arrive on any thread
and after the originating driver exits. Keep the functions and `user` valid
for the process lifetime. Never re-enter Coil, unwind or throw across this
boundary. Callback sizes are positive byte counts. A strategy buffer's
size includes its private owner word. Treat the entire block as opaque.
A successful resize preserves the smaller of the two lengths and consumes
the input. A failed allocation or resize returns null. On resize failure,
the caller still owns the unchanged input.

Coil strategies use `mem::host::alloc(n)`, `resize(addr, old, n)` and
`free(addr, n)` under `--allow-memory`. They accept only a live address
from this provider and its exact current size for resize and free.
`available()` tests whether the embedding installed callbacks. Without
callbacks, direct calls use the system allocator and built-in strategies
keep their slab and page paths for managed buffers. These calls are valid
inside `#[no_alloc]` because they never allocate a Coil object. Arbitrary
dynamic FFI still cannot run there.

On Linux x86-64 and AArch64 with glibc or musl (LP64), the default direct byte provider is a
private Coil unit linked into the runtime at build time. It calls
`malloc`, `realloc` and `free` using the target C ABI. Source, MIR and
packaged programs still use the same gated host primitives. The private
imports grant no libc access to user code. Zero-size requests fail before
entering libc, including resize, so the original block remains live.
Other targets keep the existing default provider.

Installed callbacks can also supply storage for array, string, map and
wide payload buffers through the strategy byte hooks. Without an override,
those buffers keep their existing allocation paths. Use
`coil_set_chunk_allocator` separately for object heap pages.
Guarded stacks require OS protection. Neither interface replaces the
collectors or the compiler's ownership rules.

### The runtime in the library

The library holds the runtime written in Coil
([coil-runtime-aot.md](coil-runtime-aot.md)). Of a host's chunk allocator it
asks for 17 times 64 KiB at a time, which holds 16 aligned chunks wherever it starts; at the end of the
runtime all of it goes back.

## Phase 6: building for a host, and native debuggers

- **spool.** `[package] kind = "lib"` makes `spool build` run `coil package
  --emit lib` into `target/lib<name>.a` (the header beside it);
  `kind = "module"` runs `coil compile` into `target/<name>.ccoil` for
  `coil_runtime_load`. Neither runs with `spool run` (spool README,
  "Embedding").
- **DWARF.** An object for the host's link (`--emit obj` / `lib`), or an
  executable linked with `--strip-symbols none`, carries DWARF for the
  Coil code (`coil_native::dwarf`): one compile unit, a `DW_TAG_subprogram`
  per compiled body (its Coil name, `name (defer)` for a cleanup pad) and a
  line table. `Lower::at` gives each op's instructions a Cranelift
  `SourceLoc` that indexes the function's own `DebugLoc` table (a
  terminator gets its block's `term_loc`); `compile_job` maps the
  machine code's source ranges back to `DebugLoc`s (`image::Func::lines`),
  and `dwarf::write` turns them into lines with `ProgramDebug::line_of`.
  Addresses are relocations against the function symbols; offsets between
  debug sections are relocations on ELF and COFF and plain numbers on
  Mach-O, whose linker leaves DWARF in the objects. A native debugger then
  stops at `file.coil:line` and names the Coil frame. Lines are as exact as
  the code keeps them: Cranelift's optimizer drops the location of pure
  instructions it moves, so a line's first address is often its first call,
  check or branch. Each function's System V unwind info goes to
  `.debug_frame` as well, so a debugger walks the stack through Coil frames
  (an entry stub is described too, as `name (entry)`, with no lines).
- **Loaded programs.** A program a host loads (`coil_runtime_load` /
  `coil_runtime_reload`) registers the same DWARF with the GDB JIT
  interface (`coil_native::gdb_jit`): `coil compile` builds the DWARF
  sections and notes where a function's address goes in them
  (`dwarf::debug_image`), and once the code is placed the loader fills the
  addresses in and makes an in-memory ELF object whose `.text` is a
  `SHT_NOBITS` section at the code's address (`DebugImage::object`, as LLVM's
  JIT registers its objects; offsets between debug sections are plain
  numbers, so nothing needs relocating). The registration goes before the
  runtime shuts down: a reload swaps the old program's entry for the new one's, and
  `coil_runtime_free` removes it. gdb stops at
  `file.coil:line` in loaded code, including a pending breakpoint set
  before the load. ELF platforms only (not macOS or Windows). The
  interface's two symbols, `__jit_debug_descriptor` and
  `__jit_debug_register_code`, are one per process, so a host that also
  links another JIT defining them (LLVM's) cannot link `coil-load` beside
  it.
- **Variables.** Each function's named locals go to the DWARF as
  `DW_TAG_formal_parameter` / `DW_TAG_variable` with a location list
  (archive 8.28, `ProgramDebug::fn_locals`, `-g2` only). Codegen records
  each binding's name, frame slot, type and scope (`compiler::debug_vars`,
  as `coil debug` shows them); `Compiler::fn_debug_locals` keeps those in
  one slot, which is the MIR local their values bind (`MirFunc::local_binds`),
  and leaves out `$` temporaries and `_`. `define_all` gives each value that
  binds one a Cranelift value label (`value_labels`, `Lower::set`), and
  `compile_job` reads where register allocation put it
  (`value_labels_ranges`): a DWARF register, or an offset from the frame
  address the `.debug_frame` CFI gives (`label_ranges`, `dwarf::VarAt`).
  Types: `int` a signed 8-byte base type, `float` an 8-byte float, `bool`
  and `byte` 1-byte base types, a heap reference (string, class instance,
  array, tuple) a pointer to an incomplete structure of the type's name,
  anything else (an enum's word, a function value) an unsigned word of the
  type's name. Where a value is in no register or slot, the debugger says
  `<optimized out>`: at `-O2` that is common, and a function inlined into
  another has no frame of its own (its locals are not described); `-Og`
  keeps more.
- **Signals.** The runtime installs no signal handler a program did not
  ask for. A host that owns a signal and wants Coil handlers to see it
  calls `coil_signal_forward(sig)`, then `coil_signal_deliver(sig)` from
  its own handler (async-signal-safe). A Coil handler's stop unwinds the
  running calls, `defer`s included, and leaves the process to the host:
  `coil_signal_stop_status()` is the exit status it asked for, or -1
  (docs/internals/signals.md, "Embedding hosts").
- **Not yet.** Object fields and string contents (the layouts are the
  runtime's; a pretty-printer could read them), the locals of inlined
  calls, and `coil debug` attached to a host's runtime.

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
| 2a | Handles to class instances, string results, up to 16 parameters, lookup by name | done |
| 2b | Extern structs by pointer; an extern struct's name is its record type | done |
| 3 | Several runtimes, per-runtime handles, teardown, heap limit (step budget, run-time grants and a per-runtime frozen arena are left: see phase 3) | done |
| 4 | Loaded programs on the JIT, whole-program reload in place (interpreter fallback, host import table and code cache are left: see phase 4) | done |
| 5 | Host thread starter, `workers = 0`, collection between frames, heap chunk allocator, stats (a time bound per collection is left: see phase 5) | done |
| 6 | spool `kind = "lib"` / `"module"`, DWARF with lines, frames and locals for AOT objects and loaded programs | done |

Per-module reload needs the held linkable-`.ccoil` work and comes after
phase 4 only if whole-program reload is too slow.
