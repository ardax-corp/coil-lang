#!/usr/bin/env bash
# Build the binaries a CI harness cell runs (scripts/ci_harness.sh) and put
# them in harness-bin/:
#
#   scripts/ci_harness_build.sh debug     coil + coil-test, `ci-debug` profile
#   scripts/ci_harness_build.sh release   coil + coil-test, release
#
# `ci-debug` (Cargo.toml) keeps what the debug cells are for, debug
# assertions, overflow checks and the MIR verifier after every pass, at
# opt-level 1: the same corpus runs several times faster than unoptimized.
set -euo pipefail

mode="${1:?usage: scripts/ci_harness_build.sh debug|release}"
mkdir -p harness-bin
case "$mode" in
  debug)
    cargo build --profile ci-debug --bin coil --bin coil-test
    cp target/ci-debug/coil target/ci-debug/coil-test harness-bin/ ;;
  release)
    cargo build --release --bin coil --bin coil-test
    cp target/release/coil target/release/coil-test harness-bin/ ;;
  *) echo "usage: scripts/ci_harness_build.sh debug|release" >&2; exit 2 ;;
esac
ls -l harness-bin
