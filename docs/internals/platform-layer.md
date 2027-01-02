# Platform layer

A target file (`target.toml`, [cross-targets.md](cross-targets.md)) can
name an `os_name` the runtime written in Coil has no system layer for: a
console, a board, a kernel. There the runtime reaches the system only
through a table of C functions, `coil_platform.h`, that the port implements
(#3518). Nothing else in the runtime changes: it is the same `rt.coil` as
on Linux, with the POSIX functions it calls defined in Coil on top of the
table.

```
coil package --target ./board.toml --emit lib game.coil -o out/libgame.a
cc -c my_platform.c -I out -o out/my_platform.o   # implements coil_platform.h
# link out/libgame.a and out/my_platform.o with the platform's own tools
```

`coil package` writes `coil_platform.h` beside the output, with `game.h`.

## Which targets

`target::family()` is `"platform"` for an `os_name` outside linux, android,
macos, ios, freebsd and windows (`TargetFacts::for_triple`, the
`KNOWN_UNIX` list), and wasm keeps `"wasm"`. `rt.coil` takes its usual Unix
code there, except for the blocks that declare the C library's functions:
in their place the `target::family() == "platform"` branch (beside the
Windows one) declares the table and defines the POSIX names in Coil.

## The table

`compiler/src/prelude/coil_platform.h` (version 1) is the reference. In short:

| Group | Functions |
|-------|-----------|
| Memory | `map`, `unmap` (also part of a mapping), `protect`, `page_size` |
| Threads | `cpus`, `thread_start` (the runtime's stack or the platform's), `thread_join`, `thread_self`, `yield`, `stack` |
| Locks | `lock_init`, `lock`, `unlock`, `lock_destroy`; `cond_init`, `cond_wait` (deadline in wall-clock ns, or none), `cond_signal` (one or all), `cond_destroy`; 64 bytes each |
| Thread-local values | `key_create` (with a destructor), `key_delete`, `key_get`, `key_set` |
| Time | `clock` (monotonic or wall, ns), `sleep` |
| The rest | `write` (stdout and stderr), `random`, `errno`, `environ` |

Besides the table the runtime calls only the C basics every C library has:
`malloc`, `calloc`, `realloc`, `free`, `memcpy`, `memmove`, `memset`,
`memcmp`, `strcmp`, `fmod`, `pow`, `abort`, `exit`, `atexit`.
`scripts/platform/freestanding.py` checks that list.

Error numbers are Linux's. The runtime's records for the system keep
Linux's sizes (a lock or a condition: 64 bytes; a thread's attributes).

## What the Coil side does

- **Files, sockets, processes, signals, the terminal**: not in the table.
  Their functions fail with `ENOSYS`; `getaddrinfo` with `EAI_SYSTEM`.
  Signal handlers are taken and never run. Standard input reads as empty.
  The groups are those of `scripts/platform/runtime_imports.txt`
  (`optional`).
- **Pipes**, which threads and tasks wake each other with (`w_wait`, the
  reactor), live in the runtime's memory: a table at `G_PF_PIPES` of
  records with a 256-byte ring, under one lock and one condition that every
  write and close signals. Descriptors start at 1000. `poll` waits on that
  condition, with stdout and stderr always writable and stdin at its end;
  a poll with no descriptor sleeps. `fcntl` takes `O_NONBLOCK` on a pipe.
- **Memory**: `mmap` of anonymous memory is `map`; `madvise` with
  `MADV_DONTNEED` zeroes the range, the other advice does nothing.
- **Threads**: the `pthread_*` names keep the attribute record the
  runtime allocates (stack, size, detached) and call `thread_start`.
- **Arguments**: none (`/proc` is not there). The environment is what
  `coil_platform_environ` gives: `getenv` searches it, and `setenv` and
  `unsetenv` put a new array in its place (the old one stays, as another
  thread may be reading it).

## Test

`scripts/platform/freestanding.py` describes Linux x86-64 with
`os_name = "freestanding"`, implements the table with libc and POSIX threads
(`scripts/platform/linux_platform.c`), and runs each corpus file without
files, sockets or processes both ways: packaged for the host as usual, and
for the target file, linked with `cc`. Stdout and the exit code must agree.
Over `tests/` that is about 2,180 files; a file whose host build does not
finish (a `decreases` loop, with no contract checks in a package) is
skipped.
CI's `harness native` cell runs it over `tests/tasks` and `tests/memory`.
`// @skip platform <why>` in a file's header leaves it out.
