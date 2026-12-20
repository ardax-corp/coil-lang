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
#include <poll.h>
#include <errno.h>
#include <unistd.h>

// Match stream_stdout and alloc_stream. A discarded write may be short.
static int64_t write_stream(int stream,int64_t buf, int64_t n) {
    int fd = dup(stream);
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
int64_t rf_write(int64_t buf,int64_t n) {
    return write_stream(STDOUT_FILENO,buf,n);
}
int64_t rf_write_from(int64_t stream,int64_t buf,int64_t n,int64_t off) {
    if (off < 0 || off > n) return -1;
    return write_stream((int)stream,(intptr_t)((char *)(intptr_t)buf+off),n-off);
}
int64_t rf_write_failed(int64_t result) { return result < 0; }
int64_t rf_wait_output(int64_t stream) {
    struct pollfd p = {(int)stream,POLLOUT,0};
    int rc;
    do { rc=poll(&p,1,-1); } while (rc<0 && errno==EINTR);
    return rc<0 || !(p.revents & POLLOUT);
}
#endif

extern int64_t coil_bootstrap_rf_drop(int64_t);
static int count;
static char **arguments;
// Strict text vectors retain literal, argv or owned strings. A stack view
// owns a prefix. Appending to a shorter prefix forks before writing, so
// loop-carried aliases can retain the old length without copying every push.
extern int64_t coil_bootstrap_rf_release(int64_t);
extern int64_t coil_bootstrap_rf_assign(int64_t, int64_t, int64_t);
typedef struct View {
    int64_t block;
    size_t length;
    struct View *prev, *place;
} View;
_Static_assert(sizeof(View)==32 && _Alignof(View)<=8, "unexpected vector layout");
static View *top;
static View argv_view;
static const View empty_view;
static const View *view(int64_t id) {
    return id ? (const View *)(intptr_t)id : &empty_view;
}
int64_t rf_open_view(int64_t slot) {
    View *v = (View *)(intptr_t)slot;
    *v = (View){0,0,top,NULL};
    top = v;
    return slot;
}
int64_t rf_close_view(int64_t slot) {
    if ((intptr_t)top != slot) abort();
    coil_bootstrap_rf_release(top->block);
    top = top->prev;
    return 0;
}
typedef struct Watch { int64_t text; struct Watch *prev; } Watch;
static Watch *watched;
int64_t rf_watch(int64_t slot) {
    Watch *w = (Watch *)(intptr_t)slot;
    w->prev = watched;
    watched = w;
    return 0;
}
int64_t rf_disarm(int64_t text) {
    if (!watched || watched->text != text) abort();
    watched = watched->prev;
    return 0;
}
int64_t rf_unwatch(int64_t text) {
    rf_disarm(text);
    return coil_bootstrap_rf_drop(text);
}
int64_t rf_close_watch(int64_t slot) {
    if ((intptr_t)watched != slot) abort();
    return rf_unwatch(watched->text);
}
int64_t rf_exit(int64_t code) {
    while (watched) rf_unwatch(watched->text);
    while (top) rf_close_view((intptr_t)top);
    exit((int)code);
}
#include <stdio.h>
#ifdef RF_WIN
#include <fcntl.h>
#include <io.h>
#endif
int64_t rf_report_index(int64_t line) {
#ifdef RF_WIN
    // Terminal diagnostic. Preserve the hosted LF on redirected stderr.
    _setmode(_fileno(stderr), _O_BINARY);
#endif
    fprintf(stderr, "%s\n", (const char *)(intptr_t)line);
    return rf_exit(1);
}
int64_t rf_count(int64_t unused) {
    (void)unused;
    argv_view.length = (size_t)count;
    return (intptr_t)&argv_view;
}
int64_t rf_view_length(int64_t id) { return (int64_t)view(id)->length; }
int64_t rf_items(int64_t id) {
    const View *v = view(id);
    return v->block ? v->block + 32 : (intptr_t)arguments;
}
int64_t rf_arg(int64_t id, int64_t i) {
    if ((uint64_t)i >= view(id)->length) rf_exit(1);
    return (intptr_t)((char **)(intptr_t)rf_items(id))[i];
}
int64_t rf_copy_view(int64_t slot, int64_t id) {
    const View *v = view(id);
    ((View *)(intptr_t)slot)->place = NULL;
    return coil_bootstrap_rf_assign(slot, v->block, v->length);
}
// A mutating argument is a place in the caller. A phi forwards it,
// whereas a value copy and a returned snapshot sever that connection.
int64_t rf_forward(int64_t slot, int64_t id) {
    const View *v = view(id);
    ((View *)(intptr_t)slot)->place = v->place;
    return coil_bootstrap_rf_assign(slot, v->block, v->length);
}
int64_t rf_place(int64_t slot, int64_t id) {
    rf_copy_view(slot,id);
    ((View *)(intptr_t)slot)->place = (View *)(intptr_t)id;
    return slot;
}
int64_t rf_publish(int64_t slot, int64_t src) {
    View *v = (View *)(intptr_t)slot;
    v->place = view(src)->place;
    for (View *p = v->place; p; p = p->place)
        coil_bootstrap_rf_assign((intptr_t)p, v->block, v->length);
    return slot;
}
int64_t rf_equal(int64_t a, int64_t b) {
    return strcmp((const char *)(intptr_t)a, (const char *)(intptr_t)b) == 0;
}
#else
#define rf_exit exit
#endif

int64_t rf_out_read(int64_t ptr, int64_t index, int64_t size) {
    if (index != 0) rf_exit(1);
    uint64_t n = 0;
    memcpy(&n, (const void *)(intptr_t)ptr, (size_t)size);
    return n;
}
int64_t rf_byte(int64_t ptr, int64_t length, int64_t index) {
    if ((uint64_t)index >= (uint64_t)length) rf_exit(1);
    return ((const uint8_t *)(intptr_t)ptr)[index];
}
int64_t rf_length(int64_t ptr) { return *(const uint64_t *)(intptr_t)ptr; }
int64_t rf_lane(int64_t ptr, int64_t index, int64_t lane) {
    const uint64_t *data = (const uint64_t *)(intptr_t)ptr;
    if ((uint64_t)index >= data[0]) rf_exit(1);
    if (lane == -1) {
        if (data[1] != 1) abort();
        return (int64_t)data[2 + index];
    }
    if (data[1] != 2 || (uint64_t)lane >= 2) abort();
    return (int64_t)data[2 + 2*index + lane];
}
void rf_arithmetic_error(void) { rf_exit(1); }
int64_t rf_require(int64_t value) { if (!value) rf_exit(1); return value; }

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
    // Preserve the inherited disposition for retrying stream writers.
#ifndef RF_RETRY_OUTPUT
    signal(SIGPIPE, SIG_IGN);
#endif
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
