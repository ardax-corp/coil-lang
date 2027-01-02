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
#     coil-web.a         the same with what it needs of Emscripten's libraries,
#     coil-web-link.txt  which LLVM's linker alone links with a program, and the
#                        linker's flags (`coil` written in Coil)
#     coil-web-threads*  the six again, with threads
#     page.html          the page that runs a program
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
out=${1:-$root/target/wasm32-unknown-emscripten/web}
mkdir -p "$out"

# The module's export names stay as they are, memory grows as the program
# asks, and the stack is WASI's: 1 MiB (Emscripten's 64 KiB is too little)
# at the bottom of memory, where running off its end traps.
flags=(
  -O2
  -sSTACK_SIZE=1048576
  -Wl,--stack-first
  -sDECLARE_ASM_MODULE_EXPORTS=0
  -sALLOW_MEMORY_GROWTH=1
  -Wl,--export-table
)
for name in __stack_pointer __wasm_call_ctors malloc realloc free; do
  flags+=("-Wl,--export=$name")
done
build() { # NAME FLAGS...
  local name=$1
  shift
  printf '%s\n' "${flags[@]}" "$@" > "$out/$name-flags.txt"
  local pthread=()
  [[ " $* " == *" -pthread "* ]] && pthread=(-pthread)
  emcc -O2 -Wall "${pthread[@]}" -c "$root/scripts/wasm/web_base.c" -o "$out/$name.o"
  # The linker tells which members of the libraries it takes.
  emcc "${flags[@]}" "$@" "$out/$name.o" -Wl,--trace -v -o "$out/$name.js" > "$out/$name.log" 2>&1 || { cat "$out/$name.log"; return 1; }
  python3 "$root/scripts/wasm/web_archive.py" "$out" "$name" < "$out/$name.log"
  rm "$out/$name.log"
}
cp "$root/scripts/wasm/page.html" "$out/"
# The program goes past the initial memory, so that has no room for the heap.
build coil-web -sINITIAL_HEAP=65536
# Threads (`coil package --threads`): web workers on a shared memory, a pool
# of them made before `main`, since one made later starts only when the
# page's thread returns to the browser.
build coil-web-threads -pthread -sPTHREAD_POOL_SIZE=8 -Wno-pthreads-mem-growth
ls -l "$out"
