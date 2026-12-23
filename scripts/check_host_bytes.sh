#!/usr/bin/env bash
# Run from the repository root on Linux x86-64 GNU. Build coil and coil-rt together, then pass the CLI
# and stdlib root. COIL_RT_LIB may point to the matching libcoil.a.
set -euo pipefail
coil=${1:-target/release/coil}
root=${2:-.deps/coil-stdlib/src}
export COIL_RT_LIB=${COIL_RT_LIB:-$(dirname "$coil")/libcoil.a}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Verify the public source and standalone executable paths without a
# libc grant. The embedded test below additionally forces realloc failure.
example=examples/host_allocator.coil
if "$coil" --no-build-cache --root "$root" "$example" >"$tmp/denied" 2>&1; then
    echo "expected a missing memory grant" >&2
    exit 1
fi
grep -q E0414 "$tmp/denied"
if "$coil" --no-build-cache --root "$root" --allow-memory \
    tests/host/compile_fail/extern_libc_denied.coil >"$tmp/libc" 2>&1; then
    echo "memory access must not grant user libc imports" >&2
    exit 1
fi
grep -q E0410 "$tmp/libc"
for engine in native mir; do
    flags=()
    if [[ $engine == mir ]]; then flags+=(--mir); fi
    answer=$("$coil" --no-build-cache --root "$root" --allow-memory "${flags[@]}" "$example")
    [[ $answer == 42 ]]
done
"$coil" package --runtime rust --no-build-cache --root "$root" --allow-memory --strip-symbols none "$example" -o "$tmp/example"
answer=$("$tmp/example")
[[ $answer == 42 ]]
for entry in alloc:malloc resize:realloc free:free; do
    objdump -d --disassemble="coil_bootstrap_system_${entry%:*}" "$tmp/example" >"$tmp/code"
    grep -F "<${entry#*:}@GLIBC_" "$tmp/code"
done

cat >"$tmp/system.coil" <<'COIL'
use mem::host::{alloc, resize, free};
use mem::raw::{store64, load64};

#[no_alloc]
fn probe() -> int {
    let p = alloc(91897);
    if p == 0 {
        return -1;
    }
    store64(p, 42);
    if resize(p, 91897, 12345) != 0 {
        return -2;
    }
    let q = resize(p, 91897, 32);
    if q == 0 {
        free(p, 91897);
        return -3;
    }
    let answer = load64(q);
    free(q, 32);
    return answer;
}

extern fn check_host() -> int {
    return probe();
}

COIL
"$coil" package --runtime rust --no-build-cache --root "$root" --allow-memory --emit lib "$tmp/system.coil" -o "$tmp/libsysprobe.a"

# Fail one real realloc, then check the original bytes through a successful
# resize. Limit the observation to the probe's particular allocation.
cat >"$tmp/system.c" <<'C'
#include "sysprobe.h"
#include <stdlib.h>
static void *live;
static int allocated, refused, resized, released;
extern void *__real_malloc(size_t);
extern void *__real_realloc(void *, size_t);
extern void __real_free(void *);
void *__wrap_malloc(size_t n) {
    void *p = __real_malloc(n);
    if (n == 91897) { allocated++; live = p; }
    return p;
}
void *__wrap_realloc(void *p, size_t n) {
    if (live && p == live) {
        if (n == 12345) { refused++; return NULL; }
        if (n != 32) abort();
        resized++;
        live = __real_realloc(p, n);
        return live;
    }
    return __real_realloc(p, n);
}
void __wrap_free(void *p) {
    if (live && p == live) { released++; live = NULL; }
    __real_free(p);
}
int main(void) {
    coil_runtime *rt = coil_runtime_new();
    if (!rt || check_host() != 42) return 1;
    coil_runtime_free(rt);
    return !(allocated == 1 && refused == 1 && resized == 1 && released == 1 && !live);
}
C
cc "$tmp/system.c" "$tmp/libsysprobe.a" -o "$tmp/system" \
    -Wl,--wrap=malloc,--wrap=realloc,--wrap=free -ldl -lgcc_s -lutil -lrt -lpthread -lm -lc
"$tmp/system"

# A Rust system allocator could also satisfy the behavioral test. Require
# the target imports to originate in the three linked Coil functions.
for entry in alloc:malloc resize:realloc free:free; do
    objdump -d --disassemble="coil_bootstrap_system_${entry%:*}" "$tmp/system" >"$tmp/code"
    grep -F "<__wrap_${entry#*:}>" "$tmp/code"
done
