// Force-include in the test adapter only. Count its direct allocations
// and the worker's actual provider calls, including a failed publication.
#include <assert.h>
#include <stdatomic.h>
#include <stdlib.h>
#ifdef RF_WIN
#include <windows.h>
#else
#include <pthread.h>
#include <errno.h>
#endif

static atomic_int attempts, live;
static int fault, drained;

__attribute__((constructor)) static void init(void) {
    fault = atoi(getenv("RF_FAULT"));
}

void *test_malloc(size_t n) {
    if (++attempts == fault) return NULL;
    void *p = malloc(n);
    if (p) ++live;
    return p;
}

void test_free(void *p) {
    if (p) --live;
    free(p);
}

#ifdef RF_WIN
LPVOID WINAPI test_HeapAlloc(HANDLE heap, DWORD flags, SIZE_T n) {
    if (++attempts == fault) return NULL;
    void *p = HeapAlloc(heap, flags, n);
    if (p) ++live;
    return p;
}

BOOL WINAPI test_HeapFree(HANDLE heap, DWORD flags, LPVOID p) {
    BOOL ok = HeapFree(heap, flags, p);
    assert(ok);
    --live;
    return ok;
}

static DWORD test_wait(HANDLE handle, DWORD timeout) {
    DWORD status = WaitForSingleObject(handle, timeout);
    assert(status == WAIT_OBJECT_0);
    return fault == 9 ? WAIT_FAILED : status;
}
#define WaitForSingleObject test_wait
#else
static int test_join(pthread_t h, void **v) {
    int status = pthread_join(h, v);
    assert(!status);
    return fault == 9 ? EINVAL : status;
}
#define pthread_join test_join
#endif
#define malloc test_malloc
#define free test_free

__attribute__((destructor)) static void done(void) {
    assert(!live);
    if (getenv("RF_RECORD_EXIT")) assert(drained);
#ifdef RF_SINGLE
    if (getenv("RF_CHANNEL_CASE")) {
        assert(attempts == (fault && fault <= 3 ? fault : 3));
        return;
    }
    if (getenv("RF_PARSE_CASE")) return; // live count checked above on all paths
    if (getenv("RF_SPLIT_CASE")) {
        assert(attempts == (fault == 1 || fault == 2 || fault == 6 || fault == 7 ? fault : 10));
        return;
    }
    if (getenv("RF_INDEX_CASE")) {
        assert(attempts == 3);
        return;
    }
    if (getenv("RF_ROW_CASE")) {
        // Ten strings and ownership records, two blocks, ten writes.
        assert(attempts == (fault && fault <= 22 ? fault : 32));
        return;
    }
    if (getenv("RF_VECTOR_CASE")) {
        // Two initial blocks and one growth, then ten discarded writes.
        assert(attempts == (fault && fault <= 3 ? fault : 13));
        return;
    }
    // Three concatenations followed by one output buffer.
    assert(attempts == (fault ? fault : 4));
#else
    assert(attempts == (fault == 1 ? 2 : fault == 2 || fault == 9 ? 3 : 4));
#endif
}

// Observe the adapter's cleanup before libc runs any process destructors.
// Ordinary programs can also return through main, so require this witness
// only for the explicit-exit record cases.
static void test_exit(int code) {
    if (getenv("RF_RECORD_EXIT")) {
        assert(live == 0);
        drained = 1;
    }
    exit(code);
}
#define exit test_exit
