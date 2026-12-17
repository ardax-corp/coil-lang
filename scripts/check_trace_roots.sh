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

bash scripts/check_parked_trace.sh "${1:-.deps/coil-stdlib/src}"
retained snapshot env COIL_ROOT_SNAPSHOT_MAX=0 "$coil" --mir "${args[@]}"
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode "$coil" package "${args[@]}" --target wasm32-wasip1 \
        --runner "$runner" -o "$tmp/gc.wasm"
    run=(node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/gc.wasm")
    if [[ $mode == 0 ]]; then
        "${run[@]}" >"$tmp/out" 2>"$tmp/log"
        grep -Eq '^kept [1-9][0-9]*$' "$tmp/out"
        grep -q '^coil roots: wasi interp chain frames=2 ' "$tmp/log"
        grep -q '^coil roots: wasi yield generation=1 words=[1-9]' "$tmp/log"
        grep -q '^coil roots: gc complete .*static=[1-9].*parity=ok$' "$tmp/log"
        echo "interpreted WASI caller and parked generator traced"
        # Admit the active callers but leave the combined census one word short.
        total=$(awk '/^coil roots: wasi yield / {split($7,a,"="); print a[2]; exit}' "$tmp/log")
        retained wasm env COIL_ROOT_SNAPSHOT_MAX=$((total - 1)) "${run[@]}"
        grep -q '^coil roots: wasi interp chain frames=2 ' "$tmp/log"
    else
        retained wasm "${run[@]}"
        grep -q '^coil roots: wasi compiled chain frames=2 ' "$tmp/log"
    fi
done
