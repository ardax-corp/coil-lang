// The compiler proves one start and one join on every successful start.
// Creation publishes input. Only a successful wait permits reading result.
#include <stdint.h>
#if defined(RF_GNU) && defined(__linux__) && defined(__GLIBC__) && defined(__x86_64__)
#include <pthread.h>
#elif defined(__APPLE__) && ((defined(RF_ARM) && defined(__aarch64__)) || (defined(RF_INTEL) && defined(__x86_64__)))
#include <pthread.h>
#elif defined(RF_WIN) && defined(__MINGW64__) && defined(__x86_64__)
#include <windows.h>
#else
#error Wrong SDK or architecture for runtime-free target
#endif

#include <stdlib.h>
#include <stdatomic.h>

extern int64_t coil_bootstrap_rf_main(void);
typedef int64_t (*Worker)(int64_t);
static Worker worker_at(int64_t index);

typedef struct {
#ifdef RF_WIN
    HANDLE handle;
#else
    pthread_t handle;
#endif
    Worker worker;
    int64_t input, result;
    int failed;
    atomic_int refs;
} Job;

// A failed OS wait is not proof of termination. Each side drops its
// reference independently. Neither may touch the record afterwards.
static void release(Job *job) {
    if (atomic_fetch_sub(&job->refs, 1) == 1) free(job);
}

#ifdef RF_WIN
static DWORD WINAPI run(LPVOID arg) {
#else
static void *run(void *arg) {
#endif
    Job *job = arg;
    job->result = job->worker(job->input);
    release(job);
    return 0;
}

int64_t rf_start(int64_t index, int64_t input) {
    Job *job = malloc(sizeof *job);
    if (!job) return 0;
    job->worker = worker_at(index);
    job->input = input;
    atomic_init(&job->refs, 2);
#ifdef RF_WIN
    job->handle = CreateThread(NULL, 0, run, job, 0, NULL);
    if (!job->handle) {
#else
    if (pthread_create(&job->handle, NULL, run, job) != 0) {
#endif
        free(job);
        return 0;
    }
    return (intptr_t)job;
}

int64_t rf_started(int64_t token) { return token != 0; }

// The compiler emits wait and take adjacently, in that order.
int64_t rf_wait(int64_t token) {
    Job *job = (Job *)(intptr_t)token;
#ifdef RF_WIN
    job->failed = WaitForSingleObject(job->handle, INFINITE) != WAIT_OBJECT_0;
    if (!CloseHandle(job->handle)) job->failed = 1;
#else
    void *returned;
    job->failed = pthread_join(job->handle, &returned) != 0 || returned != NULL;
#endif
    return job->failed;
}

int64_t rf_take(int64_t token) {
    Job *job = (Job *)(intptr_t)token;
    int64_t result = job->failed ? 0 : job->result;
    release(job);
    return result;
}

int main(void) {
    (void)coil_bootstrap_rf_main();
    return 0;
}
