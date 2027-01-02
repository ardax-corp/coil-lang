#include <stdlib.h>
#include <stdio.h>
#include "app.h"
static int state, allocations, resizes, frees;
// An owned 137-byte decode and its exact-size byte copy, plus the owner word.
static int exact_allocs, exact_frees;
static void *take(size_t n, void *u) {
    if (u != &state) abort();
    if (n == 137 + 8) exact_allocs++;
    allocations++;
    return malloc(n);
}
static void *change(void *p, size_t old, size_t n, void *u) {
    if (u != &state || old == 0) abort();
    if (n == 12345) return NULL;
    resizes++;
    return realloc(p, n);
}
static void give(void *p, size_t n, void *u) {
    if (u != &state || n == 0) abort();
    if (n == 137 + 8) exact_frees++;
    frees++;
    free(p);
}
int main(void) {
    if (coil_set_buffer_allocator(take, NULL, give, &state)) return 1;
    if (!coil_set_buffer_allocator(take, change, give, &state)) return 2;
    coil_runtime *rt = coil_runtime_new();
    if (!rt || check_host() != 42) return 3;
    if (coil_set_buffer_allocator(take, change, give, &state)) return 4;
    int a = allocations, r = resizes, f = frees;
    if (grow(10000) != 9999) return 5;
    if (roundtrip(137) != 66 + 65 + 137) return 6;
    coil_runtime_free(rt);
    if (exact_allocs < 2 || exact_frees != exact_allocs) return 7;
    printf("%d %d %d\n", allocations > a, resizes > r, frees > f);
    return 0;
}
