// The compiler proves one start and one join on every successful start.
// Creation publishes input. Only a successful wait permits reading result.
#include <stdint.h>
#include <string.h>
#if defined(RF_GNU) && defined(__linux__) && defined(__GLIBC__) && defined(__x86_64__)
#include <pthread.h>
#include <unistd.h>
int64_t rf_is_tty(int64_t stream) { return isatty((int)stream) == 1; }
#elif defined(__APPLE__) && ((defined(RF_ARM) && defined(__aarch64__)) || (defined(RF_INTEL) && defined(__x86_64__)))
#include <pthread.h>
#elif defined(RF_WIN) && defined(__MINGW64__) && defined(__x86_64__)
#include <windows.h>
#else
#error Wrong SDK or architecture for runtime-free target
#endif

#include <stdlib.h>
#include <stdatomic.h>

#ifdef RF_WALL_TIME
#include <time.h>
// Like machine::clock::mono_nanos, share a process-relative origin
// established by the first call, even with multiple native workers.
static pthread_once_t origin_once = PTHREAD_ONCE_INIT;
static struct timespec origin;
static void init_origin(void) {
    if (clock_gettime(CLOCK_MONOTONIC, &origin) != 0) abort();
}
int64_t rf_mono_nanos(void) {
    struct timespec now;
    if (pthread_once(&origin_once, init_origin) != 0 ||
        clock_gettime(CLOCK_MONOTONIC, &now) != 0) abort();
    __int128 ns = ((__int128)now.tv_sec - origin.tv_sec) * 1000000000
                  + now.tv_nsec - origin.tv_nsec;
    if (ns < 0) return 0;
    return ns > INT64_MAX ? INT64_MAX : (int64_t)ns;
}

// Outside a task scope, sleep until the same monotonic deadline even
// across signal interruptions. On GNU x64 time_t covers all i64 millis.
#include <errno.h>
int64_t rf_sleep_ms(int64_t ms) {
    if (ms <= 0) return 0;
    struct timespec deadline;
    if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0) abort();
    deadline.tv_sec += ms / 1000;
    deadline.tv_nsec += (ms % 1000) * 1000000;
    if (deadline.tv_nsec >= 1000000000) {
        deadline.tv_nsec -= 1000000000;
        ++deadline.tv_sec;
    }
    int result;
    do {
        result = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &deadline, NULL);
    } while (result == EINTR);
    if (result != 0) abort();
    return 0;
}

// Match machine::clock::wall_nanos, including saturation of the
// absolute duration before applying its sign for pre-epoch times.
int64_t rf_wall_nanos(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_REALTIME, &t) != 0) abort();
    __int128 ns = (__int128)t.tv_sec * 1000000000 + t.tv_nsec;
    if (ns > INT64_MAX) return INT64_MAX;
    if (ns < -INT64_MAX) return -INT64_MAX;
    return (int64_t)ns;
}
#endif

extern int64_t coil_bootstrap_rf_main(void);
#ifdef RF_CHANNELS
extern int64_t coil_bootstrap_rf_drain(int64_t);
static int64_t queues[RF_CHANNELS][6];
int64_t rf_queue(int64_t i) { return (intptr_t)queues[i]; }
int64_t rf_received(int64_t q, int64_t i) { return ((int64_t *)(intptr_t)q)[3+i]; }
int64_t rf_channel_poll(int64_t empty, int64_t closed) {
    static const unsigned char policy[4] = RF_CHANNEL_POLL;
    return policy[empty*2+closed];
}
static void drain_channels(void) {
    for (int i=0; i<RF_CHANNELS; ++i) coil_bootstrap_rf_drain(rf_queue(i));
}
#else
#define drain_channels() ((void)0)
#endif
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
#ifdef RF_STRING_HASH
#ifdef __APPLE__
#include <sys/random.h>
#endif
// A single seed for ordinary map keys, initialized before any Coil startup.
// Match machine::hash_seed::from_env, including Unicode whitespace and
// checked decimal/hex parsing. The adapter has selected a UTF-8 locale.
static uint64_t process_seed;
uint64_t rf_hash_seed(void) { return process_seed; }

static int seed_space(wchar_t c) {
    return (c >= 9 && c <= 13) || c == 32 || c == 0x85 || c == 0xa0 ||
        c == 0x1680 || (c >= 0x2000 && c <= 0x200a) || c == 0x2028 ||
        c == 0x2029 || c == 0x202f || c == 0x205f || c == 0x3000;
}

static int configured_seed(const char *s) {
    if (!s) return 0;
    const char *begin = NULL, *end = NULL;
    mbstate_t state = {0};
    while (*s) {
        wchar_t c;
        size_t n = mbrtowc(&c, s, MB_CUR_MAX, &state);
        if (n == (size_t)-1 || n == (size_t)-2) return 0;
        if (!seed_space(c)) {
            if (!begin) begin = s;
            end = s + n;
        }
        s += n;
    }
    if (!begin) return 0;
    int hex = begin[0] == '0' && (begin[1] == 'x' || begin[1] == 'X');
    begin += hex ? 2 : 0;
    if (*begin == '+') ++begin;
    if (begin >= end || !((*begin >= '0' && *begin <= '9') ||
        (hex && ((*begin >= 'a' && *begin <= 'f') || (*begin >= 'A' && *begin <= 'F'))))) return 0;
    // strtoull would accept a second prefix after the first one.
    if (hex && begin[0] == '0' && (begin[1] == 'x' || begin[1] == 'X')) return 0;
    char *tail;
    errno = 0;
    uint64_t value = strtoull(begin, &tail, hex ? 16 : 10);
    if (errno || tail != end) return 0;
    process_seed = value;
    return 1;
}
#endif

#if defined(RF_METADATA) || defined(RF_MKDIR)
#include <sys/stat.h>
#endif
#ifdef RF_MKDIR
int64_t rf_mkdir_one(int64_t path) {
    const char *s = (const char *)(intptr_t)path;
    if (mkdir(s, 0777) == 0) return 0;
    if (errno == ENOENT) return 2;
    struct stat info;
    return stat(s, &info) == 0 && S_ISDIR(info.st_mode) ? 0 : 1;
}
#endif
#ifdef RF_METADATA
#include <stdio.h>
#include <unistd.h>
#ifdef RF_GNU
#include <dirent.h>
int64_t rf_symlink(int64_t target, int64_t path) {
    return symlink((const char *)(intptr_t)target, (const char *)(intptr_t)path) != 0;
}

// One open directory per level. A child's name borrows the parent's
// current dirent until that child is closed. Never resolve a descendant
// by concatenating paths or trust d_type, even for a reported directory.
struct rf_walk {
    struct rf_walk *parent;
    DIR *dir;
    const char *name;
};

static struct rf_walk *walk_open(struct rf_walk *parent, int base, const char *name) {
    int fd = openat(base, name, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_RDONLY);
    if (fd < 0) return NULL;
    struct rf_walk *frame = malloc(sizeof *frame);
    if (!frame || !(frame->dir = fdopendir(fd))) {
        free(frame);
        close(fd);
        return NULL;
    }
    frame->parent = parent;
    frame->name = name;
    return frame;
}

static struct rf_walk *walk_pop(struct rf_walk *frame) {
    struct rf_walk *parent = frame->parent;
    closedir(frame->dir);
    free(frame);
    return parent;
}

// Only the status is observable in this lowering. Reject an exchanged
// directory before removing its name, and never follow a replaced leaf.
static int walk_remove(int base, const char *name, int trailing) {
    struct stat found;
    if (fstatat(base, name, &found, AT_SYMLINK_NOFOLLOW)) return 1;
    if (S_ISLNK(found.st_mode)) return trailing || unlinkat(base, name, 0) != 0;
    if (!S_ISDIR(found.st_mode)) return 1;
    struct rf_walk *frame = walk_open(NULL, base, name);
    if (!frame) return 1;
    while (frame) {
        int fd = dirfd(frame->dir);
        errno = 0;
        struct dirent *entry = readdir(frame->dir);
        if (!entry) {
            if (errno) break;
            int up = frame->parent ? dirfd(frame->parent->dir) : base;
            struct stat opened;
            if (fstat(fd, &opened) ||
                fstatat(up, frame->name, &found, AT_SYMLINK_NOFOLLOW) ||
                found.st_dev != opened.st_dev || found.st_ino != opened.st_ino ||
                unlinkat(up, frame->name, AT_REMOVEDIR)) break;
            frame = walk_pop(frame);
            continue;
        }
        const char *child = entry->d_name;
        if (!strcmp(child, ".") || !strcmp(child, "..")) continue;
        if (!unlinkat(fd, child, 0)) continue;
        if (errno != EISDIR) break;
        struct rf_walk *next = walk_open(frame, fd, child);
        if (!next) break;
        frame = next;
    }
    if (!frame) return 0;
    while (frame) frame = walk_pop(frame);
    return 1;
}

int64_t rf_remove_tree(int64_t path) {
    const char *s = (const char *)(intptr_t)path;
    size_t len = strlen(s), end = len;
    // A trailing slash would cause the kernel to follow the final link
    // even with O_NOFOLLOW. Resolve the parent once and pin it instead.
    while (end && s[end - 1] == '/') --end;
    if (!end) return 1;
    char *copy = strndup(s, end);
    if (!copy) return 1;
    char *slash = strrchr(copy, '/');
    const char *leaf = slash ? slash + 1 : copy;
    if (slash) *slash = 0;
    int result = 1;
    if (strcmp(leaf, ".") && strcmp(leaf, "..")) {
        const char *parent = !slash ? "." : slash == copy ? "/" : copy;
        int base = open(parent, O_PATH | O_DIRECTORY | O_CLOEXEC);
        if (base >= 0) {
            result = walk_remove(base, leaf, end != len);
            close(base);
        }
    }
    free(copy);
    return result;
}
#endif
// POSIX remove() would also remove empty directories.
int64_t rf_unlink(int64_t path) {
    return unlink((const char *)(intptr_t)path) != 0;
}
int64_t rf_rename(int64_t from, int64_t to) {
    return rename((const char *)(intptr_t)from, (const char *)(intptr_t)to) != 0;
}
int64_t rf_metadata(int64_t path, int64_t mode) {
    const char *s = (const char *)(intptr_t)path;
    struct stat info;
    if ((mode == 3 ? lstat(s, &info) : stat(s, &info)) != 0)
        return errno == ENOENT ? 0 : -1;
    switch (mode) {
        case 0: return 1;
        case 1: return !!S_ISREG(info.st_mode);
        case 2: return !!S_ISDIR(info.st_mode);
        case 3: return !!S_ISLNK(info.st_mode);
        default: abort();
    }
}
int64_t rf_metadata_error(int64_t result) { return result < 0; }
#endif

// Match stream_stdout and alloc_stream. A discarded write may be short.
static int64_t write_stream(int stream,int64_t buf, int64_t n) {
    int fd = dup(stream);
    if (fd < 0) return -2;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) {
        close(fd);
        return -2;
    }
    ssize_t written = write(fd, (const void *)(intptr_t)buf, (size_t)n);
    if (written < 0) written = errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR ? -1 : -2;
    close(fd);
    return written;
}
int64_t rf_write(int64_t buf,int64_t n) {
    return write_stream(STDOUT_FILENO,buf,n);
}
int64_t rf_write_from(int64_t stream,int64_t buf,int64_t n,int64_t off) {
    if (off < 0 || off > n) return -2;
    return write_stream((int)stream,(intptr_t)((char *)(intptr_t)buf+off),n-off);
}
int64_t rf_write_failed(int64_t result) { return result < 0; }
int64_t rf_wait_output(int64_t stream) {
    struct pollfd p = {(int)stream,POLLOUT,0};
    int rc;
    do { rc=poll(&p,1,-1); } while (rc<0 && errno==EINTR);
    return rc<0 || !(p.revents & POLLOUT);
}
#if defined(RF_FILES) || defined(RF_DIRECTORY)
// Valid userspace addresses are positive on GNU Linux x64. On failure
// return ~tag so even the first IoError is distinct from end of stream.
static int64_t rf_io_error(int code) {
    switch (code) {
    case EAGAIN: return ~RF_IO_WouldBlock;
    case ENOENT: return ~RF_IO_NotFound;
    case EACCES: case EPERM: return ~RF_IO_PermissionDenied;
    case EINVAL: return ~RF_IO_InvalidInput;
    case ENOTDIR: return ~RF_IO_NotADirectory;
    case EEXIST: return ~RF_IO_AlreadyExists;
    case ETIMEDOUT: return ~RF_IO_TimedOut;
    case EMFILE: case ENFILE: return ~RF_IO_TooManyOpenFiles;
    default: return ~RF_IO_Other;
    }
}
#endif
#ifdef RF_FILES
// A successful descriptor is encoded as an even word. Only a checked
// ownership edge may use it. The stdlib retains the write and wait loop.
// The verifier admits no nested opens. Keep the active descriptor
// reachable during a controlled exit from a growing byte view.
static int active_file = -1;
static int rf_open_fd(int64_t path, int64_t append) {
    int flags = O_WRONLY | O_CREAT | O_CLOEXEC | (append ? O_APPEND : O_TRUNC);
    if (append == 2) flags = O_RDONLY | O_CLOEXEC;
    int fd;
    do { fd = open((const char *)(intptr_t)path, flags, 0666); } while (fd < 0 && errno == EINTR);
    if (fd < 0) return -1;
    int current = fcntl(fd, F_GETFL);
    if (current < 0 || fcntl(fd, F_SETFL, current | O_NONBLOCK) < 0) {
        int error = errno;
        close(fd);
        errno = error;
        return -1;
    }
    return fd;
}
int64_t rf_file_open(int64_t path, int64_t append) {
    if (active_file >= 0) abort();
    int fd = rf_open_fd(path, append);
    if (fd < 0) return 1;
    active_file = fd;
    return (int64_t)fd * 2;
}
int64_t rf_file_close(int64_t stream) {
    // Match NativeHandle drop. Never retry close on a recycled descriptor.
    if (active_file != stream / 2) abort();
    close(active_file);
    active_file = -1;
    return 0;
}
int64_t rf_file_read(int64_t stream, int64_t ptr, int64_t n) {
    ssize_t rc;
    do { rc = read(stream / 2, (void *)(intptr_t)ptr, (size_t)n); } while (rc < 0 && errno == EINTR);
    if (rc >= 0) return rc;
    return errno == EAGAIN || errno == EWOULDBLOCK ? -1 : -2;
}
// A reader owns a frame-local guard until its checked close edge.
typedef struct Reader { struct Reader *prev; int64_t stream; } Reader;
static Reader *readers;
int64_t rf_reader_open(int64_t path, int64_t slot) {
    int fd = rf_open_fd(path, 2);
    if (fd < 0) return rf_io_error(errno);
    Reader *guard = (Reader *)(intptr_t)slot;
    guard->prev = readers;
    guard->stream = (int64_t)fd * 2;
    readers = guard;
    return guard->stream;
}
int64_t rf_reader_read(int64_t stream, int64_t ptr, int64_t n) {
    if (!readers || readers->stream != stream) abort();
    int64_t count = rf_file_read(stream, ptr, n);
    return count < 0 ? rf_io_error(errno) : count;
}
int64_t rf_reader_close(int64_t stream) {
    if (!readers || readers->stream != stream) abort();
    readers = readers->prev;
    close((int)(stream / 2));
    return 0;
}
int64_t rf_wait_read(int64_t stream) {
    struct pollfd p = {(int)(stream / 2),POLLIN,0};
    int rc;
    do { rc=poll(&p,1,-1); } while (rc<0 && errno==EINTR);
    return rc<0 || !(p.revents & (POLLIN | POLLHUP));
}
// Only borrowed stdout/stderr use negative writer words. Owned open
// descriptors stay even and nonnegative, including a reused fd 1 or 2.
int64_t rf_stream_writer(int64_t stream) {
    if (stream != STDOUT_FILENO && stream != STDERR_FILENO) abort();
    return -stream;
}
int64_t rf_file_write(int64_t stream, int64_t buf, int64_t n, int64_t off) {
    if (stream < 0) return rf_write_from(-stream, buf, n, off);
    if (off < 0 || off > n) return -2;
    ssize_t rc = write((int)(stream / 2), (const char *)(intptr_t)buf + off, n-off);
    if (rc >= 0) return rc;
    return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR ? -1 : -2;
}
int64_t rf_file_wait(int64_t stream) { return rf_wait_output(stream < 0 ? -stream : stream / 2); }
#endif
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
#ifdef RF_BLOCKS
// Only exclusive native-owner slots have this marker. They never
// participate in vector forwarding or value copies.
extern int64_t coil_bootstrap_rf_clear_blocks(int64_t);
static View native_owner;
static void *pending_block;
int64_t rf_mark_blocks(int64_t slot) {
    ((View *)(intptr_t)slot)->place = &native_owner;
    return slot;
}
int64_t rf_pending_block(int64_t ptr) {
    if (pending_block) abort();
    pending_block = (void *)(intptr_t)ptr;
    return 0;
}
int64_t rf_commit_block(int64_t ptr) {
    if (!ptr || pending_block != (void *)(intptr_t)ptr) abort();
    pending_block = NULL;
    return 0;
}
#endif
// The existing frame stack covers both normal returns and fatal exits.
// Record chains are private owner slots, never forwarded as vector views.
extern int64_t coil_bootstrap_rf_clear_records(int64_t);
static View record_owner;
int64_t rf_mark_records(int64_t slot) {
    ((View *)(intptr_t)slot)->place = &record_owner;
    return slot;
}
int64_t rf_close_view(int64_t slot) {
    if ((intptr_t)top != slot) abort();
#ifdef RF_BLOCKS
    if (top->place == &native_owner) coil_bootstrap_rf_clear_blocks(slot);
#endif
    if (top->place == &record_owner) coil_bootstrap_rf_clear_records(slot);
    else coil_bootstrap_rf_release(top->block);
    top = top->prev;
    return 0;
}
typedef struct Watch { int64_t text; struct Watch *prev; } Watch;
static Watch *watched;
#ifdef COIL_STACK_CONTEXT
// Each suspended stack owns its own chains. Transfer both heads together
// at the root/task boundary, without releasing any outstanding references.
void coil_exchange_roots(void **views, void **watches) {
    View *old_top = top;
    Watch *old_watched = watched;
    top = *views;
    watched = *watches;
    *views = old_top;
    *watches = old_watched;
}
#endif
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
#ifdef RF_SDL_OWNER
// Only synchronous, non-reentrant conversions. The normal path uses
// the original typed destructor. Only fatal exits consume this guard.
extern void SDL_free(void *);
static int64_t pending_native;
int64_t rf_arm_native(int64_t ptr) {
    if (pending_native) abort();
    pending_native = ptr;
    return 0;
}
int64_t rf_disarm_native(int64_t ptr) {
    if (pending_native != ptr) abort();
    pending_native = 0;
    return 0;
}
#endif
#ifdef RF_DIRECTORY
#include <dirent.h>
#include <errno.h>
static DIR *active_dir;
#endif
int64_t rf_exit(int64_t code) {
#ifdef RF_DIRECTORY
    if (active_dir) {
        closedir(active_dir);
        active_dir = NULL;
    }
#endif
#ifdef RF_SDL_OWNER
    if (pending_native) {
        int64_t ptr = pending_native;
        pending_native = 0;
        SDL_free((void *)(intptr_t)ptr);
    }
#endif
#ifdef RF_FILES
    while (readers) rf_reader_close(readers->stream);
    if (active_file >= 0) rf_file_close(2LL * active_file);
#endif
    while (watched) rf_unwatch(watched->text);
    while (top) rf_close_view((intptr_t)top);
    // Drain the committed prefix in source order before the final,
    // uncommitted allocation.
#ifdef RF_BLOCKS
    if (pending_block) {
        free(pending_block);
        pending_block = NULL;
    }
#endif
    drain_channels();
    exit((int)code);
}
#include <stdio.h>
#ifdef RF_WIN
#include <fcntl.h>
#include <io.h>
#endif
#ifdef RF_FLOAT_TEXT
int64_t rf_i64_text(int64_t storage, int64_t bits) {
    int n = snprintf((char *)(intptr_t)storage, 32, "%lld", (long long)bits);
    return n > 0 && n < 32 ? storage : rf_exit(1);
}
// Binary64 conversion at the libc boundary. Keep storage owned by the
// caller. The C numeric locale is unchanged by the argv adapter.
int64_t rf_f64_text(int64_t storage, int64_t bits) {
    char *start = (char *)(intptr_t)storage, *out = start;
    uint64_t magnitude = (uint64_t)bits & (UINT64_MAX >> 1);
    if (magnitude > UINT64_C(0x7ff0000000000000)) {
        strcpy(start, "NaN");
        return storage;
    }
    if (bits < 0) *out++ = '-';
    if (magnitude == UINT64_C(0x7ff0000000000000) || !magnitude) {
        strcpy(out, magnitude ? "inf" : "0.0");
        return storage;
    }
    double x;
    memcpy(&x, &magnitude, sizeof x);
    // Even the smallest subnormal has an exact decimal expansion by
    // 1074 fractional places. Try both adjacent decimal candidates as
    // binary spacing is asymmetric at powers of two. Prefer the nearer
    // one and round exact decimal ties away from zero, like hosted Debug.
    char exact[1100];
    int count = snprintf(exact, sizeof exact, "%.1074e", x);
    if (count < 1080 || count >= (int)sizeof exact || exact[1] != '.' ||
        exact[1076] != 'e') return rf_exit(1);
    int exp = atoi(exact + 1077);
    exact[1] = exact[0];
    const char *digits = exact + 1;
    uint64_t prefix = 0;
    char candidate[40];
    for (int n = 1; n <= 17; ++n) {
        prefix = prefix * 10 + (digits[n-1] - '0');
        for (int alt = 0; alt < 2; ++alt) {
            unsigned long long rounded = prefix + ((digits[n] >= '5') ^ alt);
            int len = snprintf(candidate, sizeof candidate, "%llue%d", rounded, exp + 1 - n);
            if (len < 0 || len >= (int)sizeof candidate) return rf_exit(1);
            if (strtod(candidate, NULL) != x) continue;
            int size = (int)(strchr(candidate, 'e') - candidate);
            int power = exp + size - n;
            while (size > 1 && candidate[size - 1] == '0') --size;
            // Debug uses fixed notation in [1e-4, 1e16), keeping a
            // fractional digit even for exact integers. 32 bytes suffice.
            if (power < -4 || power >= 16) {
                *out++ = candidate[0];
                if (size > 1) {
                    *out++ = '.';
                    memcpy(out, candidate + 1, size - 1);
                    out += size - 1;
                }
                int left = (int)(start + 32 - out);
                int written = snprintf(out, left, "e%d", power);
                if (written < 0 || written >= left) return rf_exit(1);
            } else {
                for (int i = 0; i <= power || i == 0; ++i)
                    *out++ = power >= 0 && i < size ? candidate[i] : '0';
                *out++ = '.';
                for (int i = power + 1; i < size || i == power + 1; ++i)
                    *out++ = i >= 0 && i < size ? candidate[i] : '0';
                *out = 0;
            }
            return storage;
        }
    }
    return rf_exit(1);
}
#endif
int64_t rf_report_panic(int64_t line) {
#ifdef RF_WIN
    // Terminal diagnostic. Preserve the hosted LF on redirected stderr.
    _setmode(_fileno(stderr), _O_BINARY);
#endif
    fprintf(stderr, "%s\n", (const char *)(intptr_t)line);
    return rf_exit(1);
}
#ifdef RF_CHANNELS
#ifdef RF_STATIC_SAMPLES
extern int64_t rf_get_word(int64_t);
extern int64_t rf_set_word(int64_t, int64_t);
#endif
// Strict channels are sequential. Dynamic blocks are retained by the
// caller's view. Static words continue through the atomic word adapter.
int64_t rf_sample(int64_t token, int64_t i, int64_t format, int64_t write, int64_t bits) {
    int64_t *p = token < 0 ? (int64_t *)(intptr_t)(-token) : NULL;
    int64_t n = p ? p[1] : token >> 32;
    if ((uint64_t)i >= (uint64_t)n) {
        char line[1024];
        snprintf(line, sizeof line, (const char *)(intptr_t)format, (long long)i, (long long)n);
        return rf_report_panic((intptr_t)line);
    }
    if (p) {
        if (!write) return p[4+i];
        p[4+i] = bits;
        return 0;
    }
#ifdef RF_STATIC_SAMPLES
    int64_t at = (uint32_t)token + i;
    return write ? rf_set_word(at, bits) : rf_get_word(at);
#else
    abort();
#endif
}
#endif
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
int64_t rf_string_items(int64_t id) { return view(id)->length ? rf_items(id) : 0; }
// Empty mutable slices get separate, non-dangling call-local storage.
int64_t rf_writable(int64_t id, int64_t scratch) {
    return view(id)->length ? rf_items(id) : scratch;
}
int64_t rf_checked_length(int64_t id, int64_t message) {
    int64_t n = view(id)->length;
    return n > 0 ? n : rf_report_panic(message);
}
int64_t rf_view_word(int64_t id, int64_t i, int64_t message) {
    if ((uint64_t)i >= view(id)->length) return rf_report_panic(message);
    int64_t word;
    memcpy(&word, (const uint8_t *)(intptr_t)rf_items(id) + 8 * i, sizeof word);
    return word;
}
int64_t rf_view_byte(int64_t id, int64_t i, int64_t message) {
    if ((uint64_t)i >= view(id)->length) return rf_report_panic(message);
    return ((const uint8_t *)(intptr_t)rf_items(id))[i];
}
#ifdef RF_CHILD
#include <spawn.h>
#include <sys/wait.h>
extern char **environ;
// Only default inherited streams, environment and directory. argv is a
// separate null-terminated snapshot. No command line or shell is involved.
int64_t rf_child_start(int64_t name, int64_t args, int64_t env, int64_t removed,
                       int64_t dir, int64_t flags) {
    if (flags || rf_view_length(env) || rf_view_length(removed) ||
        *(const char *)(intptr_t)dir) return 1;
    size_t n = rf_view_length(args);
    if (n > SIZE_MAX / sizeof(char *) - 2) return 1;
    char **argv = malloc((n+2)*sizeof *argv);
    if (!argv) return 1;
    argv[0] = (char *)(intptr_t)name;
    if (n) memcpy(argv+1, (void *)(intptr_t)rf_items(args), n*sizeof *argv);
    argv[n+1] = NULL;
    pid_t child;
    posix_spawnattr_t attr;
    int err = posix_spawnattr_init(&attr);
    if (!err) {
        // Rust's Unix Command restores the default SIGPIPE disposition.
        sigset_t defaults;
        sigemptyset(&defaults);
        sigaddset(&defaults, SIGPIPE);
        err = posix_spawnattr_setsigdefault(&attr, &defaults);
        if (!err) err = posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETSIGDEF);
        if (!err) err = posix_spawnp(&child, argv[0], NULL, &attr, argv, environ);
        posix_spawnattr_destroy(&attr);
    }
    free(argv);
    return err ? 1 : (int64_t)child * 2;
}
// A successful start has exactly one immediate wait. Reaping also releases
// the native resource. The odd start result is never passed to waitpid.
int64_t rf_child_wait(int64_t handle) {
    if (handle <= 0 || (handle & 1)) return -1;
    int status;
    pid_t got;
    do { got = waitpid((pid_t)(handle / 2), &status, 0); } while (got < 0 && errno == EINTR);
    if (got < 0) return -1;
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return -1;
}
int64_t rf_child_failed(int64_t code) { return code < 0; }
#endif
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
// The text profile rejects embedded NUL. Normalize libc's unsigned-byte
// ordering to the three values used by Coil string_compare.
int64_t rf_compare(int64_t a, int64_t b) {
    int order = strcmp((const char *)(intptr_t)a, (const char *)(intptr_t)b);
    return (order > 0) - (order < 0);
}
int64_t rf_equal(int64_t a, int64_t b) {
    return rf_compare(a, b) == 0;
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
// Only scalar slots of compiler-checked exclusive stack records.
int64_t rf_set_lane(int64_t ptr, int64_t index, int64_t value) {
    uint64_t *data = (uint64_t *)(intptr_t)ptr;
    if ((uint64_t)index >= data[0] || data[1] != 1) abort();
    data[2 + index] = (uint64_t)value;
    return 0;
}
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
#ifdef RF_PROCESS
// The compiler accepts only matches that discard EnvError. One denotes
// that edge. Zero denotes allocator failure, never a successful pointer.
extern int64_t coil_bootstrap_rf_slice(int64_t, int64_t, int64_t);
static int64_t copy_process_text(const char *s) {
    return coil_bootstrap_rf_slice((intptr_t)s, 0, INT64_MAX);
}
#ifdef RF_WIN
static int64_t process_text(const wchar_t *key) {
    DWORD capacity = key ? GetEnvironmentVariableW(key, NULL, 0)
                         : GetCurrentDirectoryW(0, NULL);
    if (!capacity) {
        if (key && GetLastError() == ERROR_SUCCESS) return copy_process_text("");
        return 1;
    }
    wchar_t *wide = malloc((size_t)capacity * sizeof *wide);
    if (!wide) return 0;
    DWORD n = key ? GetEnvironmentVariableW(key, wide, capacity)
                  : GetCurrentDirectoryW(capacity, wide);
    int64_t result = 1;
    if (n && n < capacity) {
        // Same conversion as argv. Only cwd permits replacement characters.
        DWORD flags = key ? WC_ERR_INVALID_CHARS : 0;
        int size = WideCharToMultiByte(CP_UTF8, flags, wide, -1, NULL, 0, NULL, NULL);
        if (size) {
            char *buf = malloc((size_t)size);
            if (!buf) result = 0;
            else if (WideCharToMultiByte(CP_UTF8, flags, wide, -1, buf, size, NULL, NULL))
                result = copy_process_text(buf);
            free(buf);
        }
    }
    free(wide);
    return result;
}
static int64_t variable(const char *name) {
    int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, name, -1, NULL, 0);
    if (!n) return 1;
    wchar_t *key = malloc((size_t)n * sizeof *key);
    if (!key) return 0;
    int64_t result = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, name, -1, key, n)
                     ? process_text(key) : 1;
    free(key);
    return result;
}
#else
// Return the size of the valid scalar or the negated length of the
// maximal ill-formed prefix. Never consume the next valid leading byte.
static int utf8_prefix(const unsigned char *p) {
    unsigned c = p[0];
    if (c < 128) return 1;
    if (c < 0xc2 || c > 0xf4) return -1;
    if (p[1] < (c == 0xe0 ? 0xa0 : c == 0xf0 ? 0x90 : 0x80) ||
        p[1] > (c == 0xed ? 0x9f : c == 0xf4 ? 0x8f : 0xbf)) return -1;
    if (c < 0xe0) return 2;
    if ((p[2] & 0xc0) != 0x80) return -2;
    if (c < 0xf0) return 3;
    return (p[3] & 0xc0) == 0x80 ? 4 : -3;
}
#ifdef RF_FILES
// The caller supplied a private copy with one trailing zero. utf8_prefix
// never reads past a non-continuation byte.
int64_t rf_valid_text(int64_t ptr, int64_t len) {
    const unsigned char *s=(const unsigned char *)(intptr_t)ptr;
    int nul=0;
    for (int64_t offset=0; offset<len;) {
        if (!s[offset]) nul=1;
        int n=utf8_prefix(s+offset);
        if (n<0) return 0;
        offset+=n;
    }
    return nul ? -1 : 1;
}
#endif
static int64_t variable(const char *name) {
    const char *value = getenv(name);
    if (!value) return 1;
    for (const unsigned char *p = (const unsigned char *)value; *p;) {
        int n = utf8_prefix(p);
        if (n < 0) return 1;
        p += n;
    }
    return copy_process_text(value);
}
// Match the hosted C-string boundary, copying before the next call.
// A null pointer cannot be used as a strict, non-null text value.
int64_t rf_copy_cstr(int64_t ptr) {
    const char *path=(const char *)(intptr_t)ptr;
    if (!path) return 0;
    size_t len = strlen(path);
    char *buf = len <= (SIZE_MAX-1)/3 ? malloc(3*len+1) : NULL;
    if (!buf) return 0;
    char *out = buf;
    for (const unsigned char *p = (const unsigned char *)path; *p;) {
        int n = utf8_prefix(p);
        if (n < 0) { memcpy(out, "\xef\xbf\xbd", 3); out += 3; p -= n; }
        else { memcpy(out, p, n); out += n; p += n; }
    }
    *out = 0;
    int64_t result = copy_process_text(buf);
    free(buf);
    return result;
}
#ifdef RF_DIRECTORY
// Strict single-threaded calls never yield or reenter while a DIR is open.
int64_t rf_dir_open(int64_t path) {
    if (active_dir) abort();
    active_dir = opendir((const char *)(intptr_t)path);
    return active_dir ? (intptr_t)active_dir : rf_io_error(errno);
}
int64_t rf_dir_next(int64_t cursor) {
    if (!active_dir || (intptr_t)active_dir != cursor) abort();
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(active_dir);
        if (!entry) {
            int64_t failed = errno ? rf_io_error(errno) : 0;
            closedir(active_dir);
            active_dir = NULL;
            return failed;
        }
        const char *name = entry->d_name;
        if (!strcmp(name, ".") || !strcmp(name, "..")) continue;
        int64_t text = rf_copy_cstr((intptr_t)name);
        if (!text) return rf_exit(1);
        return text;
    }
}
static int compare_names(const void *a, const void *b) {
    intptr_t x, y;
    memcpy(&x, a, sizeof x);
    memcpy(&y, b, sizeof y);
    return (int)rf_compare(x, y);
}
int64_t rf_dir_sort(int64_t slot) {
    qsort((void *)(intptr_t)rf_items(slot), view(slot)->length, sizeof(intptr_t), compare_names);
    return 0;
}
#endif
#if defined(RF_GNU) && defined(RF_METADATA)
int64_t rf_realpath(int64_t name) {
    char *path = realpath((const char *)(intptr_t)name, NULL);
    if (!path) return 1;
    int64_t result = rf_copy_cstr((intptr_t)path);
    free(path);
    return rf_require(result);
}
#endif
static int64_t process_text(void *unused) {
    (void)unused;
    char *path;
    for (size_t cap = 256;; cap *= 2) {
        path = malloc(cap);
        if (!path) return 0;
        if (getcwd(path, cap)) break;
        int err = errno;
        free(path);
        if (err != ERANGE || cap > SIZE_MAX/2) return 1;
    }
    int64_t result = rf_copy_cstr((intptr_t)path);
    free(path);
    return result;
}
#endif
int64_t rf_cwd(int64_t unused) {
    (void)unused;
    return rf_require(process_text(NULL));
}
int64_t rf_var(int64_t key) {
    const char *name = (const char *)(intptr_t)key;
    if (!*name || strchr(name, '=')) return 1;
    return rf_require(variable(name));
}
#endif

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
#ifdef RF_STRING_HASH
    if (!configured_seed(getenv("COIL_HASH_SEED")) &&
        getentropy(&process_seed, sizeof process_seed) != 0) return 1;
#endif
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
    drain_channels();
    return 0;
}
