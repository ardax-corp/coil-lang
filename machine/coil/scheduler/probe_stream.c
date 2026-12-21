// Test-only GNU ld wrappers for the stream probe. Keep the real sockets,
// driver poll and generated vector cleanup calls in the test.
#include <assert.h>
#include <errno.h>
#include <poll.h>
#include <stdint.h>
#include <sys/socket.h>

extern int64_t context_self(void);
extern int __real_socketpair(int, int, int, int *);
extern int __real_close(int);
extern int __real_poll(struct pollfd *, nfds_t, int);
extern ssize_t __real_recv(int, void *, size_t, int);
extern int64_t __real_rf_open_view(int64_t);
extern int64_t __real_rf_close_view(int64_t);

static int live[1024], pairs, closed, interrupted, polls, blocked, partial, eof;
static struct { int64_t slot, owner; int parked; } views[128];
static int dropped;

int __wrap_socketpair(int domain, int kind, int protocol, int *fds) {
    int rc = __real_socketpair(domain, kind, protocol, fds);
    if (rc == 0) {
        for (int i = 0; i < 2; ++i) {
            assert((unsigned)fds[i] < 1024 && live[fds[i]] == 0);
            live[fds[i]] = 1;
        }
        pairs++;
    }
    return rc;
}

int __wrap_close(int fd) {
    int rc = __real_close(fd);
    if ((unsigned)fd < 1024 && live[fd]) {
        assert(rc == 0);
        live[fd] = 0;
        closed++;
    }
    return rc;
}

int64_t __wrap_rf_open_view(int64_t slot) {
    for (int i = 0; i < 128; ++i) {
        if (!views[i].slot) {
            views[i].slot = slot;
            views[i].owner = context_self();
            return __real_rf_open_view(slot);
        }
    }
    __builtin_trap();
}

int64_t __wrap_rf_close_view(int64_t slot) {
    for (int i = 0; i < 128; ++i) {
        if (views[i].slot == slot) {
            assert(views[i].owner == context_self());
            dropped += views[i].parked;
            views[i].slot = views[i].parked = 0;
            return __real_rf_close_view(slot);
        }
    }
    __builtin_trap();
}

int __wrap_poll(struct pollfd *fds, nfds_t count, int timeout) {
    if (count && (fds[0].events & POLLIN)) {
        assert(!context_self());
        if (++polls == 1) {
            errno = EINTR;
            return -1;
        }
    }
    return __real_poll(fds, count, timeout);
}

ssize_t __wrap_recv(int fd, void *p, size_t n, int flags) {
    int64_t task = context_self();
    assert(task && (flags & MSG_DONTWAIT) && n && n <= 4096);
    if (!interrupted) {
        interrupted = 1;
        errno = EINTR;
        return -1;
    }
    ssize_t got = __real_recv(fd, p, n, flags);
    if (got < 0 && errno == EAGAIN) {
        blocked++;
        for (int i = 0; i < 128; ++i)
            if (views[i].slot && views[i].owner == task) views[i].parked = 1;
    }
    partial += got > 0 && (size_t)got < n;
    eof += got == 0;
    return got;
}

__attribute__((destructor)) static void check_stream(void) {
    assert(pairs == 7 && closed == pairs * 2);
    assert(interrupted && polls >= 2 && blocked >= 6 && partial >= 4 && eof >= 6);
    assert(dropped >= 8);
    for (int i = 0; i < 128; ++i) assert(!views[i].slot);
}
