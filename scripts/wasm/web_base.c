// What a program packaged for wasm32-unknown-emscripten is added to: the
// WASI preview 1 functions the runtime written in Coil calls
// (`coil_wasi_<name>`, coil-wasm/src/coil_rt.rs), over Emscripten's C
// library and file system, which import only some of them; memory from the
// C library's `sbrk`, which tells Emscripten's JavaScript when it grew; and
// `main`'s arguments. scripts/wasm/build_web_base.sh links it into the
// target's kit; docs/internals/wasm.md, "Emscripten".
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <wasi/api.h>

#define EXPORT(name) __attribute__((export_name(#name), used)) name

// Emscripten's `errno` values are WASI's.
#define CHECK(call) ((call) < 0 ? errno : 0)

static int args_n;
static char **args;

// Packaging makes `main` the program's: it gives its arguments here.
void EXPORT(coil_web_args)(int argc, char **argv) {
  args_n = argc;
  args = argv;
}

// Emscripten's JavaScript prints whole lines: a last one without its
// newline goes out at the end, and when the page gets control back.
void EXPORT(coil_web_flush)(void) {
  fflush(NULL);
  fsync(1);
  fsync(2);
}

void EXPORT(coil_web_exit)(int code) {
  coil_web_flush();
  exit(code);
}

// A program that is linked with this as an object has its own.
__attribute__((weak)) int main(int argc, char **argv) {
  coil_web_args(argc, argv);
  return 0;
}

#ifdef __EMSCRIPTEN_PTHREADS__
#include <emscripten/threading.h>
#include <math.h>
#include <pthread.h>

// A thread of the runtime's: `run`, the program's, switches to the stack in
// block `b`, so this one is small. 0, or an error below 0.
int EXPORT(coil_web_spawn)(void *(*run)(void *), void *b) {
  pthread_t id;
  pthread_attr_t a;
  pthread_attr_init(&a);
  pthread_attr_setstacksize(&a, 65536);
  pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
  int e = pthread_create(&id, &a, run, b);
  pthread_attr_destroy(&a);
  return -e;
}

// `memory.atomic.wait32` and `notify`, which also do on the page's thread.
int EXPORT(coil_web_wait)(volatile void *at, uint32_t was, int64_t ns) {
  int r = emscripten_futex_wait(at, was, ns < 0 ? INFINITY : ns / 1e6);
  return r == -ETIMEDOUT ? 2 : r == -EWOULDBLOCK;
}

int EXPORT(coil_web_notify)(volatile void *at, int n) { return emscripten_futex_wake(at, n); }

// Where the stack of the page's thread ends, from the linker.
extern char __stack_low;

void *EXPORT(coil_web_stack_low)(void) { return &__stack_low; }
#endif

// The first byte past what was ever taken: from there memory is zero.
static uintptr_t top;

// A constructor, so the module has a function that runs them, which
// packaging puts `coil_web_reserve` in front of: before anything allocates.
__attribute__((constructor)) static void setup(void) {
  if (!top) top = (uintptr_t)sbrk(0);
}

// Packaging put the program's data at the end of the initial memory, up to
// `end`: the C library's heap goes on past it.
void EXPORT(coil_web_reserve)(uintptr_t end) {
  uintptr_t at = (uintptr_t)sbrk(0);
  if (at < end) sbrk((intptr_t)(end - at));
  top = end;
}

// `n` fresh bytes of zeros aligned to `align`, or 0.
uintptr_t EXPORT(coil_web_pages)(uint32_t n, uint32_t align) {
  if (n > INTPTR_MAX - align) return 0;
#ifdef __EMSCRIPTEN_PTHREADS__
  // Another thread may take some at the same time. The C library gives
  // nothing back (`MORECORE_CANNOT_TRIM`), so this is fresh.
  uintptr_t got = (uintptr_t)sbrk((intptr_t)(n + align));
  return got == (uintptr_t)-1 ? 0 : got + (align - got % align) % align;
#endif
  uintptr_t at = (uintptr_t)sbrk(0);
  uintptr_t skip = (align - at % align) % align;
  void *p = sbrk((intptr_t)(skip + n));
  if (p == (void *)-1) return 0;
  // The C library may have given back what it once wrote.
  if (at < top) memset((void *)at, 0, (top < at + skip + n ? top : at + skip + n) - at);
  if (top < at + skip + n) top = at + skip + n;
  return at + skip;
}

int EXPORT(coil_wasi_args_sizes_get)(uint32_t *n, uint32_t *bytes) {
  *n = (uint32_t)args_n;
  *bytes = 0;
  for (int i = 0; i < args_n; i++) *bytes += strlen(args[i]) + 1;
  return 0;
}

int EXPORT(coil_wasi_args_get)(char **argv, char *buf) {
  for (int i = 0; i < args_n; i++) {
    argv[i] = buf;
    buf = stpcpy(buf, args[i]) + 1;
  }
  return 0;
}

int EXPORT(coil_wasi_environ_sizes_get)(uint32_t *n, uint32_t *bytes) {
  return __wasi_environ_sizes_get((__wasi_size_t *)n, (__wasi_size_t *)bytes);
}

int EXPORT(coil_wasi_environ_get)(uint8_t **env, uint8_t *buf) { return __wasi_environ_get(env, buf); }

int EXPORT(coil_wasi_clock_time_get)(int id, uint64_t precision, uint64_t *out) {
  struct timespec t;
  if (clock_gettime(id, &t) < 0) return errno;
  *out = (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
  return 0;
}

int EXPORT(coil_wasi_random_get)(uint8_t *buf, uint32_t n) {
  // `getentropy` gives at most 256 bytes a call.
  for (uint32_t i = 0; i < n; i += 256) {
    if (getentropy(buf + i, n - i < 256 ? n - i : 256) < 0) return errno;
  }
  return 0;
}

// The runtime waits on one clock subscription at a time: its length is at
// 24. Without threads this keeps the page's thread busy until then.
int EXPORT(coil_wasi_poll_oneoff)(const char *subs, char *events, uint32_t n, uint32_t *out) {
  uint64_t ns;
  memcpy(&ns, subs + 24, 8);
  struct timespec t = {ns / 1000000000, ns % 1000000000};
  *out = n;
  return CHECK(nanosleep(&t, NULL));
}

int EXPORT(coil_wasi_sched_yield)(void) { return 0; }

void EXPORT(coil_wasi_proc_exit)(int code) {
  coil_web_flush();
  _exit(code);
}

int EXPORT(coil_wasi_fd_write)(int fd, const __wasi_ciovec_t *v, uint32_t n, uint32_t *out) {
  return __wasi_fd_write(fd, v, n, (__wasi_size_t *)out);
}

int EXPORT(coil_wasi_fd_read)(int fd, const __wasi_iovec_t *v, uint32_t n, uint32_t *out) {
  return __wasi_fd_read(fd, v, n, (__wasi_size_t *)out);
}

int EXPORT(coil_wasi_fd_close)(int fd) { return __wasi_fd_close(fd); }

int EXPORT(coil_wasi_fd_seek)(int fd, int64_t by, int whence, uint64_t *out) {
  // Emscripten's numbers for `whence` are C's, which are WASI's.
  off_t at = lseek(fd, by, whence);
  if (at < 0) return errno;
  *out = at;
  return 0;
}

static uint8_t file_type(mode_t m) {
  if (S_ISREG(m)) return 4;
  if (S_ISDIR(m)) return 3;
  if (S_ISCHR(m)) return 2;
  if (S_ISLNK(m)) return 7;
  if (S_ISBLK(m)) return 1;
  return 0;
}

// The rights WASI adds are all there: Emscripten's file system has modes.
int EXPORT(coil_wasi_fd_fdstat_get)(int fd, uint8_t *out) {
  struct stat st;
  memset(out, 0, 24);
  memset(out + 8, 0xff, 16);
  if (fstat(fd, &st) == 0) {
    out[0] = file_type(st.st_mode);
    // A file that is no terminal is no character device to the runtime.
    if (out[0] == 2 && !isatty(fd)) out[0] = 0;
    return 0;
  }
  // The directories below.
  return fd == 3 || fd == 4 ? 0 : errno;
}

static int put_stat(const struct stat *st, char *out) {
  uint64_t w[8] = {st->st_dev, st->st_ino, file_type(st->st_mode), st->st_nlink, st->st_size,
                   (uint64_t)st->st_atim.tv_sec * 1000000000 + st->st_atim.tv_nsec,
                   (uint64_t)st->st_mtim.tv_sec * 1000000000 + st->st_mtim.tv_nsec,
                   (uint64_t)st->st_ctim.tv_sec * 1000000000 + st->st_ctim.tv_nsec};
  memcpy(out, w, 64);
  return 0;
}

int EXPORT(coil_wasi_fd_filestat_get)(int fd, char *out) {
  struct stat st;
  return fstat(fd, &st) < 0 ? errno : put_stat(&st, out);
}

// The runtime opens paths under directories the host opened: 3 is the root
// and 4 the current directory. They are names here, no descriptors.
int EXPORT(coil_wasi_fd_prestat_get)(int fd, uint32_t *out) {
  if (fd != 3 && fd != 4) return EBADF;
  out[0] = 0;
  out[1] = 1;
  return 0;
}

int EXPORT(coil_wasi_fd_prestat_dir_name)(int fd, char *path, uint32_t n) {
  if (n < 1) return ENAMETOOLONG;
  path[0] = fd == 3 ? '/' : '.';
  return 0;
}

// `path` of `n` bytes under directory `dir` as a C string in `out`.
static int path_of(char out[PATH_MAX], int dir, const char *path, uint32_t n) {
  if (n + 2 > PATH_MAX) return ENAMETOOLONG;
  char *at = out;
  if (dir == 3) *at++ = '/';
  memcpy(at, path, n);
  at[n] = 0;
  return 0;
}

#define PATH(name, dir, path, n)               \
  char name[PATH_MAX];                         \
  do {                                         \
    int bad = path_of(name, dir, path, n);     \
    if (bad) return bad;                       \
  } while (0)

int EXPORT(coil_wasi_path_open)(int dir, int follow, const char *path, uint32_t n, int oflags, uint64_t base,
                                uint64_t inheriting, int fdflags, int *out) {
  PATH(p, dir, path, n);
  int reads = (base & 2) != 0, writes = (base & 64) != 0;
  int flags = writes ? (reads ? O_RDWR : O_WRONLY) : O_RDONLY;
  if (oflags & 1) flags |= O_CREAT;
  if (oflags & 2) flags |= O_DIRECTORY;
  if (oflags & 4) flags |= O_EXCL;
  if (oflags & 8) flags |= O_TRUNC;
  if (fdflags & 1) flags |= O_APPEND;
  if (!(follow & 1)) flags |= O_NOFOLLOW;
  int fd = open(p, flags, 0666);
  if (fd < 0) return errno;
  *out = fd;
  return 0;
}

int EXPORT(coil_wasi_path_filestat_get)(int dir, int follow, const char *path, uint32_t n, char *out) {
  PATH(p, dir, path, n);
  struct stat st;
  return (follow & 1 ? stat(p, &st) : lstat(p, &st)) < 0 ? errno : put_stat(&st, out);
}

int EXPORT(coil_wasi_path_create_directory)(int dir, const char *path, uint32_t n) {
  PATH(p, dir, path, n);
  return CHECK(mkdir(p, 0777));
}

int EXPORT(coil_wasi_path_remove_directory)(int dir, const char *path, uint32_t n) {
  PATH(p, dir, path, n);
  return CHECK(rmdir(p));
}

int EXPORT(coil_wasi_path_unlink_file)(int dir, const char *path, uint32_t n) {
  PATH(p, dir, path, n);
  return CHECK(unlink(p));
}

int EXPORT(coil_wasi_path_rename)(int dir, const char *path, uint32_t n, int to_dir, const char *to, uint32_t to_n) {
  PATH(p, dir, path, n);
  PATH(q, to_dir, to, to_n);
  return CHECK(rename(p, q));
}

int EXPORT(coil_wasi_path_symlink)(const char *target, uint32_t n, int dir, const char *path, uint32_t path_n) {
  PATH(t, 4, target, n);
  PATH(p, dir, path, path_n);
  return CHECK(symlink(t, p));
}

int EXPORT(coil_wasi_path_readlink)(int dir, const char *path, uint32_t n, char *buf, uint32_t room, uint32_t *out) {
  PATH(p, dir, path, n);
  ssize_t got = readlink(p, buf, room);
  if (got < 0) return errno;
  *out = got;
  return 0;
}

// The entries from `cookie` on, each WASI's 24 bytes and the name, as many
// as `room` has bytes for (the last one cut short).
int EXPORT(coil_wasi_fd_readdir)(int fd, char *buf, uint32_t room, uint64_t cookie, uint32_t *out) {
  int own = dup(fd);
  DIR *d = own < 0 ? NULL : fdopendir(own);
  if (!d) {
    int e = errno;
    if (own >= 0) close(own);
    return e;
  }
  rewinddir(d);
  uint32_t used = 0;
  uint64_t at = 0;
  struct dirent *e;
  while (used < room && (e = readdir(d))) {
    if (at++ < cookie) continue;
    uint32_t n = strlen(e->d_name);
    uint8_t type = e->d_type == DT_DIR ? 3 : e->d_type == DT_REG ? 4 : e->d_type == DT_LNK ? 7 : e->d_type == DT_CHR ? 2 : 0;
    char head[24] = {0};
    uint64_t ino = e->d_ino;
    memcpy(head, &at, 8);
    memcpy(head + 8, &ino, 8);
    memcpy(head + 16, &n, 4);
    head[20] = type;
    uint32_t left = room - used;
    memcpy(buf + used, head, left < 24 ? left : 24);
    if (left > 24) memcpy(buf + used + 24, e->d_name, n < left - 24 ? n : left - 24);
    used += 24 + n < left ? 24 + n : left;
  }
  closedir(d);
  *out = used;
  return 0;
}
