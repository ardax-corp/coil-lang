#!/usr/bin/env bash
# Run from the repository root. Only the flat (ref, ref, int) push is compiled.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
source_file=scripts/three_word_push.coil
export XDG_CACHE_HOME=$tmp/cache

trace() {
    local expected=$'three-push true 2 2 7\nthree-push false 1 1 8'
    if [[ $1 = compiled ]]; then
        expected=$'wasm-push three\nthree-push true 2 2 7\nwasm-push three\nthree-push false 1 1 8'
    fi
    [[ $(grep -E '^(wasm-push|three-push) ' "$tmp/log") = "$expected" ]]
}

check() {
    local engine=$1 out status
    shift
    out=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $out = "cleanup 2 1 1" ]]
    trace "$engine"
    if [[ $engine = mir ]]; then
        # The interpreter performs the same count changes through the same
        # helper. Its successful output must fail the compiled-route gate.
        if trace compiled; then exit 1; fi
    fi
    status=0
    out=$("$@" stop 2>"$tmp/log") || status=$?
    [[ $status = 1 && $out = "cleanup " ]]
    grep -q '^panic: after appends at ' "$tmp/log"
    trace "$engine"
    echo "$engine passed normal return and panic cleanup"
}

cargo build --release -p coil --features machine/push-route-check
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/push-route-check
"$coil" compile --root "$root" --fold-calls off "$source_file" -o "$tmp/test.ccoil"
check native "$coil" run --no-build-cache "$tmp/test.ccoil" --
check mir "$coil" run --mir "$tmp/test.ccoil" --
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --root "$root" --target wasm32-wasip1 \
        --runner "$runner" --fold-calls off "$source_file" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
    cat "$tmp/build" >&2
    engine=interpreted
    if [[ $mode = 1 ]]; then
        grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$tmp/build"
        engine=compiled
    fi
    check "$engine" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
done

# Ordinary layouts that must still decline this lowering.
COIL_WASM_CODEGEN=1 COIL_WASM_REFUSALS=1 "$coil" package --root "$root" --target wasm32-wasip1 \
    --runner "$runner" --fold-calls off scripts/three_word_fallback.coil -o "$tmp/other.wasm" 2>"$tmp/build"
for name in nested other_mask four; do
    grep -Fq "\`$name\` runs on the interpreter: unsupported wide lane push shape" "$tmp/build"
done
[[ $(node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/other.wasm" 2>"$tmp/log") = 3 ]]
if grep -q '^wasm-push three' "$tmp/log"; then exit 1; fi
