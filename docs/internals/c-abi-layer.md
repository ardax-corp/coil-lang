# C ABI layer: extern calls without libffi (plan)

Status: **plan, not implemented.** Decision 1 answered 2026-12-15 (own
trampoline and classifier); decisions 2-6 go with the recommendations unless
changed.

Goal: every call an `extern` block (or an `extern fn(...)` value) makes, in
every engine, goes through Coil's own C calling-convention code, so the
runtime (`machine`, and with it `coil-rt` / `libcoil.a`) no longer depends on
libffi. The `coil-ffi` package (its own `coilffi.c` shim with libffi and
`dlopen`, for signatures built at run time) stays as it is: it is a separate
library a program opts into, not part of the runtime.

## Where extern calls go today

`MirInst::ExternCall` carries the declared signature (`MirExternSig`: tags,
struct layouts, variadic tags). What runs it depends on the engine:

| Engine | Path | libffi? |
|--------|------|---------|
| Native (JIT `coil run`, AOT `coil package`) | `coil-native` `direct_extern` classifies the signature (`CAbi`: SysV64, Win64, Arm64 / Apple) and Cranelift calls the C function at the address module setup stored | no |
| Native, shapes `direct_extern` refuses | `Lower::runtime_extern_call` → `coil_native_ffi` (`FFI_OP_CALL`) → `Runtime::ffi_call` → `invoke_via_libffi` | **yes** |
| Native, `MirFfiOp::Invoke` (a call of more than `EXTERN_CALL_MAX_WORDS` words, or one `hir_mir_ffi` cannot flatten) | `coil_native_ffi` → `Runtime::ffi_invoke` | **yes** |
| MIR interpreter (`--engine mir`, `coil debug`, `coil test --engine mir`) | every `ExternCall` → `coil_native_ffi(FFI_OP_CALL)` → `invoke_via_libffi` | **yes** |
| Comptime | runs on the MIR interpreter: an extern call it reaches takes the row above | (as above) |
| wasm | `machine/src/ffi/nolib.rs`: `FfiError::Unsupported` | — |

The shapes the native path still sends to the runtime (checked against
`direct_extern` and `cb_call_ok` on main 5bfa22d):

1. A struct argument or result with a field that is not a number or bool
   (`ptr`, `string`, a lending `readonly` field, `Vec<..>`): the runtime packs
   it (`ffi::Lends`).
2. `Vec<S>` / `readonly S` / `mut S` of such a struct.
3. AArch64: a struct that does not fit in the registers left (the direct path
   does not lay structs out on the stack).
4. x86-64 System V: a variadic call that uses every integer and vector register.
5. A struct after `...` (variadic tail).
6. A call of more than 64 words, or an arity the flattening refuses (`Invoke`
   on a tuple).
7. In a program that may call back (`may_call_back`), a call whose shape has no
   `coil_cb_call_<k>` trampoline or whose callback has no thunk.
8. `CAbi::Other` (no current target).

libffi itself is reached from five places in `machine`:

- `ffi/call.rs`: `prepare_cif` / `prepare_variadic_cif` (`Cif` per declared
  function, per `extern fn` signature in `at_calls`), `invoke_via_libffi`
  (`cif.call`, `ffi_call` for struct results).
- `ffi/mod.rs` `register_on_library`: **every** `FfiDeclare` prepares a CIF,
  also when native code will only ever call the function directly. So any
  program with an `extern` block links libffi, unless `coil package` takes the
  `coil_ffi_link_linked` path (all libraries linked, no runtime call, no
  `Invoke`).
- `ffi/closure.rs` `make_callback`: a libffi closure per (function,
  signature) for callbacks the runtime's call passes (interpreter, and native
  calls of shapes 1-7 above). The foreign-thread fallback
  (`foreign.rs`, `driver_bound_here`) runs through these closures.
- `ffi/runtime.rs` `probe_system_libffi` (diagnostic only).
- The AOT link: `coil_native::libffi_imports` / `AotEntryPoints::libffi_stubs`
  define the `ffi_*` symbols as traps so an executable that needs no runtime
  FFI pulls no libffi member (#2907, windows-gnu).

libffi comes from `libffi-sys` built from its bundled C sources by `cc`: every
host and target build of `machine` compiles C, which is the one C build step
the runtime has (besides the link itself).

## Why replace it

- **One ABI implementation, not two.** Today native code has its own
  classifier (`direct_extern`) and the runtime has libffi's. They must agree
  (callbacks cross between them; the interpreter and native code must print the
  same thing), and the native one refuses shapes libffi handles, which is why
  shapes 1-8 fall back. A shared classifier removes the disagreement and the
  fallbacks.
- **Build and cross targets.** `libffi-sys` builds C with the target's C
  compiler. Every runtime library we ship per target (`libcoil.a`, the
  `targets/` kits) needs that. Without it, `machine` is pure Rust plus a few
  `naked_asm!` functions, which `cargo build --target` handles alone.
- **Size.** The `coil_ffi_link_linked` path (no libffi, no `libloading`, no
  registry) took `examples/ffi_sum.coil` from 1,045 KB to 905 KB; libffi is
  part of that. The trap-stub machinery for windows-gnu goes away.
- **No writable+executable memory.** libffi closures map trampolines; the
  replacement below needs none (a static thunk pool), which matters on hardened
  macOS and any W^X system.
- **The interpreter gets the same call as native code**, including the
  `al` / Apple-variadic / Win64-variadic rules native code already implements.

## Design

Three pieces, all in-house, no new dependencies.

### 1. The classifier: `common::c_abi`

A pure-Rust module in `common` (both `machine` and `coil-native` depend on
it) that turns a signature into a **call plan**:

```text
classify(target: CAbi, params: &[CType], ret: CType, variadic_tail: &[CType]) -> CallPlan

CType    = Int{bytes, signed} | F32 | F64 | Ptr | Struct{size, align, fields: [(offset, CType)]}
CallPlan = { args: [ArgPlan], ret: RetPlan, stack_bytes, vector_regs_used /* SysV al */ }
ArgPlan  = pieces: [(src_offset, width, Loc)] | ByRef{copy}      // Win64/AArch64 big structs
Loc      = Gpr(n) | Fpr(n, F32|F64) | Stack(offset)
RetPlan  = Void | Regs{[(Gpr|Fpr, dst_offset, width)]} | Sret{reg}
```

It covers: x86-64 System V (eightbyte classification, all-or-nothing register
rule, `al`), Windows x64 (1/2/4/8-byte structs in a register, others by
reference to a copy, shadow space, variadic `double` in its GPR and XMM),
AAPCS64 (HFAs of up to four `float`/`double`, structs up to 16 bytes in `x`
registers, larger by reference, `x8` for indirect results, NSAA stack rules)
and Apple arm64 (variadic arguments on the stack, **non-variadic stack
arguments packed at their natural size and alignment**, not in 8-byte slots).
C arrays in structs classify as their elements, as `flat_c_struct_fields`
does now. Sized integers are narrowed and sign/zero extended as C callers do.

`coil-native`'s `direct_extern` is rebuilt on top of it: the plan decides
which Cranelift `AbiParam`s (`StructArgument`, `StructReturn`) and which
variadic thunk a call gets. Same behaviour, one source of truth.

Adding a target (Windows on ARM64, RISC-V 64) is a classifier variant plus
the trampoline below: about 300 lines.

### 2. The generic call: `coil_c_call`

One `naked_asm!` function per architecture in `machine` (there is precedent:
`coil_native_va_call`), taking a frame the plan filled:

```text
struct CCallFrame {
    target: u64,
    gpr: [u64; 8],        // rdi.. / rcx.. / x0..x7
    fpr: [u64; 8],        // xmm0-7 / d0-7 (an F32 in the low half)
    x8: u64,              // AArch64 indirect result
    stack: *const u64, stack_words: u64,   // copied below sp, 16-aligned
    al: u64,              // SysV variadic
    ret_gpr: [u64; 2], ret_fpr: [u64; 4],  // rax:rdx / x0:x1, xmm0:1 / d0-d3
}
```

It saves callee-saved registers it uses, copies the stack words, loads every
argument register, sets `al` (SysV) and the 32-byte shadow space (Win64),
calls `target`, stores every result register back. About 60-80 instructions
per architecture; Windows gets `.seh_*` unwind directives so stack walks and
crash reports pass through it; entries start with `endbr64` / `bti c`.

The runtime's call (`invoke_via_libffi`, renamed `call_extern`) keeps its
argument packing (strings, lends, struct arrays, copy-back) and replaces
`Cif` with a cached `CallPlan`: pack into the frame per the plan, call,
unpack the result per the plan. `register_on_library` stores the plan
(cheap, lazily made) instead of a CIF.

Cranelift's role stays what it is: compiled code calls C directly with
Cranelift's own call conventions (and, from step 5, `coil_c_call` for the
shapes Cranelift cannot express, such as SysV variadics and AArch64 stack
structs). We do not JIT a stub per signature at run time: that would need
Cranelift in `coil-rt` (it is not there; AOT executables have no JIT) and
executable memory, for no speed the generic trampoline lacks on the paths that
use it (they already pay for runtime argument packing).

### 3. Callbacks: a static thunk pool

Callback signatures are scalar (up to eight `int`, `float`, `float32`, `bool`,
`ptr`, `string` parameters, a scalar or no result, plus `userdata` closures).
That allows one signature-independent entry:

- `coil_cb_slot_<i>` for `i` in `0..N`: `mov r11/x16, i; jmp coil_cb_common`,
  assembled into the runtime's text (`naked_asm!` with a repeat macro).
- `coil_cb_common` saves every argument register (and a pointer to the stack
  arguments) into a frame, calls `coil_cb_dispatch(slot, frame)` in Rust, and
  returns the result in both `rax`/`x0` and `xmm0`/`d0` (the caller reads the
  one its signature names; an `F32` result goes in the low half).
- A slot table maps `slot → (program, fn_offset, aux)`; `coil_cb_dispatch`
  decodes the arguments per `aux` with the same classifier and runs
  `Driver::callback` / the foreign-thread runtime exactly as the libffi
  closure's `trampoline` does now.

The runtime already makes one closure per (function, signature) and keeps it;
the pool hands out a slot instead. The number of (function, signature) pairs
is bounded by the program's code (callback arguments are top-level functions,
or one thunk per signature for `userdata` closures), so a pool of 4096 slots
(about 40 KB of text) is far above any real program; running out panics with
a message naming the limit. Native code's per-callback thunks
(`coil_cb_thunk_<body>_<aux>`) stay as they are.

## Steps

Each step is one PR into `main`, with a `.coil` test per shape where the
behaviour is observable and a C torture library for the ABI.

| # | Step | Effort |
|---|------|--------|
| 0 | `common::c_abi` classifier + unit tests; a generated C torture library (`tests/ffi/abi/`, every scalar width, struct sizes 1-40 with int/float/float32 mixes, HFAs, arrays, by position after 0-8 register-takers, variadic tails) checked **against libffi** in a `machine` test while libffi is still there | 3-4 d |
| 1 | `direct_extern` rebuilt on the classifier; no behaviour change (the corpus and `tests/host` extern tests pass on every CI platform) | 2 d |
| 2 | `coil_c_call` for x86-64 SysV, Win64, AArch64 (Linux + Apple); `call_extern` replaces `invoke_via_libffi` and `ffi_call_at`; plans cached per declaration and per `extern fn` signature; differential test against libffi on the torture library | 4-6 d |
| 3 | Static callback thunk pool replaces `make_callback` / `OwnedClosure`; foreign-thread callbacks on it; `tests/host` callback tests and `native_jit_cli` callback tests pass | 3-4 d |
| 4 | Remove libffi: the dependency, `ffi_type_to_libffi`, `probe_system_libffi`, `libffi_imports` / `libffi_stubs` (#2907's machinery), the differential tests become fixed expectations; `coil_ffi_link_linked` keeps dropping `libloading` and the `dload` gate; docs (`native.md`, `wasm.md`, `README.md`, `float32.md`, website FFI page) | 1-2 d |
| 5 | Native coverage: shapes 3-5 call `coil_c_call` from compiled code instead of `runtime_extern_call`; `coil_native_va_call(_f)` folded into it; lend-field structs (shapes 1-2) packed by the runtime but called from native code through the plan | 3-4 d |

Steps 0-4: **13-18 agent-days.** Step 5: 3-4 more. Steps 0 and 1 land
nothing user-visible and can merge alone; step 4 is the only one that removes
anything.

Measure on each step: `examples/ffi_sum.coil` package size (`--strip-symbols
all`), ns per call for the existing micro benches in `native.md` (`sum` direct,
struct in/out through the runtime, `apply_cb`), and `--engine mir` extern call
cost (expected flat or better: no `Arg` pointer array, no `ffi_call`
dispatch).

## Risks

- **ABI mistakes are silent.** A wrong register or a misaligned stack gives
  wrong numbers, not a crash. Mitigation: the torture library checked against
  libffi before libffi goes (steps 0, 2), and kept as fixed expectations after.
- **AArch64 Linux has no CI runner.** macOS arm64 is opt-in (`ci:macos`), and
  Apple's rules differ from AAPCS64 on variadics and stack packing. See
  decision 4.
- **Windows unwind info.** A trampoline without SEH directives breaks stack
  walks through it (crash backtraces, debuggers). Covered in step 2; checked
  with a callback that panics under `coil test` on Windows.
- **CET / BTI.** Binaries built with IBT or BTI need landing pads on indirect
  branch targets: thunks start with `endbr64` / `bti c` (no-ops elsewhere).
- **Callback pool exhaustion.** Bounded by program code; a clear panic if
  hit. Decision 2 offers the alternative.
- **coil-ffi.** Unaffected: it links its own libffi through its C shim. A
  program using coil-ffi still has libffi, from that package.

## Out of scope

- The `coil-ffi` package and its run-time signatures (Dimitar: stays as is).
- wasm: no dynamic libraries there; mapping `extern` blocks to wasm imports is
  a separate question.
- Capturing closures as plain C function pointers (without `userdata`).

## Decisions

1. **Runtime call mechanism.** *Answered 2026-12-15: (a).* (a) Hand-written trampoline per architecture
   plus the shared classifier *(recommended: works in `coil-rt`, the
   interpreter and every engine, no executable memory)*; (b) Cranelift-JIT a
   stub per signature at run time (only engines that carry Cranelift; AOT
   would need every runtime-path shape compiled ahead, and W^X handling);
   (c) keep libffi behind a cargo feature as a fallback.
2. **Callback trampolines.** (a) Static pool of 4096 slots in the runtime's
   text *(recommended)*; (b) slots mapped at run time (no fixed limit, needs
   writable then executable pages, `MAP_JIT` on macOS).
3. **libffi during the transition.** Keep it as a dev-dependency for the
   differential tests until step 4 *(recommended)*, or drop it in one go.
4. **AArch64 Linux testing.** (a) A CI cell that cross-builds for
   `aarch64-unknown-linux-musl` and runs the FFI tests under `qemu-aarch64`
   *(recommended; cheap, no runner)*; (b) rely on macOS arm64 (`ci:macos`) and
   unit tests of the classifier.
5. **Step 5 (native coverage) now or later.** Recommended: right after step 4,
   since it removes `runtime_extern_call` for every shape but lend-field
   structs and folds the variadic thunks into one mechanism.
6. **Classifier home.** `common::c_abi` *(recommended: both crates already
   depend on `common`)*, or a new `coil-abi` crate.
