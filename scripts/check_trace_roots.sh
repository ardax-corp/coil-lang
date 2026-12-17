#!/usr/bin/env bash
# Run from the checkout root with native and WASI release products.
set -euo pipefail
target=${CARGO_TARGET_DIR:-target}
coil="$target/release/coil"
runner="$target/wasm32-wasip1/release/coil-embed.wasm"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export XDG_CACHE_HOME="$tmp/cache" COIL_ROOT_PARITY=report
unset COIL_NO_FIBERS COIL_ROOT_SNAPSHOT_MAX
args=(scripts/trace_roots.coil --root "${1:-.deps/coil-stdlib/src}" --memory gc --auto-par off --fold-calls off --no-build-cache)

retained() {
    local source=$1
    shift
    "$@" >"$tmp/out" 2>"$tmp/log"
    grep -qx 'kept 0' "$tmp/out"
    grep -qx "coil roots: gc incomplete source=$source.* retain-all" "$tmp/log"
    if grep -q '^coil roots: gc complete ' "$tmp/log"; then exit 1; fi
    echo "retain-all ($source)"
}

retained parked-frames env COIL_NO_FIBERS=1 "$coil" --mir "${args[@]}"
retained snapshot env COIL_ROOT_SNAPSHOT_MAX=0 "$coil" --mir "${args[@]}"
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode "$coil" package "${args[@]}" --target wasm32-wasip1 \
        --runner "$runner" -o "$tmp/gc.wasm"
    retained wasm env node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/gc.wasm"
done
