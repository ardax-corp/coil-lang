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
static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {
    (void)entry; (void)arg; (void)name; (void)stack; (void)user;
    starts++;
    return 1;
}
int main(int argc, char **argv) {
    (void)argc; (void)argv;
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("starter %d workers %d\n", coil_set_thread_starter(start, NULL), coil_set_worker_threads(0));
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("open: %s\n", coil_last_error()); return 1; }
    printf("value %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "value"))());
    printf("out_of_order %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "out_of_order"))());
    printf("panicked %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "panicked"))());
    printf("joined_twice %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "joined_twice"))());
    printf("detached %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "detached"))());
    printf("nested %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "nested"))());
    printf("received %lld\n", (long long)((int_fn)coil_runtime_lookup(rt, "received"))());
    coil_runtime_free(rt);
    printf("starts %ld\n", starts);
    return 0;
}
