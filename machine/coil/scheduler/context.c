// Linux x86-64 glibc. Keep ucontext layout and makecontext's variadic ABI
// private. All task state, queueing and ownership decisions live in Coil.
#define _GNU_SOURCE
#if !defined(__linux__) || !defined(__x86_64__)
#error "This context provider is tested only on Linux x86-64"
#endif
#include <stdint.h>
#ifndef __GLIBC__
#error "This context provider requires glibc"
#endif
#include <stddef.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <ucontext.h>
#include <unistd.h>

_Static_assert(sizeof(void *) == sizeof(int64_t), "LP64 context ABI required");
extern int64_t coil_bootstrap_rf_main(void);

static void enter(void) {
    // Re-enter only the compiled Coil body, never process/static setup.
    (void)coil_bootstrap_rf_main();
}

enum { CONTEXT_WORDS = 6 };

typedef struct {
    ucontext_t regs;
    void *mapping;
    size_t bytes;
    int64_t words[CONTEXT_WORDS];
    void *views, *watches;
} Context;
_Static_assert(offsetof(Context, regs) == 0, "swapcontext takes the first field");

int64_t context_new(int64_t parent) {
    Context *ctx = calloc(1, sizeof *ctx);
    if (!ctx) return 0;
    if (parent) {
        long page = sysconf(_SC_PAGESIZE);
        if (page <= 0 || getcontext(&ctx->regs)) goto fail;
        size_t stack = 1024 * 1024;
        ctx->bytes = stack + page;
        ctx->mapping = mmap(NULL, ctx->bytes, PROT_NONE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (ctx->mapping == MAP_FAILED) goto fail;
        ctx->regs.uc_stack.ss_sp = (char *)ctx->mapping + page;
        ctx->regs.uc_stack.ss_size = stack;
        ctx->regs.uc_stack.ss_flags = 0;
        if (mprotect(ctx->regs.uc_stack.ss_sp, stack, PROT_READ | PROT_WRITE)) {
            munmap(ctx->mapping, ctx->bytes);
            goto fail;
        }
        ctx->regs.uc_link = &((Context *)parent)->regs;
        makecontext(&ctx->regs, enter, 0);
    }
    return (intptr_t)ctx;
fail:
    free(ctx);
    return 0;
}

int64_t context_free(int64_t address) {
    Context *ctx = (Context *)address;
    if (ctx->views || ctx->watches) abort();
    int result = ctx->mapping ? munmap(ctx->mapping, ctx->bytes) : 0;
    free(ctx);
    return result;
}

// Opaque payload for the Coil owner. The adapter never interprets it.
int64_t context_read(int64_t address, int64_t slot) {
    if ((uint64_t)slot >= CONTEXT_WORDS) abort();
    return ((Context *)address)->words[slot];
}

void context_write(int64_t address, int64_t slot, int64_t value) {
    if ((uint64_t)slot >= CONTEXT_WORDS) abort();
    ((Context *)address)->words[slot] = value;
}

// Current stack for ordinary calls that park without an explicit handle.
static _Thread_local int64_t current_context;

extern void coil_exchange_roots(void **views, void **watches);

void context_bind(int64_t ctx) {
    // Exactly one side is the driver. On entry, save its roots in the
    // task's context. On return the same exchange restores the driver.
    if (!!current_context == !!ctx) abort();
    Context *task = (Context *)(ctx ? ctx : current_context);
    coil_exchange_roots(&task->views, &task->watches);
    current_context = ctx;
}

int64_t context_self(void) {
    return current_context;
}
