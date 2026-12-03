// foreign_thread.c: C code that calls Coil callbacks on threads it starts
// itself, as a library's worker pool or an audio/event thread does.
// tests/hir_ffi_cli.rs `foreign_thread_callbacks` builds it as `libfthread`.
//
// Build:
//   cc -shared -fPIC -o libfthread.so foreign_thread.c -lpthread

#include <pthread.h>
#include <stdint.h>

typedef int64_t (*int_cb_t)(int64_t);

struct job {
    int_cb_t cb;
    int64_t from;
    int64_t count;
    int64_t sum;
};

static void *run_job(void *arg) {
    struct job *j = arg;
    j->sum = 0;
    for (int64_t i = 0; i < j->count; i++) {
        j->sum += j->cb(j->from + i);
    }
    return 0;
}

/// Call `cb` on `x` from a new thread and return its result.
int64_t call_on_thread(int_cb_t cb, int64_t x) {
    struct job j = {cb, x, 1, 0};
    pthread_t t;
    if (pthread_create(&t, 0, run_job, &j) != 0) {
        return -1;
    }
    pthread_join(t, 0);
    return j.sum;
}

/// Sum `cb(0) .. cb(threads * per - 1)`, `per` calls on each of `threads`
/// threads running at once.
int64_t sum_on_threads(int_cb_t cb, int64_t threads, int64_t per) {
    struct job jobs[16];
    pthread_t ts[16];
    if (threads > 16) {
        threads = 16;
    }
    for (int64_t i = 0; i < threads; i++) {
        jobs[i] = (struct job){cb, i * per, per, 0};
        pthread_create(&ts[i], 0, run_job, &jobs[i]);
    }
    int64_t total = 0;
    for (int64_t i = 0; i < threads; i++) {
        pthread_join(ts[i], 0);
        total += jobs[i].sum;
    }
    return total;
}
