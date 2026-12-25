#!/usr/bin/env bash
# Build release coil and wasm32-wasip1 coil-embed with machine/child-worklist-check.
# Require the disposition itself after slot selection. A zero mask still
# needs a Coil plan. A stream with no resolved children supplies no evidence.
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
    awk -v strategy="$strategy" -v fixture="$fixture" '
        /^child-source / { source = $0; next }
        /^child-worklist / {
            if ($2 != "coil") bad++
            if (source == "child-source worklist array 6 2 2" && $0 == "child-worklist coil 2 0 2 2 2") array++
            if (source == "child-source worklist enum 2 0 2") {
                if ($0 == "child-worklist coil 2 0 2 2 2") retained++
                if ($0 == "child-worklist coil 2 0 2 3 33") both++
            }
            if (source == "child-source worklist instance 1 0 1" && $0 == "child-worklist coil 1 0 1 0 0") one++
            if (source == "child-source worklist instance 3 0 3" && $0 == "child-worklist coil 3 0 3 0 0") three++
            if (source == "child-source worklist instance 13 0 13") dense = 1
            if (dense) {
                steps = steps "/" $4 ":" $5 ":" $6 ":" $7
                if ($4 == 12) dense = 0
            }
            source = ""
        }
        END {
            if (bad) exit 1
            if (fixture == "child_worklist_dense") exit (steps != "/0:4:0:0/4:4:0:0/8:4:12:67/12:1:1:1")
            if (strategy == "rc") exit !(array && retained && both)
            exit !(one && three)
        }
    ' "$1"
}

check() {
    local engine=$1 out
    shift
    out=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $out == "$want" ]]
    trace "$tmp/log" || { cat "$tmp/log" >&2; return 1; }
    # Output alone must never suffice, including for empty schedules.
    sed 's/^child-worklist coil /child-worklist rust /' "$tmp/log" >"$tmp/control"
    if trace "$tmp/control"; then return 1; fi
    sed '/^child-worklist /d' "$tmp/log" >"$tmp/control"
    if trace "$tmp/control"; then return 1; fi
    echo "$fixture $strategy $engine passed"
}

for strategy in rc arena gc dense; do
    fixture=child_worklist
    want="16 2 4 1"
    if [[ $strategy == dense ]]; then
        strategy=rc
        fixture=child_worklist_dense
        want="11 4 123"
    fi
    args=(--root "$root" --fold-calls off --memory "$strategy" "scripts/$fixture.coil")
    check native "$coil" --no-build-cache "${args[@]}"
    check mir "$coil" --mir --no-build-cache "${args[@]}"
    for mode in 0 1; do
        COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
            --runner "$runner" "${args[@]}" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        if [[ $mode == 1 ]]; then
            grep -E '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter' "$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        fi
        check "wasi-$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
    done
done
