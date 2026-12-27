#!/usr/bin/env bash
# Build the binaries a CI harness cell runs (scripts/ci_harness.sh) and put
# them in harness-bin/:
#
#   scripts/ci_harness_build.sh debug     coil + coil-test, `ci-debug` profile
#   scripts/ci_harness_build.sh release   coil + coil-test, release
#   scripts/ci_harness_build.sh rc-check  release coil-test with the count check
#                                         and its coil (harness-bin/rc-check/)
#
# `ci-debug` (Cargo.toml) keeps what the debug cells are for, debug
# assertions, overflow checks and the MIR verifier after every pass, at
# opt-level 1: the same corpus runs several times faster than unoptimized.
set -euo pipefail

# Function names stay in, for the stack a crash report prints
# (coil-test/src/crash.rs).
names=(--config 'profile.release.strip="debuginfo"')

mode="${1:?usage: scripts/ci_harness_build.sh debug|release|rc-check}"
mkdir -p harness-bin
case "$mode" in
  debug)
    cargo build --profile ci-debug --bin coil --bin coil-test
    cp target/ci-debug/coil target/ci-debug/coil-test harness-bin/ ;;
  release)
    cargo build --release "${names[@]}" --bin coil --bin coil-test
    cp target/release/coil target/release/coil-test harness-bin/ ;;
  rc-check)
    # `coil test` re-execs `coil-test`; the rc-check cell runs this harness
    # directly, and it runs each native case with the `coil` beside it.
    cargo build --release "${names[@]}" -p coil -p coil-test --features coil-test/rc-check --target-dir target/rc-check
    mkdir -p harness-bin/rc-check
    cp target/rc-check/release/coil target/rc-check/release/coil-test harness-bin/rc-check/ ;;
  *) echo "usage: scripts/ci_harness_build.sh debug|release|rc-check" >&2; exit 2 ;;
esac
ls -l harness-bin
