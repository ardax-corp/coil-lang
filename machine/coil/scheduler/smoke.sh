#!/usr/bin/env bash
# Local integration control. Pass the strict integration build of coil.
set -euo pipefail
coil=$(realpath "${1:?pass the path to the strict coil executable}")
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export COIL_RT_LIB="$tmp/missing.a"
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$src/context.c" -o context.o
ar rcs libcontext.a context.o
package() {
    local app=$1
    shift
    "$coil" package --runtime-free --no-build-cache --strip-symbols none \
        --root "$src" --allow-exit --allow-write --fold-calls off \
        --link-arg="-Wl,-Map,$tmp/$app.map" "$@" "$src/$app.coil" -o "$app"
    nm "$app" > "$app.symbols"
    readelf -d "$app" > "$app.dynamic"
    grep -q coil_bootstrap_rf_main "$app.symbols"
    if grep -Ei 'libcoil|coil_bootstrap_primitive|rust_begin_unwind|\.rlib\b|coil_rt_|__rust_|rust_eh_personality' "$app."{map,symbols,dynamic}; then
        exit 1
    fi
    timeout 10 env -i "./$app" > "$app.out"
}
package plain
printf plain | cmp - plain.out
if grep -E 'coil_task_entry|coil_exchange_roots|context_(bind|new|free)|swapcontext|makecontext|libcontext\.a' plain.{map,symbols}; then
    exit 1
fi
package smoke --allow-dload context --dload-trusted context --link-static "context=$tmp/libcontext.a"
grep -q swapcontext smoke.symbols
grep -q ' T coil_task_entry$' smoke.symbols
nm -u context.o > context.imports
grep -q ' U coil_task_entry$' context.imports
if grep -q coil_bootstrap_rf_main context.imports; then
    exit 1
fi
printf 'abrAB!' | cmp - smoke.out
echo 'strict scheduler and plain controls passed'
