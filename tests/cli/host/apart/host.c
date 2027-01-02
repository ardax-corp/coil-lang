#include <stdio.h>
#include <stdint.h>
#include <string.h>
typedef struct coil_runtime coil_runtime;
coil_runtime *coil_runtime_load(const char *path);
int coil_runtime_reload(coil_runtime *rt, const char *path);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
void coil_thread_attach(coil_runtime *rt);
void coil_runtime_free(coil_runtime *rt);
int coil_runtime_panicked(coil_runtime *rt);
int coil_handle_release(uint64_t h);
int coil_set_worker_threads(unsigned n);
const char *coil_last_error(void);
typedef int64_t (*int_fn)(int64_t);
typedef uint64_t (*cell_fn)(int64_t);
typedef int64_t (*read_fn)(uint64_t);
#define FN(rt, type, name) ((type)coil_runtime_lookup(rt, name))
static int maps(void) {
    FILE *f = fopen("/proc/self/maps", "r");
    int n = 0, c;
    if (!f) return 0;
    while ((c = fgetc(f)) != EOF) n += c == '\n';
    fclose(f);
    return n;
}
int main(int argc, char **argv) {
    (void)argc;
    setvbuf(stdout, NULL, _IONBF, 0);
    coil_set_worker_threads(2);
    int none = coil_runtime_load(argv[3]) == NULL;
    printf("plain %d %d\n", none, strstr(coil_last_error(), "no `extern fn`") != NULL);
    coil_runtime *a = coil_runtime_load(argv[1]), *b = coil_runtime_load(argv[2]);
    if (!a || !b) { printf("load: %s\n", coil_last_error()); return 1; }
    long long on_b = FN(b, int_fn, "add")(3);
    uint64_t of_b = FN(b, cell_fn, "cell")(4);
    coil_thread_attach(a);
    long long on_a = FN(a, int_fn, "add")(3);
    uint64_t of_a = FN(a, cell_fn, "cell")(4);
    printf("add %lld %lld cells %lld", on_a, on_b, (long long)FN(a, read_fn, "value")(of_a));
    coil_thread_attach(b);
    printf(" %lld\n", (long long)FN(b, read_fn, "value")(of_b));
    FN(b, int_fn, "fails")(1);
    printf("panicked %d %d %s\n", coil_runtime_panicked(a), coil_runtime_panicked(b), coil_last_error());
    printf("release %d", coil_handle_release(of_a));
    printf(" again %d", coil_handle_release(of_a));
    printf(" reload %d", coil_runtime_reload(b, argv[1]));
    printf(" stale %d\n", coil_handle_release(of_b));
    printf("after %lld\n", (long long)FN(b, int_fn, "add")(3));
    int before = 0;
    for (int i = 0; i < 600; i++) {
        if (i == 50) before = maps();
        if (!coil_runtime_reload(b, argv[1 + i % 2])) { printf("reload %d: %s\n", i, coil_last_error()); return 1; }
        if (FN(b, int_fn, "add")(1) != (i % 2 ? 10 : 1)) { printf("wrong sum at %d\n", i); return 1; }
    }
    printf("grows %d\n", maps() - before > 100);
    coil_runtime_free(b);
    coil_thread_attach(a);
    printf("a still %lld\n", (long long)FN(a, int_fn, "add")(1));
    coil_runtime_free(a);
    return 0;
}
