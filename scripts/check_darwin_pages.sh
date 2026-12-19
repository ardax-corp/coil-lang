#!/usr/bin/env bash
# Native macOS gate after COIL_TEST_DARWIN_MEMORY=1 cargo build --release -p coil -p coil-rt.
set -euo pipefail
[[ $(uname -s) == Darwin ]] || { echo "requires macOS" >&2; exit 1; }
coil=${1:-target/release/coil}
root=${2:-}
export COIL_RT_LIB=${COIL_RT_LIB:-$(dirname "$coil")/libcoil.a}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/pages.coil" <<'COIL'
use mem::os::map;
use mem::os::unmap;
use mem::os::release;
use mem::os::page_size;
use mem::raw::load64;
use mem::raw::store64;

fn main() {
    let page = page_size();
    let p = map(3 * page);
    if p == 0 {
        panic "map failed";
    }
    let middle = p + page;
    store64(middle - 8, 11);
    store64(middle + page, 22);
    store64(middle, 33);
    store64(middle + 8, 44);
    store64(middle + page - 8, 55);
    release(middle + 8, page - 16);
    if load64(middle) != 33 || load64(middle + 8) != 0 || load64(middle + page - 8) != 55 {
        panic "partial release changed a neighbor";
    }
    release(middle, page);
    if load64(middle) != 0 || load64(middle + page - 8) != 0 {
        panic "discard left dirty bytes";
    }
    if load64(middle - 8) != 11 || load64(middle + page) != 22 {
        panic "discard changed a neighbor";
    }
    unmap(p, 3 * page);
}
COIL
# Exercise real advice first. Then make the executable supply the
# madvise symbol and require a call with MADV_ZERO (11 on Darwin).
cat >"$tmp/refuse.c" <<'C'
#include <stdatomic.h>
#include <stdlib.h>
#include <sys/mman.h>
static atomic_int attempted;
int madvise(void *p, size_t n, int advice) {
    if (advice == 11) atomic_store(&attempted, 1);
    return -1;
}
__attribute__((destructor)) static void verify(void) {
    if (!attempted) abort();
}
C
"${CC:-cc}" -c "$tmp/refuse.c" -o "$tmp/refuse.o"
for mode in real refused; do
    set --
    if [[ -n $root ]]; then set -- --root "$root"; fi
    if [[ $mode == refused ]]; then set -- "$@" --link-arg "$tmp/refuse.o"; fi
    "$coil" package --no-build-cache --fold-calls off --allow-memory --strip-symbols none \
        "$@" "$tmp/pages.coil" -o "$tmp/$mode"
    nm "$tmp/$mode" >"$tmp/symbols"
    grep ' T _coil_bootstrap_system_release$' "$tmp/symbols"
    grep ' T _coil_darwin_release_pages$' "$tmp/symbols"
    "$tmp/$mode"
done
