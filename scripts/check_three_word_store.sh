#!/usr/bin/env bash
# Inspect every published value. The first child dies only after both
# copies are displaced. Independent finalizers contribute in any order.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
source_file=scripts/three_word_store.coil

trace() {
    awk -v expected="$1" '
        /^wasm-store three$/ { order = order "W" }
        /^three-store / {
            if ($0 == "three-store coil 0 0") order = order "0"
            else if ($0 == "three-store coil 1 1") order = order "1"
            else if ($0 == "three-store coil 2 2") order = order "2"
            else bad++
        }
        END { if (bad || order != expected) exit 1 }
    ' "$tmp/log"
}

check() {
    local engine=$1 out status expected order
    shift
    local -a args=()
    for expected in '94.1003.113.1014.10105.20105 111' '94.1003.113.1014..' '94.1003.113.1014..'; do
        status=0
        out=$("$@" "${args[@]}" 2>"$tmp/log") || status=$?
        [[ $out = "$expected" ]]
        if (( ${#args[@]} )); then
            # The final store at len or -1 has no publication event.
            # Its defer prints a dot exactly once on unwind.
            [[ $status = 1 ]]
            grep -q '^panic: index out of bounds at .*three_word_store.coil:' "$tmp/log"
            order=W0W1W2W1W
        else
            [[ $status = 0 ]]
            order=W0W1W2W1W2
        fi
        if [[ $engine = compiled ]]; then
            trace "$order"
        else
            trace "${order//W/}"
            if trace "$order"; then exit 1; fi
            if [[ $engine = native ]]; then
                grep -Eq '^native: [1-9][0-9]* compiled, .* 0 refused$' "$tmp/log"
            fi
        fi
        args+=(x)
    done
    echo "$engine passed carry, replacement, swap, duplicate and bounds checks"
}

cargo build --release -p coil --features machine/push-route-check
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/push-route-check
"$coil" compile --root "$root" --fold-calls off "$source_file" -o "$tmp/test.ccoil"
check native env COIL_NATIVE_STATS=why "$coil" run --no-build-cache "$tmp/test.ccoil" --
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

COIL_WASM_CODEGEN=1 COIL_WASM_REFUSALS=1 "$coil" package --root "$root" --target wasm32-wasip1 \
    --runner "$runner" --fold-calls off scripts/three_word_fallback.coil -o "$tmp/other.wasm" 2>"$tmp/build"
for name in store_nested store_other_mask store_four; do
    grep -Fq "\`$name\` runs on the interpreter: unsupported wide lane store shape" "$tmp/build"
done
[[ $(node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/other.wasm" 2>"$tmp/log") = 3 ]]
if grep -q '^wasm-store three' "$tmp/log"; then exit 1; fi
