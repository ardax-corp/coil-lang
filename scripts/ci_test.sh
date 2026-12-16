#!/usr/bin/env bash
# CI runs the slow group on one runner and alternates the other integration
# targets between two more runners to bound link space and wall time.
#
#   scripts/ci_test.sh 1     the slow binaries listed in SHARD1
#   scripts/ci_test.sh 2     even indices of the rest, plus every lib and bin
#   scripts/ci_test.sh 3     odd indices of the rest
#   scripts/ci_test.sh all   one cargo invocation (no sharding)
#
# Extra arguments go to the test binaries (after `--`), e.g. `--skip NAME`.
# Works in the bash of every CI runner (msys2 on Windows): no jq or python.
set -euo pipefail

shard="${1:?usage: scripts/ci_test.sh 1|2|3|all [test args]}"
shift

# About half of the suite's run time on a 4-core Linux runner (2026-12).
SHARD1="package_cli auto_par_cli debug_cli pipeline"

# Every integration test target in the workspace. `cargo metadata` prints a
# target's "kind" first, then "crate_types", then "name".
all_tests=$(cargo metadata --no-deps --format-version 1 \
  | grep -o '"kind":\["test"\],"crate_types":\["bin"\],"name":"[^"]*"' \
  | sed 's/.*"name":"//; s/"$//' | LC_ALL=C sort -u)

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
  2|3)
    if [[ $shard == 2 ]]; then args+=(--lib --bins); fi
    index=0
    while read -r t; do
      case " $SHARD1 " in *" $t "*) continue ;; esac
      if (( index % 2 == shard - 2 )); then args+=(--test "$t"); fi
      index=$((index + 1))
    done <<<"$all_tests" ;;
  all) args+=(--lib --tests --bins) ;;
  *) echo "usage: scripts/ci_test.sh 1|2|3|all [test args]" >&2; exit 2 ;;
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
