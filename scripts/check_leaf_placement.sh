#!/usr/bin/env bash
# Build release coil and wasm32-wasip1 coil-embed with machine/leaf-route-check.
# map_both checks custom equality, duplicate children and finalizer timing.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export XDG_CACHE_HOME=$tmp/cache

trace() {
    awk '
        /^leaf-placement / {
            if (NF != 6 || $3 != "coil") bad++
            if ($2 == "vector") {
                if ($0 == "leaf-placement vector coil 1 1 1") order = order "I"
                else if ($0 == "leaf-placement vector coil 0 3 0") order = order "Q"
                else bad++
            } else if ($2 == "entry") {
                if ($0 == "leaf-placement entry coil 1 2 0") deferred++
                if ($0 == "leaf-placement entry coil 1 1 1") immediate++
            } else bad++
        }
        END { if (bad || order != "IQII" || !deferred || !immediate) exit 1 }
    ' "$1"
}

check() {
    local engine=$1 out
    shift
    out=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $out == "31 11112 1 5 4 1 12" ]]
    trace "$tmp/log" || { cat "$tmp/log" >&2; return 1; }
    echo "$engine passed"
}

"$coil" compile --root "$root" --fold-calls off scripts/map_both.coil -o "$tmp/map.ccoil"
check native env COIL_NATIVE_STATS=why "$coil" run "$tmp/map.ccoil"
grep -Eq '^native: [1-9][0-9]* compiled, .* 0 refused$' "$tmp/log"
check cached env COIL_NATIVE_STATS=why "$coil" run "$tmp/map.ccoil"
grep -qx 'native: code from the cache' "$tmp/log"
check mir "$coil" run --mir "$tmp/map.ccoil"
# Keep the output unchanged and corrupt only the evidence.
sed 's/vector coil/vector rust/' "$tmp/log" >"$tmp/control"
if trace "$tmp/control"; then exit 1; fi
sed '/vector coil 0 3 0/d' "$tmp/log" >"$tmp/control"
if trace "$tmp/control"; then exit 1; fi

for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
        --runner "$runner" --root "$root" --fold-calls off scripts/map_both.coil -o "$tmp/map.wasm" \
        2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
    if [[ $mode == 1 ]]; then
        grep -E '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter' "$tmp/build"
    fi
    check "wasi-$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/map.wasm"
done
