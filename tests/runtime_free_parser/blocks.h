// GNU Linux test adapter. Track C allocations separately from the vector
// storage, including the block pending when growing that storage fails.
#include <assert.h>
#include <stdlib.h>
#include <stdio.h>

static int fail, attempts, made, released, live;
static void *blocks[10];

__attribute__((constructor)) static void begin(void) {
    fail = atoi(getenv("RF_FAULT"));
}

void *test_malloc(size_t n) {
    if (++attempts == fail) return NULL;
    void *p = malloc(n);
    if (p) ++live;
    return p;
}

void *test_calloc(size_t n, size_t size) {
    assert(n == 1 && made < 10);
    if (made == 9) assert(released == 9);
    if (++attempts == fail) return NULL;
    void *p = calloc(n, size);
    assert(p);
    blocks[made++] = p;
    return p;
}

void test_free(void *p) {
    if (!p) return;
    for (int i = released; i < made; ++i) {
        if (blocks[i] != p) continue;
        assert(i == released);
        ++released;
        free(p);
        return;
    }
    assert(live > 0);
    --live;
    free(p);
}

static void test_exit(int code) {
    assert(live == 0 && made == released);
    if (!code) assert(made == 10);
    fprintf(stderr, "before exit attempts=%d made=%d released=%d live=%d code=%d\n",
            attempts, made, released, live, code);
    exit(code);
}

#define exit test_exit
#define free test_free
#define malloc test_malloc
