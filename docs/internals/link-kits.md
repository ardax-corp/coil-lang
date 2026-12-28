# Link kits

`coil package --target <triple>` links an executable for another OS or CPU
with lld and a **link kit**: the runtime and the few system files the target's
link needs, built on that target's release runner and shipped as
`coil-target-<triple>.tar.gz`. A user installs no C compiler, sysroot or SDK.
This page is about what is in a kit, how a release builds and checks it, and
the CI that cross-builds from Linux; [cross-targets.md](cross-targets.md) is the coil side (target table, lld
lookup, the link).

## Kits

| Triple | lld flavour | Built on |
|---|---|---|
| `x86_64-unknown-linux-musl` | `elf` | `ubuntu-latest`, in Alpine |
| `aarch64-unknown-linux-musl` | `elf` | `ubuntu-24.04-arm`, in Alpine |
| `x86_64-pc-windows-gnu` | `mingw` | `windows-latest`, MSYS2 UCRT64 |
| `aarch64-apple-darwin` | `macho` | `macos-latest` |
| `x86_64-apple-darwin` | `macho` | `macos-latest`, x86_64 toolchain under Rosetta 2 |
| `wasm32-wasip1` | `none` | `ubuntu-latest` (the `wasm` job, with the kits of `wasm32-wasip1-threads` and `wasm32-unknown-emscripten`) |

Intel Macs have no GitHub runner that starts in reasonable time (macos-13
queued for hours and held the whole matrix), so the `x86_64-apple-darwin` row
runs on the arm64 runner with rustup's `stable-x86_64-apple-darwin`
toolchain: rustc, cargo and every build script run as x86_64 under Rosetta 2,
so the row needs no cross flags, and the kit check and the toolkit's
binaries run as x86_64 too. Its lld (`lld-x86_64-macos`) is built on the
same runner with `CMAKE_OSX_ARCHITECTURES=x86_64`.

`coil package` writes a whole WASI module itself, so WASI needs no kit but
to link C: the wasm32-wasip1 kit is wasi-libc's `libc.a` and
`libcompiler_builtins.a`, and the wasm32-wasip1-threads one only `kit.toml`.
The wasm32-unknown-emscripten kit is what a program is added to and the
script that loads it (`coil-web*`, `scripts/wasm/build_web_base.sh`;
`wasm.md`).

glibc has no kit: a Linux cross build is musl and fully static, and builds
for glibc stay on Linux with the host's `cc`. MSVC is native-only.

## Layout

A kit unpacks to `targets/<triple>/`. coil looks for it in
the places [cross-targets.md](cross-targets.md) lists (`targets/` beside
`coil` among them; `spool target add` writes `$COIL_HOME/targets`).

| File | Kits | What |
|---|---|---|
| `kit.toml` | all | see below |
| `libcoil_load.a` | all | the embedding library that loads programs (`coil-load`) |
| `coil-embed[.exe]` | all | the runner, for `--no-aot --target` |
| `crt1.o crti.o crtbegin.o crtend.o crtn.o libc.a`, `libgcc.a` | musl | Rust's self-contained musl set; Alpine gcc's libgcc for the C code of a static library (aarch64 outline atomics) |
| `crt2.o crtbegin.o crtend.o`, `lib*.a` | windows-gnu | MinGW startup, the MinGW CRT and UCRT, `libgcc.a`, `libgcc_eh.a` (the unwinder), the import libraries |
| `libSystem.tbd` (`libiconv.tbd`) | macOS | text stubs, see below |

`kit.toml` (its fields, how coil checks it and the lld command line it turns
into: [cross-targets.md](cross-targets.md)) names the kit's triple, the
`coil_build_id` of the coil it was built with, the lld flavour and the
ordered link inputs. The build id covers the sources and the desktop memory
setting. Use the same `COIL_DESKTOP_MEMORY` setting across runners. Kit assembly checks that
`libcoil_load.a` contains the CLI's build id before writing the manifest.
`scripts/kit_link.py` is a small reference driver the release checks link with.

**Unwinding.** A program needs none. For a static library that does, the
windows-gnu kit has `libgcc_eh.a`, and macOS takes `_Unwind_*` from
libSystem; the musl kits have no unwinder.

**windows-gnu inputs** come from the runner's own MinGW gcc: the kit script
links a test program with `gcc -v` plus the libraries `coil package` names
(kernel32, ntdll, userenv, ws2_32, dbghelp, and advapi32, bcrypt, shell32,
user32, ole32, oleaut32 a static library written in Rust may import), reads the link line
and copies each object and resolved `-l` library in order. They are the
MSYS2 UCRT64 files of the release build.

**macOS** needs no SDK. `libSystem.tbd` is a TAPI v4 text stub for
`/usr/lib/libSystem.B.dylib` naming the C functions the runtime
declares (`rt.coil`), what `libcoil_load.a` imports (`nm`: undefined minus
defined; that is Rust's standard library's, for a static library written in
Rust), the C calls Cranelift may emit in a
program object (`memcpy`, `floor`, `fma`...) and `dyld_stub_binder`. It is
regenerated on every build, so it cannot go stale, and no
Apple file is copied. iconv symbols go to `libiconv.tbd`
(`/usr/lib/libiconv.2.dylib`). lld ad-hoc signs arm64 output; stripping a
signed Mach-O breaks the signature, so strip before signing. A user's static
library that calls into libSystem beyond these names does not link from
another host (it does on a Mac).

## lld

Each toolkit archive ships one multi-call lld at `targets/lld/lld[.exe]`
(coil runs it with `-flavor gnu` or `-flavor darwin`; `COIL_LLD` or an lld
on `PATH` also serve). `.github/actions/lld` builds it from the LLVM
release source (`scripts/build_lld.sh`, `LLD_VERSION`), X86 and AArch64
only, and caches it by version: static in Alpine for Linux (one binary per
arch for the glibc and the musl toolkit), static with MinGW for Windows,
system libraries only on macOS (x86_64 and arm64, both built on the arm64
runner).

## Release flow

`platform.yml`, once per platform (`release-binaries.yml` is the matrix):
build coil, `coil-embed` and
`coil-load`; `scripts/build_target_kit.py` packs the kit; then
`scripts/check_target_kit.sh` compiles `scripts/kit_hello.coil` to an
object, links it with the kit and lld alone, runs it and compares the output.
A kit that cannot link hello world fails its job. The toolkit archive gets
`targets/lld/`.

`cross.yml` (after the build, in the same run): on Ubuntu, unpack the
x86_64-linux-gnu toolkit, unpack every kit into its `targets/`, `coil
package --target` hello world for each triple, run the musl ones (aarch64
under `qemu-aarch64`) and windows-gnu under wine (advisory), then run
the Mach-O ones on a macOS runner (x86_64 under Rosetta 2) and the `.exe` on a Windows runner. A kit that is not there, because its platform's build
failed, is skipped.

`cross-platform.yml` runs the build and `cross.yml` for
pull requests that touch the kit scripts, the release workflows or
`package_app.rs`, and on `workflow_dispatch`.

Each platform publishes on its own. For `edge` (`edge.yml`, without waiting for
CI: Linux x86-64 and wasm32-wasip1 on every push to main, every platform every
six hours when main moved) and for `v*` tags, `platform.yml` puts a platform's files into
the release as soon as they are built (`scripts/publish_release.py`), so a
macOS runner that never comes holds back the macOS files only. A release can
therefore hold platforms from different commits: the label of every asset and,
for `edge`, the table in the release notes name the commit. A kit works only
with a coil of the same build, so after such a release `spool target add` and
`coil package --target` refuse the kit that is behind until its platform has
been built again. `SHA256SUMS` always covers every file in the release.
