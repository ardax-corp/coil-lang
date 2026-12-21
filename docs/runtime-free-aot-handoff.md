# Paused runtime-free AOT work on #3488

This handoff covers `codex/runtime-free-aot` only. Keep the normal package default and the fail-closed `--runtime-free` flag. No scheduler patches are included. The branch is an experiment and full strict Spool does not yet link.

## Revisions and results

- Previous published compiler head was `140aeefa9b358d5f3b2898b8ba2b0e3d292b2582`. The retained projection checkpoint was `9454f31611a208c94f4b5cfa7b5e310a3fc8cd51`.
- At `bab11229e97ac4a2ccbf8c3ff021a39127970836`, Linux x86-64 GNU debug tools passed hosted and strict chunked reads, the four standalone scheduler compiler reproducers, the real Fetch constructor, and mixed-record cleanup. The small portable CLI matched eight cases. Nine strict binary audits passed. The hosted loopback Range control downloaded 8 MiB in four out-of-order parts, recovered one dropped request and left only the completed file.
- At `3fef87c50b1aa9272513aa1275e5cd10e4133d51`, the latest compiler code before this document, the focused stream suite passed nested read-only helper loans, wildcard errors, injected read failure, mutation rejection, reconstructed text fields and owned error propagation. Four strict binary audits passed. Four field-construction allocation failures and five record/error allocation failures drained all owners. The broader suite was interrupted on the Spool-specific control when work paused. No all-platform result is claimed for this head.
- Unmodified Spool `3b19c4041f6878cba18a96b9eea3d4ea518e594e` now stops at E0900 in `Vec::with_capacity$scalar`, block 0, Alloc. The outbound Range client stops at E0900 in `fetch::fetch_to`, unsupported finalizer or ownership flow. Both failed before link. Hosted Spool building a strict child proves only the child. Full strict Spool project builds, actual strict Range execution and link audits remain pending.

## Local replay

Use Linux x86-64 GNU, the dependency checkouts listed in `scripts/runtime_free_discovery.py` under DEPS and the matching libtls.a. The tested native archive had SHA-256 `14e9d0cdec808697f5d6d1579140540a3979d9dd53f18592072110b7d4da008a`. Export absolute SPOOL, DEPS and TLS paths. Run from this checkout in Bash.

```bash
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked -p coil -p coil-rt
bin="$CARGO_TARGET_DIR/debug"
python3 -Bu scripts/runtime_free_stream.py "$bin" "$DEPS/stdlib/src" "$SPOOL/src" "$DEPS" "$TLS"
tmp=$(mktemp -d)
roots=(--root "$SPOOL/src")
for dep in "$DEPS"/*; do roots+=(--root "$dep/src"); done
strict_package() {
    COIL_RT_LIB="$tmp/missing.a" "$bin/coil" package "${roots[@]}" \
      --allow-dload tls --dload-trusted tls --allow-net --allow-exec \
      --allow-exit --allow-read --allow-write --allow-env --runtime-free \
      --link-static "tls=$TLS" --link-arg="-Wl,-Map,$2.map" -o "$2" "$1"
}
(cd "$SPOOL" && strict_package spool.coil "$tmp/spool")
```

For the separate outbound check, save this source as `$tmp/range.coil` and run `strict_package "$tmp/range.coil" "$tmp/range"`. Only use this HTTP client with the isolated loopback server. It keeps the pinned default parallel threshold.

```coil
use fetch::{download_with, fetch_opts, Fetch};
use env::{args, exit};
use io::{stdout, write};
use string::to_bytes;

fn main() {
    let a = match args() { Result::Ok(v) => v, Result::Err(_) => Vec::new(), };
    let defaults = fetch_opts("loopback");
    let opts = new Fetch(false, defaults.jobs, defaults.progress, defaults.label, defaults.parallel_min);
    match download_with(opts, a[1], a[2], a[3]) {
        Result::Ok(hex) => { let _ = write(stdout(), to_bytes(hex)); exit(0); },
        Result::Err(e) => { let _ = write(stdout(), to_bytes(e)); exit(23); },
    };
}
```

## Detached scheduler check

One local check paired compiler `bab11229e97ac4a2ccbf8c3ff021a39127970836` with scheduler `30ceb66776327bd2cbed1e922280f8bbf814c3d2`. The detached tree was `94391c123e06e08b3f4ba8a4d547c5313db5cb89`. Reproduce in a separate worktree at that compiler commit using the scheduler README, copying its scheduler directory, parity script and tests. Apply roots, entry, reactor and scopes. Omit strict-static-words because both accesses already pass the compiler's cleanup check. Build matching CLI and archive, then use the context archive and parity command from scope_parity.sh with `--only task_park --only task_fail --only no_task --only plain --require-strict`.

All four hosted JIT and hosted AOT cases passed, including both audit negative controls. Only strict plain built and passed its runtime and scheduler audit. The strict task_park case rejected the outer call in __sc_body2, task_fail rejected observable TaskError matching, and no_task rejected inner after ownership lowering. This was a single detached test. Later scheduler changes have not been integrated or verified here.

The compiler owns typed entry, capture moves and disposal. Failed submission leaves disposal with the caller. Successful publication gives that duty to the scheduler even on cancellation. Exchange View and Watch roots together. Do not park a synchronous reader until its guards are isolated too. Keep signed FFI and initialized in/out cell checks in the compiler and native readiness in the scheduler.

## On resumption

1. Verify checked scalar reservation, failed growth and ownership independently. Preserve native destructor and partial-construction cleanup before admitting the HTTP client. Do not bypass the runtime-free verifier.
2. Audit actual linker arguments, map, symbols and imports. Distinguish approved rustls objects from libcoil.a, coil-rt or a hosted driver. Run strict Spool against a disposable real path dependency and populated offline lockfile.
3. Test the unchanged outbound client against an out-of-process 8 MiB loopback server. Require out-of-order completion, a dropped range, retry and part cleanup. Also exercise progress under a PTY and verify shared Meter rollback and final total. Keep Windows shell requirements separate from native thread support.
4. Recheck the native matrix at the eventual integration head. Leave earlier drafts open pending review.
