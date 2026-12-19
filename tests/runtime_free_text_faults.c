// GNU ld --wrap, only for the isolated runtime-free CLI smoke test.
// Count the adapter and Coil provider's direct allocations.
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>

static atomic_int attempts, live;
static int fault;

void *__real_malloc(size_t);
void __real_free(void *);
int __real_pthread_join(pthread_t, void **);

__attribute__((constructor)) static void init(void) {
    fault = atoi(getenv("RF_FAULT"));
}

void *__wrap_malloc(size_t n) {
    if (++attempts == fault) return NULL;
    void *p = __real_malloc(n);
    if (p) ++live;
    return p;
}

void __wrap_free(void *p) {
    if (p) --live;
    __real_free(p);
}

int __wrap_pthread_join(pthread_t h, void **v) {
    // Retire the real thread, then fail publication of its completed result.
    int status = __real_pthread_join(h, v);
    assert(!status);
    return fault == 9 ? EINVAL : status;
}

__attribute__((destructor)) static void done(void) {
    assert(!live);
    assert(attempts == (fault == 1 ? 2 : fault == 2 || fault == 9 ? 3 : 4));
}
