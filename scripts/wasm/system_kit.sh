#!/usr/bin/env bash
# The link kit for C on wasm32-wasip1 (docs/internals/wasm.md, "Linking C") from the packages of
# a Linux distribution instead of a release of coil: wasi-libc and clang's functions of the
# compiler. On Ubuntu: apt-get install clang lld wasi-libc libclang-rt-dev-wasm32
#
#   scripts/wasm/system_kit.sh DIR     # then set COIL_TARGETS_DIR=DIR
set -euo pipefail
out=${1:?"usage: $0 DIR"}/wasm32-wasip1
libc=${WASI_LIBC:-/usr/lib/wasm32-wasi/libc.a}
# They are the same in each version of LLVM, which need not be that of `clang`.
builtins=${WASI_BUILTINS:-$(ls /usr/lib/llvm-*/lib/clang/*/lib/wasi/libclang_rt.builtins-wasm32.a | tail -n 1)}
mkdir -p "$out"
cp "$libc" "$out/libc.a"
cp "$builtins" "$out/libcompiler_builtins.a"
