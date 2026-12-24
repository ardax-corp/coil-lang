#!/usr/bin/env bash
# The array is the only owner between calls. Child 1 occurs three times,
# child 2 once. The read must leave those counts alone on every iteration.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
source_file=scripts/three_word_index.coil

trace() {
    awk -v expected="$1" '
        /^wasm-index three$/ { order = order "W" }
        /^three-index / {
            if ($0 == "three-index 0 3 3") order = order "A"
            else if ($0 == "three-index 1 1 3") order = order "B"
            else bad++
        }
        END { if (bad || order != expected) exit 1 }
    ' "$tmp/log"
}

check() {
    local engine=$1 out status expected order
    shift
    local -a args=()
    for expected in '....215837 1 1' '....224337 1 1' '...' '...'; do
        status=0
        out=$("$@" "${args[@]}" 2>"$tmp/log") || status=$?
        [[ $out = "$expected" ]]
        if [[ $expected = ... ]]; then
            # The third read used len or -1. Its defer ran once and the
            # program stopped without consuming any output for that read.
            [[ $status = 1 ]]
            grep -q '^panic: index out of bounds at .*three_word_index.coil:' "$tmp/log"
            order=WAWBW
        else
            [[ $status = 0 ]]
            order=WAWBWAWB
            if (( ${#args[@]} )); then order=WAWBWBWB; fi
        fi
        case $engine in
            compiled) trace "$order" ;;
            mir|interpreted)
                trace "${order//W/}"
                if trace "$order"; then exit 1; fi ;;
            native) grep -Eq '^native: [1-9][0-9]* compiled, .* 0 refused$' "$tmp/log" ;;
        esac
        args+=(x)
    done
    echo "$engine passed duplicate, distinct, upper and negative index checks"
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
for name in read_nested read_other_mask read_four; do
    grep -Fq "\`$name\` runs on the interpreter: unsupported wide lane index shape" "$tmp/build"
done
[[ $(node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/other.wasm" 2>"$tmp/log") = 3 ]]
if grep -q '^wasm-index three' "$tmp/log"; then exit 1; fi
