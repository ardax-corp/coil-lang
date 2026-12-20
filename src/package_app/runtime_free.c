// The compiler proves one start and one join on every successful start.
// Creation publishes input. Only a successful wait permits reading result.
#include <stdint.h>
#include <string.h>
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
#ifndef RF_SINGLE
typedef int64_t (*Worker)(int64_t);
static Worker worker_at(int64_t index);
#endif

#ifdef RF_TEXT
#ifdef RF_WIN
// Redirected stdout is a byte stream. Avoid CRT text mode and code pages.
int64_t rf_write(int64_t buf, int64_t n) {
    HANDLE process = GetCurrentProcess(), out;
    DWORD written;
    if (n < 0 || n > MAXDWORD ||
        !DuplicateHandle(process, GetStdHandle(STD_OUTPUT_HANDLE), process,
                         &out, 0, FALSE, DUPLICATE_SAME_ACCESS)) return -1;
    BOOL ok = WriteFile(out, (const void *)(intptr_t)buf, (DWORD)n, &written, NULL);
    CloseHandle(out);
    return ok ? (int64_t)written : -1;
}
#else
#include <locale.h>
#include <wchar.h>
#include <fcntl.h>
#include <signal.h>
#include <unistd.h>

// Match stream_stdout and alloc_stream. A discarded write may be short.
int64_t rf_write(int64_t buf, int64_t n) {
    int fd = dup(STDOUT_FILENO);
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
        close(fd);
        return -1;
    }
    ssize_t written = write(fd, (const void *)(intptr_t)buf, (size_t)n);
    close(fd);
    return written;
}
#endif

extern int64_t coil_bootstrap_rf_drop(int64_t);
static int count;
static char **arguments;
int64_t rf_count(int64_t unused) { (void)unused; return count; }
int64_t rf_arg(int64_t length, int64_t i) {
    if (i < 0 || i >= length || i >= count) exit(1);
    return (intptr_t)arguments[i];
}
int64_t rf_equal(int64_t a, int64_t b) {
    return strcmp((const char *)(intptr_t)a, (const char *)(intptr_t)b) == 0;
}
int64_t rf_exit(int64_t code) { exit((int)code); }
#endif

int64_t rf_out_read(int64_t ptr, int64_t index, int64_t size) {
    if (index != 0) exit(1);
    uint64_t n = 0;
    memcpy(&n, (const void *)(intptr_t)ptr, (size_t)size);
    return n;
}
int64_t rf_byte(int64_t ptr, int64_t length, int64_t index) {
    if ((uint64_t)index >= (uint64_t)length) exit(1);
    return ((const uint8_t *)(intptr_t)ptr)[index];
}
int64_t rf_length(int64_t ptr) { return *(const uint64_t *)(intptr_t)ptr; }
int64_t rf_lane(int64_t ptr, int64_t index, int64_t lane) {
    const uint64_t *data = (const uint64_t *)(intptr_t)ptr;
    if ((uint64_t)index >= data[0]) exit(1);
    if (lane == -1) {
        if (data[1] != 1) abort();
        return (int64_t)data[2 + index];
    }
    if (data[1] != 2 || (uint64_t)lane >= 2) abort();
    return (int64_t)data[2 + 2*index + lane];
}
void rf_arithmetic_error(void) { exit(1); }
int64_t rf_require(int64_t value) { if (!value) exit(1); return value; }

#ifndef RF_SINGLE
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
    if (atomic_fetch_sub(&job->refs, 1) == 1) {
#ifdef RF_TEXT
        // Last reference after a failed wait owns any unclaimed result.
        if (job->result) coil_bootstrap_rf_drop(job->result);
#endif
        free(job);
    }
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
    job->result = 0;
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
#ifdef RF_TEXT
    // Niche Result<string>: aligned allocation or an odd failure tag.
    int64_t result = 1;
    if (!job->failed && job->result) {
        result = job->result;
        job->result = 0;
    }
#else
    int64_t result = job->failed ? 0 : job->result;
#endif
    release(job);
    return result;
}

#endif

#if defined(RF_TEXT) && defined(RF_WIN)
// CreateProcessW limits the entire command line to 32767 UTF-16 units.
// At most three UTF-8 bytes per unit. Process lifetime keeps the views
// valid even if a failed wait leaves a worker running.
int wmain(int argc, wchar_t **wide) {
    static char storage[3 * 32768];
    static char *argv[32768];
    int used = 0;
    if ((unsigned)argc > 32768) return 65;
    for (int i = 0; i < argc; ++i) {
        argv[i] = storage + used;
        if (used == sizeof storage) return 65;
        int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide[i], -1,
                                    argv[i], (int)sizeof storage - used, NULL, NULL);
        if (!n) return 65;
        used += n;
    }
    count = argc;
    arguments = argv;
#elif defined(RF_TEXT)
int main(int argc, char **argv) {
    // Only UTF-8 argv is in this profile. Reject other byte sequences
    // before exposing them as Coil strings, even through a borrowed view.
#ifdef __APPLE__
    if (!setlocale(LC_CTYPE, "en_US.UTF-8")) return 65;
#else
    if (!setlocale(LC_CTYPE, "C.UTF-8")) return 65;
#endif
    for (int i = 0; i < argc; ++i) {
        const char *p = argv[i];
        mbstate_t state = {0};
        while (*p) {
            wchar_t ch;
            size_t n = mbrtowc(&ch, p, MB_CUR_MAX, &state);
            if (n == (size_t)-1 || n == (size_t)-2 || (unsigned)ch > 0x10ffff) return 65;
            p += n;
        }
    }
    setlocale(LC_CTYPE, "C");
    signal(SIGPIPE, SIG_IGN);
    count = argc;
    arguments = argv;
#else
int main(void) {
#endif
#ifdef RF_VECTOR_INIT
    extern int64_t coil_bootstrap_rf_init(void);
    (void)coil_bootstrap_rf_init();
#endif
    (void)coil_bootstrap_rf_main();
    return 0;
}
