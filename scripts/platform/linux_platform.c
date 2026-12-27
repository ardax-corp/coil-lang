/* coil_platform.h on Linux, with libc and POSIX threads: the platform
 * layer's test (scripts/platform/freestanding.sh) links a program built
 * for a target file with an `os_name` the runtime does not know against
 * this, and runs it. A port to another system writes the same functions
 * on its own calls. */
#define _GNU_SOURCE
#include "coil_platform.h"

#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

_Static_assert(sizeof(pthread_mutex_t) <= COIL_PLATFORM_LOCK_BYTES, "a lock fits");
_Static_assert(sizeof(pthread_cond_t) <= COIL_PLATFORM_LOCK_BYTES, "a condition fits");

void *coil_platform_map(int64_t n) {
    void *at = mmap(0, (size_t)n, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    return at == MAP_FAILED ? NULL : at;
}

int coil_platform_unmap(void *at, int64_t n) { return munmap(at, (size_t)n) == 0 ? 0 : errno; }

int coil_platform_protect(void *at, int64_t n, int access) {
    int prot = (access & COIL_PLATFORM_READ ? PROT_READ : 0) | (access & COIL_PLATFORM_WRITE ? PROT_WRITE : 0);
    return mprotect(at, (size_t)n, prot) == 0 ? 0 : errno;
}

int64_t coil_platform_page_size(void) { return sysconf(_SC_PAGESIZE); }

int64_t coil_platform_cpus(void) {
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return n > 0 ? n : 1;
}

int coil_platform_thread_start(void *(*start)(void *), void *arg, void *stack, int64_t size, int detached, uint64_t *id) {
    pthread_attr_t a;
    pthread_t t;
    pthread_attr_init(&a);
    if (stack != NULL) {
        pthread_attr_setstack(&a, stack, (size_t)size);
    } else if (size > 0) {
        pthread_attr_setstacksize(&a, (size_t)size);
    }
    if (detached) {
        pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
    }
    /* The id is written before the thread runs: `t` is the thread's own. */
    int r = pthread_create(&t, &a, start, arg);
    pthread_attr_destroy(&a);
    if (r == 0) {
        *id = (uint64_t)t;
    }
    return r;
}

int coil_platform_thread_join(uint64_t id) { return pthread_join((pthread_t)id, NULL); }

uint64_t coil_platform_thread_self(void) { return (uint64_t)pthread_self(); }

void coil_platform_yield(void) { sched_yield(); }

int coil_platform_stack(void **lo, int64_t *size) {
    pthread_attr_t a;
    size_t n = 0;
    int r = pthread_getattr_np(pthread_self(), &a);
    if (r != 0) {
        return r;
    }
    r = pthread_attr_getstack(&a, lo, &n);
    pthread_attr_destroy(&a);
    *size = (int64_t)n;
    return r;
}

int coil_platform_lock_init(void *lock) { return pthread_mutex_init(lock, NULL); }
int coil_platform_lock(void *lock) { return pthread_mutex_lock(lock); }
int coil_platform_unlock(void *lock) { return pthread_mutex_unlock(lock); }
int coil_platform_lock_destroy(void *lock) { return pthread_mutex_destroy(lock); }

int coil_platform_cond_init(void *cond) { return pthread_cond_init(cond, NULL); }

int coil_platform_cond_wait(void *cond, void *lock, int64_t deadline) {
    if (deadline < 0) {
        return pthread_cond_wait(cond, lock);
    }
    struct timespec ts = {deadline / 1000000000, deadline % 1000000000};
    return pthread_cond_timedwait(cond, lock, &ts);
}

int coil_platform_cond_signal(void *cond, int all) { return all ? pthread_cond_broadcast(cond) : pthread_cond_signal(cond); }
int coil_platform_cond_destroy(void *cond) { return pthread_cond_destroy(cond); }

_Static_assert(sizeof(pthread_key_t) == sizeof(uint32_t), "a key is 32 bits");

int coil_platform_key_create(uint32_t *key, void (*drop)(void *)) { return pthread_key_create((pthread_key_t *)key, drop); }
int coil_platform_key_delete(uint32_t key) { return pthread_key_delete(key); }
void *coil_platform_key_get(uint32_t key) { return pthread_getspecific(key); }
int coil_platform_key_set(uint32_t key, void *value) { return pthread_setspecific(key, value); }

int64_t coil_platform_clock(int which) {
    struct timespec ts;
    clock_gettime(which == 0 ? CLOCK_MONOTONIC : CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

void coil_platform_sleep(int64_t ns) {
    struct timespec ts = {ns / 1000000000, ns % 1000000000};
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
}

int64_t coil_platform_write(int fd, const void *p, int64_t n) { return write(fd, p, (size_t)n); }

int coil_platform_random(void *p, int64_t n) {
    char *at = p;
    while (n > 0) {
        ssize_t got = getrandom(at, (size_t)n, 0);
        if (got < 0) {
            if (errno == EINTR) {
                continue;
            }
            return errno;
        }
        at += got;
        n -= got;
    }
    return 0;
}

int *coil_platform_errno(void) { return &errno; }

char ***coil_platform_environ(void) { return &environ; }
