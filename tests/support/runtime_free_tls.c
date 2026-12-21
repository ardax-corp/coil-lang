#include <poll.h>
#include <stdint.h>
#include <stdlib.h>

int64_t test_fd(void) {
    return atoi(getenv("TEST_FD"));
}

int64_t test_poll(int64_t fd, int64_t write) {
    static unsigned tries;
    if (++tries > 32) return 0;
    struct pollfd p = {(int)fd, write ? POLLOUT : POLLIN, 0};
    return poll(&p, 1, 2000) > 0;
}

/* Count the binding's real drop, including the application error path. */
static unsigned frees;
void __real_coil_tls_free(int64_t);
void __wrap_coil_tls_free(int64_t p) {
    if (!p || ++frees != 1) abort();
    __real_coil_tls_free(p);
}

int64_t test_frees(void) {
    return frees;
}
