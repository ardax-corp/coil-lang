#!/usr/bin/env bash
# The link kit for C on wasm32-wasip1 (docs/internals/wasm.md, "Linking C") from the packages of
# a Linux distribution instead of a release of coil: wasi-libc and clang's functions of the
# compiler. On Ubuntu: apt-get install clang lld wasi-libc libclang-rt-18-dev-wasm32
#
#   scripts/wasm/system_kit.sh DIR     # then set COIL_TARGETS_DIR=DIR
set -euo pipefail
out=${1:?"usage: $0 DIR"}/wasm32-wasip1
libc=${WASI_LIBC:-/usr/lib/wasm32-wasi/libc.a}
builtins=${WASI_BUILTINS:-$("${CC:-clang}" -print-resource-dir)/lib/wasi/libclang_rt.builtins-wasm32.a}
mkdir -p "$out"
cp "$libc" "$out/libc.a"
cp "$builtins" "$out/libcompiler_builtins.a"
