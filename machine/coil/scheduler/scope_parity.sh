#!/usr/bin/env bash
# Opt-in Linux integration. Pass a directory with the patched CLI and matching libcoil.a.
set -euo pipefail
bin=$(realpath "${1:?pass the strict compiler directory}")
shift
src=$(cd "$(dirname "$0")" && pwd)
cd "$src/../../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cargo build --locked -p parser
debug="${CARGO_TARGET_DIR:-target}/debug"
# Support Cargo's traditional deps and the split build directory layout.
paths=()
for d in "$debug/deps" "$debug"/build/*/*/out; do
    if [[ -d "$d" ]]; then paths+=("-Ldependency=$d"); fi
done
compile=(rustc --edition=2024 --extern "parser=$debug/libparser.rlib" "${paths[@]}" "$src/lower.rs")
"${compile[@]}" --test -o "$tmp/check"
"$tmp/check"
"${compile[@]}" -o "$tmp/lower"
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/context.c" -o "$tmp/context.o"
ar rcs "$tmp/libcontext.a" "$tmp/context.o"
export COIL_RT_LIB="$bin/libcoil.a"
python3 scripts/scheduler_parity.py --bin "$bin" --scope-lower "$tmp/lower" \
    --context-lib "$tmp/libcontext.a" --flag=--allow-write --flag=--allow-exit "$@"
