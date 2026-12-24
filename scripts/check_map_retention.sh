#!/usr/bin/env bash
# Run at the repository root. Limit attribution to the interval from the
# tenth tombstone through the single renumber operation in this fixture.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fixture=tests/memory/map_key_retention.coil
target=${CARGO_TARGET_DIR:-target}
profile=${PROFILE:-dev}
dir=$profile
if [[ $dir = dev ]]; then dir=debug; fi
coil=$target/$dir/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm

check() {
    local engine=$1
    shift
    "$@" 2>"$tmp/log" || { cat "$tmp/log" >&2; return 1; }
    awk -v engine="$engine" '
        /^map-index remove$/ { removed++ }
        /^map-index compact 8$/ { compact++ }
        removed == 10 && !compact {
            if ($0 == "map-lane coil 1") held++
            if ($0 == "map-lane coil 0") plain++
            if ($0 == "map-field coil 1 true true" || $0 == "map-inline coil 1") keys++
            if ($0 == "map-field coil 2 true true" || $0 == "map-inline coil 2") vals++
            if ($1 == "map-inline") inlined++
            if ($2 == "host" || ($1 == "map-field" && $2 == "generic")) host++
        }
        END {
            printf "%s removes=%d compact=%d held=%d plain=%d keys=%d vals=%d inline=%d host=%d\n",
                engine, removed, compact, held, plain, keys, vals, inlined, host
            if (removed != 10 || compact != 1 || held != 4 || plain != 4 ||
                keys != 1 || vals != 1 || host || (engine == "wasi-1" && inlined != 2)) exit 1
        }
    ' "$tmp/log" || { cat "$tmp/log" >&2; return 1; }
}

cargo build --profile "$profile" -p coil --features machine/map-route-check
"$coil" compile --root "$root" --include-tests "$fixture" -o "$tmp/test.ccoil"
check native "$coil" run "$tmp/test.ccoil"
check mir "$coil" run --mir "$tmp/test.ccoil"
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/map-route-check
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
        --runner "$runner" --root "$root" --include-tests "$fixture" -o "$tmp/test.wasm"
    check "wasi-$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
done
