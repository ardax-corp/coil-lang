#!/usr/bin/env bash
# Invoke from the repository root. The fixture makes exactly four puts.
set -euo pipefail
# Keep `$words` call twins in wasm packages, as this check expects.
export COIL_WASM_WIDE_TWINS=1
root=${1:-.deps/coil-stdlib/src}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
target=${CARGO_TARGET_DIR:-target}
profile=${PROFILE:-dev}
dir=$profile
if [[ $dir = dev ]]; then dir=debug; fi
coil=$target/$dir/coil
runner=$target/wasm32-wasip1/release/coil-embed.wasm
fixture=scripts/map_put_route.coil

check_trace() {
    awk -v engine="$1" -v require_inline="$2" '
        /^put rust / { rust++ }
        /^put reuse$/ { sequence = sequence "T" }
        /^put coil (inline|helper) [0-7]$/ {
            sequence = sequence $4
            if ($3 == "inline") fast++
            else helper++
        }
        END {
            printf "%s sequence=%s inline=%d helper=%d rust=%d\n", engine, sequence, fast, helper, rust
            # 3 takes key and value, 6 takes and retires value, T reuses a cell.
            if (sequence != "36T33" || rust || (require_inline && fast != 4)) exit 1
        }
    ' "$3"
}

check() {
    local engine=$1 require_inline=$2 output
    shift 2
    output=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $output = 57 ]]
    check_trace "$engine" "$require_inline" "$tmp/log"
}

# A successful checksum alone must never be accepted as route evidence.
printf '%s\n' 'put rust append' 'put coil helper 6' 'put reuse' 'put coil helper 3' 'put coil helper 3' >"$tmp/control"
if check_trace control 0 "$tmp/control" >/dev/null; then exit 1; fi
cargo build --profile "$profile" -p coil --features machine/map-put-route-check
"$coil" compile --root "$root" --fold-calls off "$fixture" -o "$tmp/test.ccoil"
check native "$([[ $profile = release ]] && echo 1 || echo 0)" "$coil" run "$tmp/test.ccoil"
check mir 0 "$coil" run --mir "$tmp/test.ccoil"
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/map-put-route-check
for mode in 0 1; do
    COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
        --runner "$runner" --root "$root" --fold-calls off "$fixture" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
    cat "$tmp/build" >&2
    if [[ $mode = 1 ]]; then
        grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter' "$tmp/build"
    fi
    check "wasi-$mode" "$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
done
