---
name: coil-project
description: >-
  Set up, run or compile a Coil project. Use for missing modules, API lookup,
  coil.toml, spool, --root, helper version mismatches and capability errors.
---

# Run a Coil project

## Identify the toolchain

Start in the project directory. Check its README, manifest, CI commands and
installed `coil targets --build-id`. Preserve the project's runner and flags.
Spool resolves dependencies and translates `coil.toml` into arguments.
Raw `coil` reads neither the manifest nor `coil.lock`. A checkout alone
doesn't install a package.

In coil-lang, `cargo build` builds the driver and sibling helpers. Use
`export PATH="$PWD/target/debug:$PATH"` in that shell. For a release build
use `target/release` throughout. Building just `--bin coil` can leave
`coil-test` or `coil-debug` missing or from a different build. `coil-fmt`,
`coil-doc`, `coil-lsp` and `coil-verify` come from spool (`spool setup --tools-only`).
The rolling edge kit can lag main. Reproduce recent features with a matching
checkout build before changing code to satisfy an older diagnostic.

## Resolve an import

1. Ask the toolkit for the signature, receiver, return type and import.
   For a project API include the same source roots used to run it.
2. Check `compiler/src/builtin_docs/` for virtual module signatures and
   keywords, `compiler/src/prelude/` for embedded Coil (including `task`),
   then the dependency source for userland modules. `io` is built in,
   `io::sync` lives in coil-stdlib. Look up an actual caller in `tests/`.
3. Pass each source directory with a separate `--root`. Use the directory
   containing the first path component. Check the spelling and any `pub use`
   re-export if the module loads but the item is missing. A plain `use` is local.
   Avoid pulling in an unrelated root to silence a missing name.
4. With `--package NAME=DIR` each dependency is its own namespace: the
   project sees only its `--dep NAME[:PREFIX]` packages, a prefixed one as
   `use PREFIX::module` (`prefix = "…"` in coil.toml). `spool flags` prints
   what spool passes. See `docs/internals/packages.md`.

From coil-lang with a sibling [coil-stdlib](https://github.com/ardax-corp/coil-stdlib)
checkout (substitute `.deps/coil-stdlib/src` for the CI layout) run

```bash
stdlib=../coil-stdlib/src
coil doc show --no-pager Vec::push
coil doc show --no-pager --root "$stdlib" io::sync::println
coil --root "$stdlib" --root examples/src examples/modules.coil
```

Expect two lines, `1a4` and `45`. Trace `foo::sadge` to
`examples/src/foo/sadge.coil` and `println` to `io/sync.coil` in the stdlib.
Keep both roots for `test`, `debug`, `dissect` and `compile`.

## Separate compilation from execution

```bash
work=$(mktemp -d)
coil compile --root "$stdlib" -o "$work/fib.ccoil" examples/fib.coil &&
    coil run "$work/fib.ccoil"
```

Expect `2178309`. Stop after `compile` for a compile-only check of an entry
with `main`. Compile-time code can still run. Check a library via an importing
entry or focused test. Source runs and compilation may reuse the build cache
(`--no-build-cache` bypasses it). `run` executes the specified archive even
if the source changed. Recompile to a fresh path after edits.

Every build optimizes. The profile decides the rest: `dev` (the default)
checks every contract clause and keeps full debug info, `--release` checks
only `requires` and keeps lines for backtraces, `--profile size` trims code.
`coil package` defaults to `release`. Measure performance with `--release`.
`-O` is a hidden flag for compiler testing; don't use it to build programs.

For diagnostics use `--log-lsp` (NDJSON) or `--log-json` (SARIF) on
`compile`. Fix the earliest actionable error and repeat the same command.
For capability errors, check the operation and `coil compile --help`. Pass
only the intended grants at compilation, e.g. `--allow-read` for file input.
Library search paths grant no access. A custom native library needs
`--allow-dload STEM` plus a pin or explicit trust. System libraries require
the separate, broad `--allow-libc` grant. Avoid widening grants as a generic fix.
