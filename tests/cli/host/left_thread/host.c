#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
typedef struct coil_runtime coil_runtime;
coil_runtime *coil_runtime_load(const char *path);
coil_runtime *coil_runtime_new(void);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
void coil_runtime_free(coil_runtime *rt);
int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);
int coil_set_worker_threads(unsigned n);
const char *coil_last_error(void);
typedef int64_t (*int_fn)(void);
static long starts;
static int start(void (*e)(void *), void *a, const char *n, size_t s, void *u) {
    (void)e; (void)a; (void)n; (void)s; (void)u;
    starts++;
    return 1;
}
int main(int argc, char **argv) {
    (void)argc; (void)argv;
    setvbuf(stdout, NULL, _IONBF, 0);
    coil_set_thread_starter(start, NULL);
    coil_set_worker_threads(0);
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("open: %s\n", coil_last_error()); return 1; }
    printf("leave %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "leave"))());
    printf("freeing\n");
    coil_runtime_free(rt);
    printf("starts %ld\n", starts);
    return 0;
}
