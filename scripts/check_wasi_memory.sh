#!/usr/bin/env bash
# check_wasi_memory.sh COIL COIL_EMBED_WASM STDLIB_ROOT
set -euo pipefail
coil=$(realpath "$1")
runner=$(realpath "$2")
stdlib=$(realpath "$3")
scripts=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for codegen in 0 1; do
    COIL_WASM_CODEGEN=$codegen "$coil" package --target wasm32-wasip1 --runner "$runner" \
        --root "$stdlib" --no-build-cache --fold-calls off --allow-memory \
        "$scripts/wasm_allocator.coil" -o "$tmp/test.wasm" 2>"$tmp/log" || { cat "$tmp/log" >&2; exit 1; }
    if [[ $codegen == 1 ]]; then
        grep -E '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$tmp/log"
    fi
    # V8's page unit is 64 KiB, distinct from the allocator's page size.
    node --no-warnings --no-turbo-fast-api-calls --wasm-max-mem-pages=1024 \
        "$scripts/wasi_coil.mjs" "$tmp/test.wasm" >"$tmp/got"
    printf 'reuse OK\nlayout OK\n' | diff -u - "$tmp/got"
    echo "WASI allocator passed (COIL_WASM_CODEGEN=$codegen)"
done
