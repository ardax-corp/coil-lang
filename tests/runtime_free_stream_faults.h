// Instrument the adapter, including failure exits before process teardown.
#include <fcntl.h>
#include <unistd.h>
#include "runtime_free_text_faults.h"
static int fd_live = -1, opens, closes, reads;
static int open_probe(const char *path, int flags, mode_t mode) {
    assert(fd_live == -1);
    fd_live = open(path, flags, mode);
    if (fd_live >= 0) ++opens;
    return fd_live;
}
static int output_fd = -1;
static int dup_probe(int fd) {
    assert(output_fd == -1);
    return output_fd = dup(fd);
}
static int close_probe(int fd) {
    if (fd >= 0 && fd == output_fd) { output_fd = -1; return close(fd); }
    assert(fd >= 0 && fd == fd_live);
    ++closes;
    fd_live = -1;
    return close(fd);
}
static ssize_t read_probe(int fd, void *buf, size_t size) {
    assert(fd >= 0 && fd == fd_live);
    ++reads;
    if (reads == 1) { errno = EINTR; return -1; }
    if (reads == 3 && getenv("RF_IO_ERROR")) { errno = EIO; return -1; }
    return read(fd, buf, size);
}
__attribute__((destructor)) static void check_stream(void) {
    assert(output_fd == -1 && fd_live == -1 && opens == closes && opens <= 1);
    if (getenv("RF_OPEN")) assert(opens == atoi(getenv("RF_OPEN")));
}
#define dup dup_probe
#define open open_probe
#define close close_probe
#define read read_probe
