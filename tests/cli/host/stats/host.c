#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
typedef struct coil_runtime coil_runtime;
typedef struct coil_stats { uint64_t heap_bytes, heap_limit, live_objects, collections, handles; } coil_stats;
coil_runtime *coil_runtime_load(const char *path);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
void coil_runtime_free(coil_runtime *rt);
void coil_runtime_stats(const coil_runtime *rt, coil_stats *out);
int coil_runtime_collect(coil_runtime *rt);
void coil_runtime_set_auto_collect(coil_runtime *rt, int on);
void coil_runtime_set_heap_limit(coil_runtime *rt, uint64_t bytes);
int coil_handle_release(uint64_t h);
int coil_set_chunk_allocator(void *(*map)(size_t, void *), void (*unmap)(void *, size_t, void *), void *user);
const char *coil_last_error(void);
static long maps;
static void *orig[4096], *aligned[4096];
static void *my_map(size_t len, void *user) {
    (void)user;
    if (maps == 4096) return NULL;
    void *p = calloc(1, len + 4096);
    if (!p) return NULL;
    void *a = (void *)(((uintptr_t)p + 4095) & ~(uintptr_t)4095);
    orig[maps] = p;
    aligned[maps++] = a;
    return a;
}
static void my_unmap(void *p, size_t len, void *user) {
    (void)len;
    (void)user;
    for (long i = 0; i < maps; i++) if (aligned[i] == p) { free(orig[i]); aligned[i] = NULL; }
}
typedef uint64_t (*ring_fn)(void);
int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("alloc %d\n", coil_set_chunk_allocator(my_map, my_unmap, NULL));
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("load: %s\n", coil_last_error()); return 1; }
    int late = coil_set_chunk_allocator(my_map, my_unmap, NULL);
    printf("late %d\n", late);
    coil_runtime_set_auto_collect(rt, 0);
    coil_runtime_set_heap_limit(rt, 1 << 30);
    ring_fn ring = (ring_fn)coil_runtime_lookup(rt, "ring");
    coil_stats a, b, c;
    coil_runtime_stats(rt, &a);
    static uint64_t hs[1000];
    for (int i = 0; i < 1000; i++) hs[i] = ring();
    coil_runtime_stats(rt, &b);
    printf("held %d %d %d limit %d auto %d\n", b.live_objects >= a.live_objects + 2000, (int)b.handles, b.heap_bytes > a.heap_bytes, b.heap_limit == (1 << 30), b.collections == a.collections);
    for (int i = 0; i < 1000; i++) coil_handle_release(hs[i]);
    printf("collect %d\n", coil_runtime_collect(rt));
    coil_runtime_stats(rt, &c);
    printf("after %d %d ran %d maps %d\n", c.live_objects < b.live_objects, (int)c.handles, c.collections > b.collections, maps > 0);
    coil_runtime_free(rt);
    return 0;
}
