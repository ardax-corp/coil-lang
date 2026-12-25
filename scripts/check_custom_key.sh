#!/usr/bin/env bash
# Invoke from the repository root. The fixture makes exactly two key appends and two replacements.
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

check_trace() {
    awk -v engine="$1" -v require_inline="$2" -v boxed="$boxed" '
        /^tagged-value box-push$/ { order = order "B" }
        /^tagged-value box-store$/ { order = order "S" }
        /^word-push rust / { rust++ }
        /^word-push coil (inline|helper) [01]$/ {
            order = order "K"
            if ($3 == "inline") fast++
            else helper++
            if ($4 == 1) acquire++
            else moved++
        }
        END {
            printf "%s order=%s inline=%d helper=%d acquire=%d moved=%d rust=%d\n",
                engine, order, fast, helper, acquire, moved, rust
            if (order != (boxed ? "KBKBSS" : "KK")) exit 1
            if (fast + helper != 2 || rust || (require_inline && (fast != 2 || moved != 2)) || (helper && acquire != helper)) exit 1
        }
    ' "$3"
}

check() {
    local engine=$1 require_inline=$2 output
    shift 2
    output=$("$@" 2>"$tmp/log") || { cat "$tmp/log" >&2; return 1; }
    [[ $output = "15 1112 1 5 19" ]]
    check_trace "$engine" "$require_inline" "$tmp/log"
    local inline=0
    if [[ $engine = native ]]; then inline=1; fi
    awk -v inline="$inline" -v expected="$output" -f scripts/check_format_push.awk "$tmp/log"
    if [[ $engine = mir ]]; then
        # Preserve the output and all key events, lose one byte decision.
        awk '/^generic-push / && !seen++ { next } { print }' "$tmp/log" >"$tmp/missing"
        if awk -v expected="$output" -f scripts/check_format_push.awk "$tmp/missing"; then exit 1; fi
    fi
}

# A successful checksum alone must never be accepted as route evidence.
boxed=0
printf '%s\n' 'word-push rust append' 'word-push coil helper 1' >"$tmp/control"
if check_trace control 0 "$tmp/control" >/dev/null; then exit 1; fi
cargo build --profile "$profile" -p coil --features machine/push-route-check
cargo build --release --target wasm32-wasip1 -p coil-embed --features machine/push-route-check
for fixture in scripts/custom_key_route.coil scripts/custom_key_boxed_value.coil; do
    "$coil" compile --root "$root" --fold-calls off "$fixture" -o "$tmp/test.ccoil"
    check native "$([[ $profile = release ]] && echo 1 || echo 0)" "$coil" run "$tmp/test.ccoil"
    check mir 0 "$coil" run --mir "$tmp/test.ccoil"
    for mode in 0 1; do
        COIL_WASM_CODEGEN=$mode COIL_WASM_REFUSALS=1 "$coil" package --target wasm32-wasip1 \
            --runner "$runner" --root "$root" --fold-calls off "$fixture" -o "$tmp/test.wasm" 2>"$tmp/build" || { cat "$tmp/build" >&2; exit 1; }
        cat "$tmp/build" >&2
        if [[ $mode = 1 ]]; then
            grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter' "$tmp/build"
        fi
        check "wasi-$mode" "$mode" node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs "$tmp/test.wasm"
    done
    boxed=1
done
