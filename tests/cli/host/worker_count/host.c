#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif
typedef struct coil_runtime coil_runtime;
coil_runtime *coil_runtime_load(const char *path);
coil_runtime *coil_runtime_new(void);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
void coil_runtime_free(coil_runtime *rt);
int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);
int coil_set_worker_threads(unsigned n);
const char *coil_last_error(void);
typedef int64_t (*twice_fn)(void);
static long workers;
typedef struct { void (*entry)(void *); void *arg; } job;
#ifdef _WIN32
static DWORD WINAPI tramp(LPVOID p) { job j = *(job *)p; free(p); j.entry(j.arg); return 0; }
#else
static void *tramp(void *p) { job j = *(job *)p; free(p); j.entry(j.arg); return NULL; }
#endif
static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {
    (void)user;
    job *j = malloc(sizeof *j);
    if (!j) return 1;
    j->entry = entry;
    j->arg = arg;
    if (strncmp(name, "coil-reactor-", 13) == 0 && strcmp(name, "coil-reactor-spare") != 0)
        __atomic_fetch_add(&workers, 1, __ATOMIC_SEQ_CST);
#ifdef _WIN32
    HANDLE h = CreateThread(NULL, stack, tramp, j, 0, NULL);
    if (!h) { free(j); return 1; }
    CloseHandle(h);
#else
    pthread_attr_t a;
    pthread_attr_init(&a);
    pthread_attr_setstacksize(&a, stack);
    pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
    pthread_t t;
    int rc = pthread_create(&t, &a, tramp, j);
    pthread_attr_destroy(&a);
    if (rc) { free(j); return 1; }
#endif
    return 0;
}
int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc < 3) return 2;
    coil_set_thread_starter(start, NULL);
    if (strcmp(argv[2], "-") != 0) printf("set %d\n", coil_set_worker_threads((unsigned)atoi(argv[2])));
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("open: %s\n", coil_last_error()); return 1; }
    printf("late %d\n", coil_set_worker_threads(2));
    printf("twice %lld\n", (long long)((twice_fn)coil_runtime_lookup(rt, "twice"))());
    coil_runtime_free(rt);
    printf("workers %ld\n", __atomic_load_n(&workers, __ATOMIC_SEQ_CST));
    return 0;
}
