#!/usr/bin/env bash
# CI runs the slow binaries on two runners of their own and alternates the
# other integration targets between two more, to bound link space and wall
# time (one slow group took 55-60 min on windows-gnu, past its job limit:
# #3442).
#
#   scripts/ci_test.sh 1     the slow binaries listed in SHARD1
#   scripts/ci_test.sh 2     even indices of the rest, plus every lib and bin
#   scripts/ci_test.sh 3     odd indices of the rest
#   scripts/ci_test.sh 4     the slow binaries listed in SHARD4
#   scripts/ci_test.sh all   one cargo invocation (no sharding)
#
# Extra arguments go to the test binaries (after `--`), e.g. `--skip NAME`.
# CI_TEST_PROFILE names the cargo profile to build the tests with (CI sets
# `ci-debug`: `dev` at opt-level 1); unset, cargo's default `dev`.
# Works in the bash of every CI runner (msys2 on Windows): no jq or python.
set -euo pipefail

shard="${1:?usage: scripts/ci_test.sh 1|2|3|4|all [test args]}"
shift

# About half of the suite's run time on a 4-core Linux runner (2026-12),
# split in two. On windows-gnu (2026-12-23): package_cli 19 min and
# pipeline about 9; auto_par_cli 25 and debug_cli 5. coil_runtime_cli took 5
# to 10 (12-24), which put shard 3 past its hour on a slow runner.
SHARD1="package_cli pipeline coil_runtime_cli"
SHARD4="auto_par_cli debug_cli"

# Every integration test target in the workspace. `cargo metadata` prints a
# target's "kind" first, then "crate_types", then "name".
all_tests=$(cargo metadata --no-deps --format-version 1 \
  | grep -o '"kind":\["test"\],"crate_types":\["bin"\],"name":"[^"]*"' \
  | sed 's/.*"name":"//; s/"$//' | LC_ALL=C sort -u)

args=()
case "$shard" in
  1|4)
    group=$SHARD1
    if [[ $shard == 4 ]]; then group=$SHARD4; fi
    for t in $group; do
      if ! grep -qx "$t" <<<"$all_tests"; then
        echo "::error::scripts/ci_test.sh: no test target named $t (update SHARD$shard)" >&2
        exit 1
      fi
      args+=(--test "$t")
    done ;;
  2|3)
    if [[ $shard == 2 ]]; then args+=(--lib --bins); fi
    index=0
    while read -r t; do
      case " $SHARD1 $SHARD4 " in *" $t "*) continue ;; esac
      if (( index % 2 == shard - 2 )); then args+=(--test "$t"); fi
      index=$((index + 1))
    done <<<"$all_tests" ;;
  all) args+=(--lib --tests --bins) ;;
  *) echo "usage: scripts/ci_test.sh 1|2|3|4|all [test args]" >&2; exit 2 ;;
esac

profile=()
if [[ -n "${CI_TEST_PROFILE:-}" ]]; then profile=(--profile "$CI_TEST_PROFILE"); fi

# Programs run on the runtime written in Coil, whose MIR coil compiles once
# per build and engine and keeps (coil-runtime/src/bodies.rs). In a debug
# build that first compile takes longer than the time limits some tests set,
# so build, then run coil once on each engine, as a user's first run does.
cargo test --workspace ${profile[@]+"${profile[@]}"} "${args[@]}" --no-run
target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
profile_dir="${CI_TEST_PROFILE:-debug}"
if [[ $profile_dir == dev ]]; then profile_dir=debug; fi
warm="$(mktemp -d)"
printf 'fn main() {}\n' >"$warm/warm.coil"
for engine in native wasm; do
  "$target_dir/$profile_dir/coil" "$warm/warm.coil" --engine "$engine" || echo "warning: coil did not run $warm/warm.coil on $engine"
done

# A FAILED summary with exit 0 must still fail the job.
log="$(mktemp)"
set +e
cargo test --workspace ${profile[@]+"${profile[@]}"} "${args[@]}" --no-fail-fast -- "$@" 2>&1 | tee "$log"
code="${PIPESTATUS[0]}"
set -e
if grep -E -q 'test result: FAILED|error: test failed' "$log" && [ "$code" -eq 0 ]; then
  echo "::error::tests reported failure but cargo exited 0" >&2
  exit 1
fi
exit "$code"
