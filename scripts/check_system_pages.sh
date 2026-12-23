#!/usr/bin/env bash
# Linux x86-64 or AArch64, GNU or musl. Use matching CLI and runtime.
# For a cross musl kit set MUSL_TARGET, CC, AR and (if needed) RUNNER.
# For GNU run the target CLI, using a wrapper under emulation.
set -euo pipefail
coil=${1:-target/release/coil}
root=${2:-.deps/coil-stdlib/src}
export COIL_RT_LIB=${COIL_RT_LIB:-$(dirname "$coil")/libcoil.a}
cc=${CC:-cc}
runner=()
if [[ -n ${RUNNER:-} ]]; then runner=("$RUNNER"); fi
target=()
wrap=-Wl,--wrap=
if [[ -n ${MUSL_TARGET:-} ]]; then
    target=(--target "$MUSL_TARGET")
    wrap=--wrap= # The kit passes these arguments directly to lld.
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# No memory or libc grant. Exercise normal strings, map and vector backing.
cat >"$tmp/buffers.coil" <<'COIL'
use collections::map::HashMap;
use gc::collect;
use io::sync::println;
use string::format;

fn main() {
    let v: Vec<string> = Vec::new();
    let m = HashMap::new();
    let i = 0;
    while i < 40000 {
        let s = format("a long string with its own backing %i", i);
        v.push(s);
        m.insert(i, s);
        i += 1;
    }
    collect();
    i = 0;
    while i < v.len() {
        if m.get_or(i, "") != v[i] {
            panic "lost string backing";
        }
        i += 1;
    }
    let _ = println(v[39999]);
}
COIL
# All bootstrap entries share an object. Symbol presence alone cannot
# prove that a real program reached page and buffer code. Count calls
# from the linked runtime without replacing either implementation.
cat >"$tmp/count.c" <<'C'
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
typedef uintptr_t word;
static atomic_int mapped, pooled, dedicated;
extern word __real_coil_bootstrap_system_map(word, word, word);
extern word __real_coil_bootstrap_system_buffer_class(word, word);
word __wrap_coil_bootstrap_system_map(word n, word recycled, word clean) {
    if (!recycled) atomic_store(&mapped, 1);
    return __real_coil_bootstrap_system_map(n, recycled, clean);
}
word __wrap_coil_bootstrap_system_buffer_class(word n, word hosted) {
    word result = __real_coil_bootstrap_system_buffer_class(n, hosted);
    if (!result) atomic_store(&dedicated, 1);
    else if (result != (word)-1) atomic_store(&pooled, 1);
    return result;
}
__attribute__((destructor)) static void verify(void) {
    if (!mapped || !pooled || !dedicated) abort();
}
C
"$cc" -c "$tmp/count.c" -o "$tmp/count.o"
"$coil" package --runtime rust "${target[@]}" --no-build-cache --root "$root" --fold-calls off --strip-symbols none \
    --link-arg "$tmp/count.o" \
    --link-arg="${wrap}coil_bootstrap_system_map" --link-arg="${wrap}coil_bootstrap_system_buffer_class" \
    "$tmp/buffers.coil" -o "$tmp/buffers"
answer=$("${runner[@]}" "$tmp/buffers")
[[ $answer == "a long string with its own backing 39999" ]]
# GNU x86-64 disassembly names the imports. Static musl and AArch64
# GOT calls need the execution probes instead.
if [[ -z ${MUSL_TARGET:-} && $(uname -m) == x86_64 && -z ${RUNNER:-} ]] && getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
    for pair in page_size:getpagesize map:mmap map:memset unmap:munmap protect:mprotect release:madvise release:memset; do
        objdump -d --disassemble="coil_bootstrap_system_${pair%:*}" "$tmp/buffers" >"$tmp/code"
        grep -F "<${pair#*:}@GLIBC_" "$tmp/code"
    done
fi

# Interpose only the probe's unusual page count. Run a second process
# with a host mapping provider, which must receive the exact length and
# keep its memory out of madvise and mprotect.
cat >"$tmp/pages.coil" <<'COIL'
use mem::os::{map, unmap, release, protect, page_size};
use mem::host::{alloc, resize, free};
use mem::raw::{load64, store64};

extern fn probe_bytes() -> int {
    let p = alloc(17);
    if p == 0 || (p & 7) != 0 {
        return -1;
    }
    store64(p, 42);
    if resize(p, 17, 0) != 0 || load64(p) != 42 {
        return -2;
    }
    // The test allocator refuses this particular growth.
    if resize(p, 17, 91897) != 0 || load64(p) != 42 {
        return -4;
    }
    let q = resize(p, 17, 41);
    if q == 0 || (q & 7) != 0 {
        return -3;
    }
    let result = load64(q);
    free(q, 41);
    return result;
}

extern fn probe_pages() -> int {
    let len = 19 * page_size();
    let p = map(len);
    if p == 0 {
        return -1;
    }
    store64(p, 42);
    store64(p + len - 8, 99);
    release(p, len - 8);
    if load64(p) != 0 || load64(p + len - 8) != 99 {
        return -3;
    }
    store64(p, 42);
    release(p, len);
    let ok = load64(p) == 0 && load64(p + len - 8) == 0;
    let writable = protect(p, len, 2);
    unmap(p, len);
    if !ok {
        return -2;
    }
    if writable {
        return 1;
    }
    return 0;
}
COIL
"$coil" package --runtime rust "${target[@]}" --no-build-cache --root "$root" --allow-memory --emit lib \
    "$tmp/pages.coil" -o "$tmp/libpages.a"
cat >"$tmp/pages.c" <<'C'
#include "pages.h"
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
static size_t length;
static int allocated, resized, released, failed;
static void *block;
extern void *__real_realloc(void *, size_t);
void *__wrap_realloc(void *p, size_t n) {
    if (n == 91897 && p && p == block) {
        failed++;
        return NULL;
    }
    return __real_realloc(p, n);
}
extern uintptr_t __real_coil_bootstrap_system_alloc(uintptr_t);
extern uintptr_t __real_coil_bootstrap_system_resize(uintptr_t, uintptr_t, uintptr_t);
extern uintptr_t __real_coil_bootstrap_system_free(uintptr_t, uintptr_t);
uintptr_t __wrap_coil_bootstrap_system_alloc(uintptr_t n) {
    uintptr_t addr = __real_coil_bootstrap_system_alloc(n);
    if (n == 17) { allocated++; block = (void *)addr; }
    return addr;
}
uintptr_t __wrap_coil_bootstrap_system_resize(uintptr_t p, uintptr_t old, uintptr_t n) {
    if (old == 17 && n == 41) { resized++; block = NULL; }
    return __real_coil_bootstrap_system_resize(p, old, n);
}
uintptr_t __wrap_coil_bootstrap_system_free(uintptr_t p, uintptr_t n) {
    if (n == 41) released++;
    return __real_coil_bootstrap_system_free(p, n);
}
static int refused, mapped, freed;
static void *live, *simulated;
extern uintptr_t coil_bootstrap_system_release(void *, size_t, size_t);
extern uintptr_t coil_bootstrap_system_protect(void *, size_t, size_t, size_t);
// Check larger target masks even on a 4 KiB test kernel. A 4 KiB
// prefix must be cleared locally and its end cannot start a page.
static void check_mask(size_t page) {
    if (posix_memalign(&simulated, page, page)) abort();
    unsigned char *p = memset(simulated, 7, page);
    coil_bootstrap_system_release(p, 4096, page - 1);
    if (p[0] || p[4095] || p[4096] != 7) abort();
    if (coil_bootstrap_system_protect(p + 4096, 4096, 2, page - 1)) abort();
    free(simulated);
    simulated = NULL;
}
extern int __real_madvise(void *, size_t, int);
int __wrap_madvise(void *p, size_t n, int advice) {
    if (p && p == simulated) abort();
    if (n == length && advice == MADV_DONTNEED) {
        refused++;
        return -1;
    }
    return __real_madvise(p, n, advice);
}
static void *allocate(size_t n, void *user) {
    void *p;
    if (posix_memalign(&p, 4096, n)) return NULL;
    if (n == length) { live = p; mapped++; }
    return memset(p, 0, n);
}
static void dispose(void *p, size_t n, void *user) {
    if (p == live) {
        if (n != length) abort();
        freed++;
        live = NULL;
    }
    free(p);
}
int main(int argc, char **argv) {
    length = 19 * sysconf(_SC_PAGESIZE);
    int hosted = argc > 1;
    if (!hosted) { check_mask(16384); check_mask(65536); }
    if (hosted && !coil_set_chunk_allocator(allocate, dispose, NULL)) return 1;
    coil_runtime *rt = coil_runtime_new();
    if (!rt || probe_pages() != !hosted) return 2;
    if (coil_set_chunk_allocator(allocate, dispose, NULL)) return 3;
    if (probe_bytes() != 42 || !allocated || !resized || !released || failed != 1) return 4;
    coil_runtime_free(rt);
    return !(refused == !hosted && mapped == hosted && freed == hosted && !live);
}
C
"$cc" "$tmp/pages.c" "$tmp/libpages.a" -o "$tmp/probe" \
    -Wl,--wrap=coil_bootstrap_system_alloc,--wrap=coil_bootstrap_system_resize,--wrap=coil_bootstrap_system_free \
    -Wl,--wrap=madvise,--wrap=realloc -ldl -lutil -lrt -lpthread -lm -lc
"${runner[@]}" "$tmp/probe"
"${runner[@]}" "$tmp/probe" hosted
