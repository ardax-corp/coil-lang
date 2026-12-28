#!/usr/bin/env bash
# Put the compiled runtime into a `coil.wasm`, which else compiles it on every
# run: a page has no place to keep it. Needs Node 22.
#
#   scripts/wasm/embed_runtime.sh COIL_WASM
set -euo pipefail

coil="${1:?usage: scripts/wasm/embed_runtime.sh COIL_WASM}"
scripts="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -r "$work"' EXIT
cp "$coil" "$work/coil.wasm"
(cd "$work" && node --no-warnings --no-turbo-fast-api-calls "$scripts/wasi_coil.mjs" coil.wasm targets --write-runtime runtime.mir)
python3 "$scripts/embed_runtime.py" "$coil" "$work/runtime.mir"
