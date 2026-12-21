// Test-only TCP peer and GNU ld observations. No threads or external hosts.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdint.h>
#include <sys/socket.h>
#include <unistd.h>

extern int __real_socket(int, int, int);
extern int __real_connect(int, const struct sockaddr *, socklen_t);
extern int __real_getsockopt(int, int, int, void *, socklen_t *);
extern int __real_poll(struct pollfd *, nfds_t, int);
extern ssize_t __real_send(int, const void *, size_t, int);
extern int __real_close(int);
extern int64_t context_self(void);

static int listener = -1, peer = -1, client = -1, scenario, received;
static int opened, closed, pending, refused, connected, partial, blocked, delayed;

int64_t probe_start(int64_t mode) {
    assert(listener < 0 && peer < 0 && client < 0);
    scenario = mode;
    received = 0;
    listener = __real_socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    assert(listener >= 0);
    int size = 4096;
    assert(!setsockopt(listener, SOL_SOCKET, SO_RCVBUF, &size, sizeof size));
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    assert(!bind(listener, (struct sockaddr *)&addr, sizeof addr));
    socklen_t len = sizeof addr;
    assert(!getsockname(listener, (struct sockaddr *)&addr, &len));
    // A bound, non-listening port gives a real refusal without a port race.
    if (mode != 1) assert(!listen(listener, 1));
    return ntohs(addr.sin_port);
}

int64_t probe_drain(void) {
    if (peer < 0) {
        peer = accept4(listener, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
        assert(peer >= 0);
    }
    unsigned char bytes[8192];
    for (;;) {
        ssize_t n = recv(peer, bytes, sizeof bytes, MSG_DONTWAIT);
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && errno == EAGAIN) return received;
        assert(n > 0);
        for (ssize_t i = 0; i < n; i++) {
            assert(bytes[i] == received % 251);
            received++;
        }
    }
}

int64_t probe_finish(void) {
    assert(client < 0);
    if (peer >= 0) assert(!__real_close(peer));
    assert(!__real_close(listener));
    listener = peer = -1;
    return 0;
}

int __wrap_socket(int domain, int type, int protocol) {
    assert(context_self() && client < 0 && domain == AF_INET);
    assert((type & SOCK_NONBLOCK) && (type & SOCK_CLOEXEC));
    client = __real_socket(domain, type, protocol);
    int size = 4096;
    assert(client >= 0 && !setsockopt(client, SOL_SOCKET, SO_SNDBUF, &size, sizeof size));
    opened++;
    return client;
}

int __wrap_connect(int fd, const struct sockaddr *addr, socklen_t len) {
    assert(fd == client);
    int rc = __real_connect(fd, addr, len);
    if (rc == -1 && errno == EINPROGRESS) pending++;
    return rc;
}

int __wrap_poll(struct pollfd *fds, nfds_t n, int ms) {
    // Withhold readiness for the deadline case only. The clock and timer are real.
    if (scenario == 3 && n && fds[0].fd == client) {
        assert(!context_self() && (fds[0].events & POLLOUT) && ms >= 0 && ms <= 5);
        delayed++;
        return __real_poll(NULL, 0, ms);
    }
    return __real_poll(fds, n, ms);
}

int __wrap_getsockopt(int fd, int level, int opt, void *out, socklen_t *size) {
    assert(fd == client && level == SOL_SOCKET && opt == SO_ERROR && *size == sizeof(int));
    int rc = __real_getsockopt(fd, level, opt, out, size);
    assert(!rc);
    if (*(int *)out == ECONNREFUSED) refused++;
    if (!*(int *)out) connected++;
    return rc;
}

ssize_t __wrap_send(int fd, const void *buf, size_t len, int flags) {
    assert(fd == client && (flags & MSG_DONTWAIT) && (flags & MSG_NOSIGNAL));
    ssize_t n = __real_send(fd, buf, len, flags);
    if (n < 0 && errno == EAGAIN) blocked++;
    if (n > 0 && (size_t)n < len) partial++;
    return n;
}

int __wrap_close(int fd) {
    int rc = __real_close(fd);
    if (fd == client) {
        assert(!rc);
        client = -1;
        closed++;
    }
    return rc;
}

__attribute__((destructor)) static void audit(void) {
    assert(listener < 0 && peer < 0 && client < 0 && opened == 6 && opened == closed);
    assert(pending == 6 && connected == 3 && refused == 1 && delayed > 0);
    assert(partial >= 3 && blocked >= 3);
}
