/* coil_platform.h: what the runtime written in Coil needs from a system
 * it has no layer of its own for (docs/internals/platform-layer.md).
 *
 * `coil package --target FILE.toml --emit obj|lib` writes this header
 * beside its output when the file's `os_name` is not one the runtime knows.
 * The port implements every function below, in C or anything that links
 * as C, and links them with the object or library. Besides them the
 * runtime calls only what every C library has: malloc, calloc, realloc,
 * free, memcpy, memmove, memset, memcmp, strcmp, fmod, pow, abort, exit
 * and atexit.
 *
 * Files, sockets, processes, signals and the terminal are not part of the
 * table: on such a target they fail with ENOSYS (38), and standard input
 * reads as empty.
 *
 * Error numbers are Linux's: 0 for success, 110 (ETIMEDOUT) when a timed
 * wait passed its deadline, 11 (EAGAIN) or 12 (ENOMEM) when there is no
 * room. Every function may be called from any thread the runtime runs on,
 * including threads it started with coil_platform_thread_start. */
#ifndef COIL_PLATFORM_H
#define COIL_PLATFORM_H

#include <stdint.h>
#include <stddef.h>

/* The version of this table; a new function or a change of one raises it. */
#define COIL_PLATFORM_VERSION 1

#ifdef __cplusplus
extern "C" {
#endif

/* ---- Memory -------------------------------------------------------- */

/* `n` bytes (a multiple of the page size) of zeroed, readable and
 * writable memory, aligned to the page size; NULL when there is none.
 * The runtime may later give back any page-aligned part of it with
 * coil_platform_unmap, not only the whole. */
void *coil_platform_map(int64_t n);

/* Give back `n` bytes at `at`, part of what coil_platform_map returned. */
int coil_platform_unmap(void *at, int64_t n);

/* Change the access of `n` bytes at `at`: COIL_PLATFORM_READ and
 * COIL_PLATFORM_WRITE or'ed, or 0 for none (a guard page: touching it
 * faults). */
#define COIL_PLATFORM_READ 1
#define COIL_PLATFORM_WRITE 2
int coil_platform_protect(void *at, int64_t n, int access);

/* The page size, in bytes: a power of two, at least 4096. */
int64_t coil_platform_page_size(void);

/* ---- Threads ------------------------------------------------------- */

/* How many threads can run at once (at least 1). */
int64_t coil_platform_cpus(void);

/* Start a thread that runs `start(arg)`. `stack` is memory the runtime
 * mapped for it (`size` bytes from its lowest address, the lowest page a
 * guard), or NULL for a stack of the platform's own of `size` bytes, or
 * of its default size when `size` is 0. A detached thread is never
 * joined. Writes the thread's id to `id` before `start` can run. */
int coil_platform_thread_start(void *(*start)(void *), void *arg, void *stack, int64_t size, int detached, uint64_t *id);

/* Wait until the thread `id` (not detached) has returned. */
int coil_platform_thread_join(uint64_t id);

/* The calling thread's id, as coil_platform_thread_start wrote it for a
 * thread it started. Ids of live threads differ. */
uint64_t coil_platform_thread_self(void);

/* Let another thread run. */
void coil_platform_yield(void);

/* The calling thread's stack: its lowest address to `lo`, its size to
 * `size`. The runtime reads the stack between them for references. */
int coil_platform_stack(void **lo, int64_t *size);

/* ---- Locks and conditions ------------------------------------------ */

/* A lock and a condition each live in 64 bytes of the runtime's memory,
 * aligned to 8. A platform whose own take more room keeps a pointer to
 * them there. */
#define COIL_PLATFORM_LOCK_BYTES 64
int coil_platform_lock_init(void *lock);
int coil_platform_lock(void *lock);
int coil_platform_unlock(void *lock);
int coil_platform_lock_destroy(void *lock);

int coil_platform_cond_init(void *cond);

/* Unlock `lock`, wait for a signal, and lock it again. `deadline` is
 * nanoseconds on the wall clock (coil_platform_clock(1)), or -1 for no
 * deadline: past it, return 110. A wait may also end with no signal. */
int coil_platform_cond_wait(void *cond, void *lock, int64_t deadline);

/* Wake one waiter, or every waiter when `all` is not 0. */
int coil_platform_cond_signal(void *cond, int all);
int coil_platform_cond_destroy(void *cond);

/* ---- Thread-local values ------------------------------------------- */

/* A key whose value is per thread, NULL at first in each. When a thread
 * whose value is not NULL ends, `drop` (when not NULL) runs on it with the
 * value. */
int coil_platform_key_create(uint32_t *key, void (*drop)(void *));
int coil_platform_key_delete(uint32_t key);
void *coil_platform_key_get(uint32_t key);
int coil_platform_key_set(uint32_t key, void *value);

/* ---- Time ---------------------------------------------------------- */

/* Nanoseconds: on a clock that never goes back (`which` 0), or since
 * 1970 on the wall clock (`which` 1). */
int64_t coil_platform_clock(int which);

/* Sleep at least `ns` nanoseconds. */
void coil_platform_sleep(int64_t ns);

/* ---- Output and the rest ------------------------------------------- */

/* Write `n` bytes to standard output (`fd` 1) or standard error (2):
 * how many were written, or -1. */
int64_t coil_platform_write(int fd, const void *p, int64_t n);

/* `n` random bytes, good for seeding hashes. */
int coil_platform_random(void *p, int64_t n);

/* The calling thread's error number (it may be the C library's errno). */
int *coil_platform_errno(void);

/* Where the environment is: the address of a variable that holds what
 * POSIX's `environ` does (NULL-terminated "NAME=value" strings). The
 * variable may hold NULL, for none. */
char ***coil_platform_environ(void);

#ifdef __cplusplus
}
#endif

#endif
