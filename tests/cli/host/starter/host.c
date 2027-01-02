#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif
typedef struct coil_runtime coil_runtime;
coil_runtime *coil_runtime_load(const char *path);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
void coil_runtime_free(coil_runtime *rt);
int coil_set_thread_starter(int (*start)(void (*)(void *), void *, const char *, size_t, void *), void *user);
int coil_set_worker_threads(unsigned n);
const char *coil_last_error(void);
static long starts;
typedef struct { void (*entry)(void *); void *arg; } job;
#ifdef _WIN32
static DWORD WINAPI tramp(LPVOID p) { job j = *(job *)p; free(p); j.entry(j.arg); return 0; }
#else
static void *tramp(void *p) { job j = *(job *)p; free(p); j.entry(j.arg); return NULL; }
#endif
static int start(void (*entry)(void *), void *arg, const char *name, size_t stack, void *user) {
    (void)name; (void)user;
    job *j = malloc(sizeof *j);
    if (!j) return 1;
    j->entry = entry;
    j->arg = arg;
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
    __atomic_fetch_add(&starts, 1, __ATOMIC_SEQ_CST);
    return 0;
}
typedef int64_t (*twice_fn)(void);
int main(int argc, char **argv) {
    (void)argc;
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("starter %d\n", coil_set_thread_starter(start, NULL));
    printf("again %d\n", coil_set_thread_starter(start, NULL));
    printf("workers %d\n", coil_set_worker_threads(2));
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("load: %s\n", coil_last_error()); return 1; }
    int late = coil_set_worker_threads(3);
    printf("late %d\n", late);
    twice_fn twice = (twice_fn)coil_runtime_lookup(rt, "twice");
    long r = (long)twice();
    printf("twice %ld\n", r);
    coil_runtime_free(rt);
    printf("starts %d\n", __atomic_load_n(&starts, __ATOMIC_SEQ_CST) > 0);
    return 0;
}
