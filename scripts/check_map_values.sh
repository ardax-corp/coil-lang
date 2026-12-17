#!/usr/bin/env bash
# Standalone route checks. Every append pair is key then value. On a hit,
# only the value changes. Require actual cache hits and fully compiled Wasm.
set -euo pipefail
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
coil=$target/release/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
export XDG_CACHE_HOME=$tmp/cache

trace() {
    awk -v want="$1" '
        /^(index-owner|word-push|tagged-value) / {
            if ($2 == "rust") bad++
            if ($1 == "tagged-value") order = order ($2 == "box-push" ? "B" : "S")
            else if ($2 == "coil") order = order ($1 == "word-push" ? "P" : "V") substr($3,1,1) $4
            else bad++
        }
        END {
            printf "events=%s forbidden=%d\n",order,bad
            if (bad || order != want) exit 1
        }
    ' "$2"
}

check() {
    local engine=$1 want=$2 out
    shift 2
    out=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $out = "$expected" ]]
    case $engine in
        native|cached)
            grep -Eq '^native: [1-9][0-9]* compiled, .* 0 refused$' "$tmp/log"
            if [[ $engine = cached ]]; then grep -qx 'native: code from the cache' "$tmp/log"; fi ;;
    esac
    printf '%s %s ' "$shape" "$engine"
    trace "$want" "$tmp/log" || { cat "$tmp/log" >&2; return 1; }
}

cargo build --release -p coil --features machine/push-route-check
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/push-route-check
for shape in alias both direct; do
    fixture=scripts/map_$shape.coil
    if [[ $shape = alias ]]; then
        expected="31 11112 1 5 19"
        fast=Pi0BVc1Pi0BVc1SVc3SVc3SVc3
        helper=Ph1BVc1Ph1BVc1SVc3SVc3SVc3
    elif [[ $shape = both ]]; then
        expected="31 11112 1 5 38"
        fast=Pi0Pi0Pi0Pi0Vi2Vi2Vi2
        helper=Ph1Ph1Ph1Ph1Vl0Vl3Vl3
    else
        # Same value-vector actions without the map insert owning twin.
        expected=38
        fast=Pi0Pi0Vi2Vi2Vi2
        helper=Ph1Ph1Vl0Vl3Vl3
    fi
    "$coil" compile --root "$root" --fold-calls off "$fixture" -o "$tmp/test.ccoil"
    check native "$fast" env COIL_NATIVE_STATS=why "$coil" run "$tmp/test.ccoil"
    check cached "$fast" env COIL_NATIVE_STATS=why "$coil" run "$tmp/test.ccoil"
    check mir "$helper" "$coil" run --mir "$tmp/test.ccoil"
    # Keep the actual checksum and perturb just the decision evidence.
    sed 's/index-owner coil/index-owner rust/' "$tmp/log" >"$tmp/control"
    if trace "$helper" "$tmp/control" >/dev/null; then exit 1; fi
    for mode in 0 1; do
        COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
            --runner "$runner" --root "$root" --fold-calls off "$fixture" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        cat "$tmp/build" >&2
        want=$helper
        if [[ $mode = 1 ]]; then
            if [[ $shape = both ]] && grep -Fq 'HashMap::insert$inst$Key_Entry$own` runs on the interpreter: no entry id' "$tmp/build"; then
                grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 2 run on the interpreter' "$tmp/build"
                echo "SKIP compiled boxed-map insert (owning twin lacks an entry id)" >&2
                continue
            fi
            grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter' "$tmp/build"
            want=$fast
        fi
        check "wasi-$mode" "$want" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
    done
done
