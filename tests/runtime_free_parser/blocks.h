// GNU Linux test adapter. Track C allocations separately from the vector
// storage, including the block pending when growing that storage fails.
#include <assert.h>
#include <stdlib.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>

static int fail, attempts, made, released, live;
static void *blocks[10];
static uintptr_t first_address;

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
    if (made == 0) assert(size == 40);
    if (made == 1) assert(size == 80);
    if (made == 9) assert(released == 9);
    if (++attempts == fail) return NULL;
    void *p = calloc(n, size);
    assert(p);
    if (!made) first_address = (uintptr_t)p;
    blocks[made++] = p;
    return p;
}

void test_free(void *p) {
    if (!p) return;
    for (int i = released; i < made; ++i) {
        if (blocks[i] != p) continue;
        assert(i == released);
        // The first acquisition receives the SDK record only after
        // successful list growth. Failure 2 releases it while pending.
        if (i == 0 && fail != 2) {
            uint32_t words[10];
            memcpy(words, p, sizeof words);
            assert(words[0] == 1000328000 && words[2] == 0 && words[3] == 0);
            assert(words[4] == 1 && words[5] == 1);
            assert(words[6] == 0 && words[7] == 0 && words[8] == 0);
        }
        if (i == 1) {
            uint32_t type;
            uintptr_t link;
            memcpy(&type, p, sizeof type);
            memcpy(&link, (const char *)p + 8, sizeof link);
            assert(type == 53 && link == first_address);
        }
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
