# Cross targets (`coil package --target`)

`coil package --target TRIPLE` builds for another operating system or
architecture than the one it runs on. The compiler front end and MIR are
target-neutral; three things depend on the target, and all three come from
one table, `src/target.rs` (`Target`, `TARGETS`):

1. The native code. `coil_native::aot` takes the triple
   (`AotEntryPoints::target`) and builds the Cranelift ISA from it
   (`isa::lookup_by_name`; `cranelift-codegen` is built with `x86` and
   `arm64` on every host), with the target's baseline CPU
   (`baseline_cpu`: x86-64-v3, Armv8.0, plus LSE/FP16/dot product on Apple
   silicon). `--target-cpu native` is refused for another target. The object
   format (ELF, Mach-O, COFF) and the calling convention follow the triple.
2. The link. A build for the host links with `cc` as before
   ([native.md](native.md), "AOT `coil package`"). Another target links with
   lld, which `coil` runs itself (`target::lld_args`, `package_app::link_with_lld`):
   no C compiler, sysroot or SDK, only lld and the target's link kit.
3. The runtime and the JIT runner. The runtime written in Coil is in the
   program's object. The kit has the Rust one for `--runtime rust`, `libcoil.a`
   among its `libs`, and `coil-embed[.exe]` beside `kit.toml` for `--no-aot`.

| Target | From another host | lld | Notes |
|--------|-------------------|-----|-------|
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | yes | `-flavor gnu` (ELF) | fully static; runs on any Linux. No shared libraries: an `extern` block needs `--link-static` |
| `x86_64-apple-darwin`, `aarch64-apple-darwin` | yes | `-flavor darwin` (ld64.lld) | links against the kit's `libSystem.tbd`, ad-hoc signed (`-adhoc_codesign`); Developer ID signing and notarization are the distributor's |
| `x86_64-pc-windows-gnu` | yes | `-flavor gnu -m i386pep` (lld's MinGW mode) | console subsystem, `mainCRTStartup` from `crt2.o` |
| `aarch64-linux-android`, `x86_64-linux-android` | yes | `-flavor gnu -shared` (ELF) | `--emit shared` only: the library an app loads, segments 16 KB aligned, against the kit's stub bionic libraries (API 28); an executable needs `CC` set to the NDK's clang ([android.md](android.md)) |
| `aarch64-apple-ios`, `aarch64-apple-ios-sim` | no kit | none: Xcode links the app | `--emit lib` (or `obj`) only, from any host: a static library on the runtime written in Coil, marked for the device or the simulator and iOS 14.0 ([ios.md](ios.md)) |
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | no | (host `cc`) | glibc is the host's own; cross builds use musl |
| `x86_64-pc-windows-msvc` | no | (host `cc`) | Microsoft's libraries are not ours to ship; cross builds use windows-gnu |
| `wasm32-wasip1` | yes | none | the kit's `coil-embed.wasm` (MIR interpreter) with the program in one `.wasm` ([wasm.md](wasm.md), `src/package_wasm.rs`); `kit.toml` optional, `lld_flavor = "none"` |

`--emit shared` links a shared library (`lib<name>.so`) of the program and
the runtime written in Coil, for Linux and Android: the program's `extern
fn`s, the embedding API (`coil_runtime_new`, …) and `main`, when the program
has one, are exported through a version script, and every other symbol stays
inside. On the host it links with `cc -shared`, for Android with the kit and
lld. `--link-arg` goes to that link.

`--target host` (the default) is the host. `--emit obj --target T` needs no
kit (an object needs no link); `--emit lib` and an executable do. The native
lock records the target's OS and architecture, and `--ffi-native` rows name
the target's library files (`tls.dll`, `libtls.dylib`). `--check-native` is
skipped for another target (it looks on this machine).

As the object holds its runtime ([coil-runtime-aot.md](coil-runtime-aot.md)),
the target's kit links it without the kit's `libcoil.a`, and with no kit any C
compiler for the target does: set `CC` (`CC=aarch64-linux-gnu-gcc`, also for
the glibc targets). `--runtime rust` needs the kit.

## Where kits and lld are found

A kit is a directory `targets/<triple>/`, looked for under, in order
(`target::kit_dirs`):

1. `COIL_TARGETS_DIR`
2. `targets/` beside `coil` (a release archive)
3. `$COIL_HOME/targets`
4. `~/.coil/targets` (where `spool target add` installs)

lld (`target::find_lld`): `COIL_LLD`, else `lld/ld.lld`, `lld/lld` or
`lld/ld64.lld` under one of those roots, else `ld.lld`, `lld` or `ld64.lld` on
`PATH`. `coil` always passes `-flavor`, so any of lld's names links every
target; a release ships one multi-call `targets/lld/lld`. `--emit lib` for
another target archives with `AR`, else `llvm-ar` beside lld or on `PATH`.

## `kit.toml`

```toml
format = 1                                   # what this coil reads (KIT_FORMAT)
triple = "x86_64-unknown-linux-musl"
coil_build_id = "0.1.0-<32 hex>"             # coil_build_id::BUILD_ID of the coil it goes with
lld_flavor = "elf"                           # elf | mingw | macho
pre = ["crt1.o", "crti.o", "crtbegin.o"]     # before the program's objects
libs = ["libcoil.a", "libunwind.a", "libc.a"]  # after the program and --link-static libraries
post = ["crtend.o", "crtn.o"]                # last
system = []                                  # -l names found in the kit (-L <kit>)
```

Paths are relative to the kit directory and may not leave it. A kit for
another build of `coil` is refused: its runtime must match the code this
`coil` makes (`coil targets --build-id` prints the id). Every file `pre`,
`libs` and `post` name must exist. Link flags (`-static`, `--gc-sections`,
`-m i386pep`, `-platform_version`, stripping) are the `Target` table's, not
the kit's.

The link is, for ELF and MinGW:

```
lld -flavor gnu [-static --gc-sections --eh-frame-hdr | -m i386pep --subsystem console --gc-sections -Bstatic]
    -o EXE -L KIT PRE... program.o STATICS... --start-group LIBS... -lSYSTEM... --end-group POST... [strip] LINK-ARGS...
```

and for Mach-O (no group: ld64 searches archives again on its own):

```
lld -flavor darwin -arch arm64|x86_64 -platform_version macos 11.0|10.12 11.0|10.12 -dead_strip -adhoc_codesign
    -o EXE -L KIT PRE... program.o STATICS... LIBS... -lSystem POST...
```

What a release kit holds per target (the plan's step 3): the runtime
(`scripts/build_runtime.sh` for that triple), `coil-embed`, `libcoil_load.a`,
and musl's self-contained CRT objects and `libc.a` with `libunwind.a`; MinGW's
`crt2.o`, `libmingw32.a`, `libmingwex.a`, the C runtime, `libgcc`/`libgcc_eh`
and the import libraries the runtime calls (kernel32, ntdll, userenv, ws2_32,
dbghelp, advapi32, bcrypt, synchronization); for macOS a generated
`libSystem.tbd` listing the symbols the runtime imports.

## Targets described in a file (`target.toml`)

A platform that cannot be a row of `TARGETS`, because its SDK is under a
non-disclosure agreement or it is an in-house board or a new OS, is
described in a file (#3517). `--target` takes its path
(`--target ./board.toml`), or a name whose kit directory holds it
(`targets/<name>/target.toml`, searched as kits are):

```toml
format = 1
name = "my-board"       # stands for the triple: output names, kit lookup
arch = "aarch64"        # aarch64 | x86_64
object = "elf"          # elf | macho | coff
c_abi = "aapcs64"       # aapcs64 | apple-arm64 | sysv64 | win64
cpu = ["has_lse"]       # Cranelift features or levels; empty: coil's default
os_name = "myos"        # what target::os() gives the program
env = ""                # what target::env() gives it (optional)
link = "none"           # the only value: coil links nothing
```

Unknown keys are refused, so a typo does not pass silently.

- **Code.** The architecture, object format and calling convention pick
  the triple the backend builds for (`Custom::backend_triple`): aarch64 takes
  elf with aapcs64 or macho with apple-arm64; x86_64 takes elf or macho with
  sysv64, or coff with win64. Other pairs are refused. `cpu` stands in for
  `--target-cpu` unless that is given. C struct layout follows the backend
  triple: Coil's `extern` types have fixed widths, so no `long` rule is
  needed.
- **What the program sees.** `comptime if` and `target::` read
  `arch-unknown-<os_name>[-<env>]` (`Target::facts_triple`): `target::os()`
  is `os_name`, `target::family()` is `windows` for `os_name = "windows"`
  and `unix` otherwise. Names are lowercase letters, digits and `_`.
- **Output.** `--emit obj` and `--emit lib` only; the platform's own tools
  link them, with the header written beside. An `os_name` the runtime written
  in Coil knows (linux, macos, windows, android, ios) uses that runtime, in
  the object; another one has no system layer in it yet (#3518) and is
  refused unless `--runtime rust`, whose `--emit lib` takes `libcoil.a` from a
  kit the owner of the platform builds (`kit.toml` with `triple` set to the
  file's `name`, `lld_flavor = "none"`, the usual build id check).
- **Test.** `tests/cross_target_cli.rs` describes Linux on arm64 in a file
  and checks that its object and library are byte for byte those of
  `aarch64-unknown-linux-gnu`.

The docs' examples describe public platforms only.

## `coil targets`

Lists every triple: the host, each kit found (and why one is refused), and
the lld cross links use. `--build-id` prints the id a kit must carry.
`--json` is what spool reads:

```json
{"build_id":"…","host":"x86_64-unknown-linux-gnu","lld":"/usr/bin/ld.lld",
 "targets":[{"triple":"x86_64-unknown-linux-musl","dir":"/…/targets/x86_64-unknown-linux-musl","ok":true,"reason":""}, …]}
```

## Tests

`tests/cross_target_cli.rs`: an object for every cross target in its format
and architecture, kit errors, refused targets, `coil targets --json`. With
`COIL_TEST_TARGETS_DIR` set to a directory of kits it links each one it finds
and runs the musl executable on Linux x86-64.
