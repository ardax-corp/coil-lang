#!/usr/bin/env bash
# Run from the repository root. Require one Coil schedule per released
# row, failing even if the generic walk produced the same checksum.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fixture=scripts/dense_pair_route.coil
target=${CARGO_TARGET_DIR:-target}
coil=$target/debug/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm

check() {
    local engine=$1 output planned dynamic
    shift
    output=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    planned=$(grep -cx 'dense-pair-route coil' "$tmp/log" || true)
    dynamic=$(grep -cx 'dense-pair-route dynamic' "$tmp/log" || true)
    echo "$engine coil=$planned dynamic=$dynamic checksum=$output"
    [[ $output = 2408 && $planned = 64 && $dynamic = 0 ]]
}

cargo build -p coil --features machine/spill-route-check
"$coil" compile --root "$root" --fold-calls off "$fixture" -o "$tmp/test.ccoil"
check native "$coil" run "$tmp/test.ccoil"
check mir "$coil" run --mir "$tmp/test.ccoil"
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/spill-route-check
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
        --runner "$runner" --root "$root" --fold-calls off "$fixture" -o "$tmp/test.wasm" 2> "$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
    cat "$tmp/build" >&2
    if [[ $mode = 1 ]]; then
        grep -Eq "^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter" "$tmp/build"
    fi
    check "wasi-$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
done
