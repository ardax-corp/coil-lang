#!/usr/bin/env bash
# Soft CPU baseline for stack-IL / opt changes (see AGENTS.md).
#
# Not a hard CI gate: prints poop stats for the fair cross-lang perf subset so
# regressions are easy to spot before/after compiler changes. Requires `poop`.
# Times `coil run` on a precompiled archive (not in-memory compile+run).
# All five workloads run sequentially. See perf_matrix.sh for parallel comparisons.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
stdlib=.deps/coil-stdlib/src
if [[ ! -d "$stdlib" ]]; then
    stdlib=../coil-stdlib/src
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${BIN:-$CARGO_TARGET_DIR/release/coil}"
DURATION_MS="${DURATION_MS:-6000}"
OUT_DIR="${OUT_DIR:-/tmp/coil_poop_baseline}"

BENCHES=(
    examples/perf/mandelbrot.coil
    examples/perf/tak.coil
    examples/perf/nsieve.coil
    examples/perf/binary_trees.coil
    examples/perf/fib.coil
)

if ! command -v poop >/dev/null 2>&1; then
    echo "poop not installed; install it or skip this baseline" >&2
    exit 1
fi

echo "== Building release binary =="
RUSTC_WRAPPER= cargo build --release --quiet

mkdir -p "$OUT_DIR"
for path in "${BENCHES[@]}"; do
    name="$(basename "$path" .coil)"
    hyc="$OUT_DIR/${name}.ccoil"
    echo "== compile ${path} -> ${hyc} =="
    "$BIN" compile --root "$stdlib" --fold-calls off --auto-par off "$path" -o "$hyc" >/dev/null
    echo "== poop -d ${DURATION_MS} coil run ${name}.ccoil =="
    poop -d "$DURATION_MS" "$BIN run $hyc"
done
