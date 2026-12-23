# Android

`coil package --target aarch64-linux-android` (devices) and
`x86_64-linux-android` (the emulator) build what an Android app loads: a
shared library.

```
coil package --target aarch64-linux-android --emit shared game.coil -o jniLibs/arm64-v8a/libgame.so
```

The library holds the program and the runtime written in Coil
([coil-runtime-aot.md](coil-runtime-aot.md)) and exports the program's
`extern fn`s and the embedding API ([embedding.md](embedding.md)); the
header `game.h` is written beside it. The app opens it with
`System.loadLibrary("game")` (and calls in through JNI or a C layer of its
own), or a C host opens it with `dlopen`.

## What it needs

- **API level 28** (Android 9) or later. The runtime calls `posix_spawn`
  and `getentropy`, which bionic has from 28. Setting a child process's
  working directory needs `posix_spawn_file_actions_addchdir_np` (API 34):
  below that it fails with `ENOSYS`.
- **No NDK on the build machine.** The kit (`coil-target-<triple>.tar.gz`,
  `spool target add`) holds stub `libc.so`, `libm.so`, `libdl.so` and
  `liblog.so` naming what bionic exports at API 28, made by
  `scripts/build_target_kit.py` from bionic's symbol maps (pinned to an
  Android release, by hash) and lld. The device's own libraries are loaded.
- **The Rust runtime is not built for Android**: `--runtime rust` has no
  library in the kit.

## How the runtime differs on bionic

`rt.coil` takes Linux's branch with `comptime if target::os() == "android"`
inside it for what bionic does its own way:

| | glibc / musl | bionic |
|---|---|---|
| `errno` | `__errno_location` | `__errno` |
| file status | `statx` | `fstat` / `fstatat` and `struct stat` (API 30 for `statx`) |
| `struct sigaction` | handler, mask, flags | flags, handler, mask (LP64) |
| `struct addrinfo` | address before the name | name before the address |
| `EAI_SYSTEM` | -11 | 11 |
| `sysconf` names | `_SC_PAGESIZE` 30, processors 84 | 39, 97 |
| `atexit` | in libc | in an executable's startup objects only: a library calls `__cxa_atexit` |

## Output

A library is linked with `-z max-page-size=16384`: Google Play requires
16 KB aligned segments from 64-bit apps that target Android 15 or later.
`--target-cpu` defaults to Android's own ABI baseline: Armv8.0, and
x86-64-v2 (SSE4.2, POPCNT, no AVX) on x86-64.

An executable (a test or tool for `adb shell`) links with the NDK's clang:
`CC=$NDK/toolchains/llvm/prebuilt/<host>/bin/aarch64-linux-android28-clang`.
The kit links libraries only.

stdout and stderr of an app go nowhere: a panic is not in logcat yet.

## Tests

- `tests/cross_target_cli.rs`: objects for both triples, a library linked
  with a kit (its type, 16 KB segments, what it exports), what is refused.
- `tests/package_cli.rs`: `--emit shared` on Linux, opened by a C host.
- CI's `cross` workflow (`cross.yml`, job `android`): the release kit's
  library opened by `scripts/android/host.c`, and hello world, on an x86_64
  emulator at API 28.
