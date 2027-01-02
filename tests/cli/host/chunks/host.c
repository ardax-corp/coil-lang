#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "app.h"
static int user, taken, given;
static size_t held;
// Each mapping goes to another place, with a gap after the one before.
static void *map(size_t n, void *u) {
    if (u != &user) abort();
    char *all = malloc(2 * n + 8192 + 4096 * (size_t)(taken % 13));
    char *at = (char *)(((size_t)all + 8191 + 4096 * (size_t)(taken % 13)) / 4096 * 4096);
    memset(at, 0, n);
    ((void **)at)[-1] = all;
    __atomic_add_fetch(&taken, 1, __ATOMIC_SEQ_CST);
    __atomic_add_fetch(&held, n, __ATOMIC_SEQ_CST);
    return at;
}
static void unmap(void *at, size_t n, void *u) {
    if (u != &user) abort();
    __atomic_add_fetch(&given, 1, __ATOMIC_SEQ_CST);
    __atomic_sub_fetch(&held, n, __ATOMIC_SEQ_CST);
    free(((void **)at)[-1]);
}
int main(void) {
    if (!coil_set_chunk_allocator(map, unmap, &user)) return 2;
    if (coil_set_chunk_allocator(map, unmap, &user)) return 3;
    for (int round = 0; round < 2; round++) {
        coil_runtime *rt = coil_runtime_new();
        if (!rt) return 4;
        printf("%lld %lld", (long long)fill(40000), (long long)rings(20000));
        int had = taken, gave = given;
        if (pages() != 0 || taken != had + 1 || given != gave + 1) return 5;
        coil_stats before, after;
        coil_runtime_stats(rt, &before);
        coil_runtime_collect(rt);
        coil_runtime_stats(rt, &after);
        printf(" %d", after.live_objects < 1000 && after.live_objects <= before.live_objects);
        coil_runtime_free(rt);
    }
    fprintf(stderr, "%d of %d given back, %zu bytes held\n", given, taken, held);
    printf(" %d %d\n", taken > 2, given > 2);
    return 0;
}
