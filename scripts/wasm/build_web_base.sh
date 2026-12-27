#!/usr/bin/env bash
# Build what `coil package --target wasm32-unknown-emscripten` adds a program
# to (scripts/wasm/web_base.c; docs/internals/wasm.md, "Emscripten"). emcc
# must be on PATH.
#
#   scripts/wasm/build_web_base.sh [OUT_DIR]
#
# Writes to OUT_DIR (default target/wasm32-unknown-emscripten/web):
#
#     coil-web.wasm      the module and the script that loads it, for a
#     coil-web.js        program that calls no C
#     coil-web.o         the same as an object, which emcc links with the C
#     coil-web-flags.txt libraries of a program that does, and its flags
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
out=${1:-$root/target/wasm32-unknown-emscripten/web}
mkdir -p "$out"

# The module's export names stay as they are, memory grows as the program
# asks, and the stack is WASI's: 1 MiB (Emscripten's 64 KiB is too little)
# at the bottom of memory, where running off its end traps. The program goes
# past the initial memory, so that has no room for the heap.
flags=(
  -O2
  -sSTACK_SIZE=1048576
  -Wl,--stack-first
  -sDECLARE_ASM_MODULE_EXPORTS=0
  -sALLOW_MEMORY_GROWTH=1
  -sINITIAL_HEAP=65536
  -Wl,--export-table
)
for name in __stack_pointer __wasm_call_ctors malloc realloc free; do
  flags+=("-Wl,--export=$name")
done
printf '%s\n' "${flags[@]}" > "$out/coil-web-flags.txt"
emcc -O2 -Wall -c "$root/scripts/wasm/web_base.c" -o "$out/coil-web.o"
emcc "${flags[@]}" "$out/coil-web.o" -o "$out/coil-web.js"
ls -l "$out"
