// Test-only linker wrappers. Fail the first captured child's stack map,
// after its descriptor and argument buffer have both been allocated.
#define _GNU_SOURCE
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>

extern int64_t __real_context_new(int64_t, int64_t);
extern void *__real_calloc(size_t, size_t);
extern void __real_free(void *);
extern void *__real_mmap(void *, size_t, int, int, int, off_t);

static int creating, inject, failed, allocations, releases;
static void *live[64];

int64_t __wrap_context_new(int64_t parent, int64_t count) {
    creating = 1;
#if defined(TRACK_SHARED_FAIL)
    // Fail the first child stack after its packet; shared rows have no parent.
    inject = parent != 0 && count > 0 && !failed;
#elif !defined(TRACK_OUTCOME) && !defined(TRACK_FAILURE) && !defined(TRACK_STREAM) && !defined(TRACK_SHARED) && !defined(TRACK_SHARED_CANCEL)
    inject = count > 0 && !failed;
#endif
    int64_t ctx = __real_context_new(parent, count);
    if (inject && (ctx || !failed || releases != 2)) abort();
    creating = inject = 0;
    return ctx;
}

#ifdef TRACK_OUTCOME
extern int64_t __real_context_replace(int64_t, int64_t);
static int replacements;

int64_t __wrap_context_replace(int64_t node, int64_t count) {
    creating = 1;
    int64_t ok = __real_context_replace(node, count);
    creating = 0;
    replacements++;
    return ok;
}
#endif

void *__wrap_calloc(size_t count, size_t size) {
    void *p = __real_calloc(count, size);
    if (creating && p) {
        if (allocations >= 64) abort();
        live[allocations++] = p;
    }
    return p;
}

void __wrap_free(void *p) {
    if (p) {
        for (int i = 0; i < allocations; i++) {
            if (live[i] == p) {
                live[i] = NULL;
                releases++;
                break;
            }
        }
    }
    __real_free(p);
}

void *__wrap_mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    if (inject) {
        failed++;
        return MAP_FAILED;
    }
    return __real_mmap(addr, len, prot, flags, fd, off);
}

__attribute__((destructor)) static void check(void) {
#ifdef TRACK_SHARED_CANCEL
    // Driver and root, one shared row, a region and two children with
    // capture packets; the cancelled child never dispatched.
    if (failed || allocations != 9 || releases != allocations) abort();
#elif defined(TRACK_SHARED_FAIL)
    // The failed child's descriptor and packet are released before the
    // fatal launch exit; it acquired no record ownership and never ran.
    if (failed != 1 || releases != 2) abort();
#elif defined(TRACK_SHARED)
    // Driver and root, one shared row and payload, two channels and
    // rings, two regions and four children with capture packets.
    if (failed || allocations != 18 || releases != allocations) abort();
#elif defined(TRACK_STREAM)
    if (failed || !allocations || releases != allocations) abort();
#elif defined(TRACK_FAILURE)
    // Driver, root, two regions, a channel, three children and one panic.
    if (failed || allocations != 14 || releases != allocations) abort();
#elif defined(TRACK_OUTCOME)
    // Driver, root, region, two children with packets and one unjoined error.
    if (replacements != 1 || allocations != 8 || releases != allocations) abort();
#else
    // Driver, parent, five captured children and one failed attempt.
    if (failed != 1 || allocations != 14 || releases != allocations) abort();
#endif
}
