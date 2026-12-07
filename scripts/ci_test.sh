#!/usr/bin/env bash
# The workspace test suite in two halves, for CI's `test (…, 1/2)` and
# `test (…, 2/2)` jobs: `cargo test` runs one test binary after another, and a
# handful of slow CLI binaries make up half of the time, so two runners each
# take about half instead of one taking all of it.
#
#   scripts/ci_test.sh 1     the slow binaries listed in SHARD1
#   scripts/ci_test.sh 2     every other test binary, plus every lib and bin
#   scripts/ci_test.sh all   both, in one cargo invocation (no sharding)
#
# Extra arguments go to the test binaries (after `--`), e.g. `--skip NAME`.
# A test binary added later lands in shard 2 on its own.
#
# Works in the bash of every CI runner (msys2 on Windows): no jq or python.
set -euo pipefail

shard="${1:?usage: scripts/ci_test.sh 1|2|all [test args]}"
shift

# About half of the suite's run time on a 4-core Linux runner (2026-12).
SHARD1="package_cli auto_par_cli debug_cli pipeline"

# Every integration test target in the workspace. `cargo metadata` prints a
# target's "kind" first, then "crate_types", then "name".
all_tests=$(cargo metadata --no-deps --format-version 1 \
  | grep -o '"kind":\["test"\],"crate_types":\["bin"\],"name":"[^"]*"' \
  | sed 's/.*"name":"//; s/"$//' | sort -u)

args=()
case "$shard" in
  1)
    for t in $SHARD1; do
      if ! grep -qx "$t" <<<"$all_tests"; then
        echo "::error::scripts/ci_test.sh: no test target named $t (update SHARD1)" >&2
        exit 1
      fi
      args+=(--test "$t")
    done ;;
  2)
    args+=(--lib --bins)
    while read -r t; do
      case " $SHARD1 " in *" $t "*) ;; *) args+=(--test "$t") ;; esac
    done <<<"$all_tests" ;;
  all) args+=(--lib --tests --bins) ;;
  *) echo "usage: scripts/ci_test.sh 1|2|all [test args]" >&2; exit 2 ;;
esac

# A FAILED summary with exit 0 must still fail the job.
log="$(mktemp)"
set +e
cargo test --workspace "${args[@]}" --no-fail-fast -- "$@" 2>&1 | tee "$log"
code="${PIPESTATUS[0]}"
set -e
if grep -E -q 'test result: FAILED|error: test failed' "$log" && [ "$code" -eq 0 ]; then
  echo "::error::tests reported failure but cargo exited 0" >&2
  exit 1
fi
exit "$code"
