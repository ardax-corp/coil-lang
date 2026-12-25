#!/usr/bin/env bash
# Use release coil and wasm32-wasip1 coil-embed built with
# machine/push-route-check. Counting has its own check_three_word_store.sh.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
export XDG_CACHE_HOME=$tmp/cache

trace() {
    awk -v want="$1" '
        /^wasm-store three$/ { steps = steps "W" }
        /^three-store / { bad++ }
        /^three-resource / {
            if ($0 == "three-resource coil 4") steps = steps "C"
            else if ($0 == "three-resource coil 3") steps = steps "R"
            else bad++
        }
        END { if (bad || steps != want) exit 1 }
    ' "$2"
}

check() {
    local mode=$1 status out want
    shift
    local -a args=()
    for n in 0 1 2; do
        status=0
        out=$("$@" "${args[@]}" 2>"$tmp/log") || status=$?
        # Each W marks an actual compiled Wasm store attempt. No ownership
        # operation may follow the failed final attempt at len or -1.
        want=WCCWRCWRRWRCW
        if (( n == 0 )); then
            [[ $status = 0 ]]
            [[ $out = '94.1003.113.1014.10105.20105 11' || ( $strategy = gc && $out = '94.1003.113.1014.10105.20105 111' ) ]]
            want+=RR
        else
            [[ $status = 1 && $out = '94.1003.113.1014..' ]]
            grep -q '^panic: index out of bounds at .*three_word_store.coil:' "$tmp/log"
        fi
        if [[ $mode != wasi1 ]]; then want=${want//W/}; fi
        trace "$want" "$tmp/log" || { cat "$tmp/log" >&2; return 1; }
        # A matching output without carry or replacement evidence must fail.
        for action in 4 3; do
            sed "/^three-resource coil $action$/d" "$tmp/log" >"$tmp/control"
            if trace "$want" "$tmp/control"; then return 1; fi
        done
        args+=(x)
    done
    echo "$strategy $mode passed"
}

for strategy in arena gc; do
    source_args=(--root "$root" --memory "$strategy" --fold-calls off scripts/three_word_store.coil)
    "$coil" compile "${source_args[@]}" -o "$tmp/program.ccoil"
    check native "$coil" run --no-build-cache "$tmp/program.ccoil" --
    check mir "$coil" run --mir "$tmp/program.ccoil" --
    for mode in 0 1; do
        COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
            --runner "$runner" "${source_args[@]}" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        if [[ $mode = 1 ]]; then
            grep -E '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        fi
        check "wasi$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
    done
    # These plain, uncounted instances must not certify resource carries.
    out=$("$coil" --root "$root" --memory "$strategy" --fold-calls off scripts/three_word_fallback.coil 2>"$tmp/log")
    [[ $out = 3 ]]
    if grep -q '^three-resource ' "$tmp/log"; then exit 1; fi
done
