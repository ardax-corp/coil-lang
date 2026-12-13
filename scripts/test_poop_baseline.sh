#!/usr/bin/env bash
# Exercise the real release compiler and archives without timing or perf counters.
set -euo pipefail
cd "$(dirname "$0")/.."
export OUT_DIR
OUT_DIR="$(mktemp -d)"
trap 'rm -rf "$OUT_DIR"' EXIT

compile_or_run() {
    if [[ $1 == compile && " $* " != *" --auto-par off "* ]]; then
        echo "Expected sequential compilation: $*" >&2
        return 1
    fi
    if [[ $1 == compile && " $* " != *" --fold-calls off "* ]]; then
        echo "Expected call folding disabled: $*" >&2
        return 1
    fi
    "${CARGO_TARGET_DIR:-target}/release/coil" "$@"
}

poop() {
    local command
    read -ra command <<< "$3"
    "${command[@]}"
}

export -f compile_or_run poop
BIN=compile_or_run bash scripts/poop_baseline.sh
