// Test-only forced include for the POSIX adapter. The real Coil object
// runs unchanged. Hold the first worker through a synthetic wait failure.
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>

static int fault, attempts, starts, waits;
static atomic_int live;
static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
static pthread_t held;
static void *(*entry)(void *);

static void *delayed(void *arg) {
    pthread_mutex_lock(&gate);
    pthread_mutex_unlock(&gate);
    return entry(arg);
}

static void check_cleanup(void) {
    if (fault == 4) {
        assert(live == 1); // only the worker reference remains
        pthread_mutex_unlock(&gate);
        assert(pthread_join(held, NULL) == 0);
    }
    assert(live == 0);
    assert(starts == waits);
    assert(starts == (fault == 3 ? 2 : fault == 4 ? 4 : 3));
}

static void *allocate(size_t bytes) {
    if (++attempts == 1) {
        fault = atoi(getenv("RF_TEST"));
        assert(atexit(check_cleanup) == 0);
    }
    if (fault == 1 && attempts == 2) return NULL;
    void *p = malloc(bytes);
    if (p) ++live;
    return p;
}

static int create(pthread_t *thread, const pthread_attr_t *attr,
                  void *(*worker)(void *), void *arg) {
    if ((fault == 2 && attempts == 2) || (fault == 3 && attempts == 1)) return EAGAIN;
    if (fault == 4 && attempts == 1) {
        pthread_mutex_lock(&gate);
        entry = worker;
        worker = delayed;
    }
    int rc = pthread_create(thread, attr, worker, arg);
    if (!rc) ++starts;
    return rc;
}

static int wait_for(pthread_t thread, void **result) {
    if (++waits == 1 && fault == 4) {
        held = thread;
        return EINVAL;
    }
    return pthread_join(thread, result);
}

#define malloc allocate
#define free(ptr) (--live, free(ptr))
#define pthread_create create
#define pthread_join wait_for
