#!/usr/bin/env bash
# Linux x86-64 GNU. As in check_host_bytes.sh, use a matching CLI and runtime.
set -euo pipefail
coil=${1:-target/release/coil}
root=${2:-.deps/coil-stdlib/src}
export COIL_RT_LIB=${COIL_RT_LIB:-$(dirname "$coil")/libcoil.a}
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
cc -c "$tmp/count.c" -o "$tmp/count.o"
"$coil" package --no-build-cache --root "$root" --fold-calls off --strip-symbols none \
    --link-arg "$tmp/count.o" \
    --link-arg -Wl,--wrap=coil_bootstrap_system_map,--wrap=coil_bootstrap_system_buffer_class \
    "$tmp/buffers.coil" -o "$tmp/buffers"
answer=$("$tmp/buffers")
[[ $answer == "a long string with its own backing 39999" ]]
for pair in map:mmap map:memset unmap:munmap protect:mprotect release:madvise release:memset; do
    objdump -d --disassemble="coil_bootstrap_system_${pair%:*}" "$tmp/buffers" >"$tmp/code"
    grep -F "<${pair#*:}@GLIBC_" "$tmp/code"
done

# Interpose only the probe's unusual page count. Run a second process
# with a host mapping provider, which must receive the exact length and
# keep its memory out of madvise and mprotect.
cat >"$tmp/pages.coil" <<'COIL'
use mem::os::{map, unmap, release, protect, page_size};
use mem::raw::{load64, store64};

extern fn probe_pages() -> int {
    let len = 19 * page_size();
    let p = map(len);
    if p == 0 {
        return -1;
    }
    store64(p, 42);
    store64(p + len - 8, 99);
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
"$coil" package --no-build-cache --root "$root" --allow-memory --emit lib \
    "$tmp/pages.coil" -o "$tmp/libpages.a"
cat >"$tmp/pages.c" <<'C'
#include "pages.h"
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
enum { length = 19 * 4096 };
static int refused, mapped, freed;
static void *live;
extern int __real_madvise(void *, size_t, int);
int __wrap_madvise(void *p, size_t n, int advice) {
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
    int hosted = argc > 1;
    if (hosted && !coil_set_chunk_allocator(allocate, dispose, NULL)) return 1;
    coil_runtime *rt = coil_runtime_new();
    if (!rt || probe_pages() != !hosted) return 2;
    if (coil_set_chunk_allocator(allocate, dispose, NULL)) return 3;
    coil_runtime_free(rt);
    return !(refused == !hosted && mapped == hosted && freed == hosted && !live);
}
C
cc "$tmp/pages.c" "$tmp/libpages.a" -o "$tmp/probe" \
    -Wl,--wrap=madvise -ldl -lgcc_s -lutil -lrt -lpthread -lm -lc
"$tmp/probe"
"$tmp/probe" hosted
