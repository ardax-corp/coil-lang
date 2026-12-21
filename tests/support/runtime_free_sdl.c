// Linux test-only GNU ld interposition. Track the exact live SDL allocation,
// including at the point the adapter calls exit, before process teardown.
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
const char *__real_SDL_GetBasePath(void);
char *__real_SDL_GetPrefPath(const char *, const char *);
void __real_SDL_free(void *);
_Noreturn void __real_exit(int);
static const char *borrow;
static char *pending;
static unsigned calls, acquired, released;

const char *__wrap_SDL_GetBasePath(void) {
    borrow = __real_SDL_GetBasePath();
    assert(borrow && *borrow);
    return borrow;
}

char *__wrap_SDL_GetPrefPath(const char *org, const char *app) {
    assert(!pending);
    if (++calls == 3) return NULL;
    pending = __real_SDL_GetPrefPath(org, app);
    assert(pending && *pending && pending != borrow);
    ++acquired;
    if (calls == 2) pending[0] = (char)0xff;
    return pending;
}

void __wrap_SDL_free(void *p) {
    assert(p && p != borrow && p == pending);
    pending = NULL;
    ++released;
    __real_SDL_free(p);
}

static void check(int code) {
    assert(!pending && released == acquired);
    if (!code || code == 6) {
        assert(borrow && calls == (getenv("RF_TEST_DIR") ? 2 : 3) && released == 2);
    }
}
_Noreturn void __wrap_exit(int code) {
    check(code);
    fprintf(stderr, "before exit %d acquired=%u released=%u\n", code, acquired, released);
    __real_exit(code);
}
// Hosted main can also return to the C runtime directly.
__attribute__((destructor)) static void verify(void) {
    if (!getenv("RF_FAULT")) check(0);
}
