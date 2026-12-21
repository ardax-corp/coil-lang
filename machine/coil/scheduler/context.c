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
extern void coil_task_entry(void);

enum { CONTEXT_WORDS = 18 };

typedef struct {
    ucontext_t regs;
    void *mapping;
    size_t bytes;
    int64_t words[CONTEXT_WORDS];
    int64_t *extra;
    size_t count;
    void *views, *watches;
} Context;
_Static_assert(offsetof(Context, regs) == 0, "swapcontext takes the first field");

// Zero denotes the driver. A task can park from an ordinary call with
// no explicit context argument.
static _Thread_local int64_t current_context;

int64_t context_new(int64_t parent, int64_t count) {
    Context *ctx = calloc(1, sizeof *ctx);
    if (!ctx) return 0;
    if (count) {
        ctx->extra = calloc(count, sizeof *ctx->extra);
        if (!ctx->extra) goto fail;
        ctx->count = count;
    }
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
        makecontext(&ctx->regs, coil_task_entry, 0);
    }
    return (intptr_t)ctx;
fail:
    free(ctx->extra);
    free(ctx);
    return 0;
}

// Replace an active task's private variable-length storage. The owner
// requests replacement only after the captured arguments have been read.
int64_t context_replace(int64_t address, int64_t count) {
    Context *ctx = (Context *)address;
    if (!address || current_context != address || count < 0) abort();
    int64_t *data = count ? calloc(count, sizeof *data) : NULL;
    if (count && !data) return 0;
    free(ctx->extra);
    ctx->extra = data;
    ctx->count = count;
    return 1;
}

int64_t context_retire(int64_t address, int64_t retain) {
    Context *ctx = (Context *)address;
    if (current_context || ctx->views || ctx->watches) abort();
    int result = ctx->mapping ? munmap(ctx->mapping, ctx->bytes) : 0;
    ctx->mapping = NULL;
    if (!retain) {
        free(ctx->extra);
        ctx->extra = NULL;
        ctx->count = 0;
    }
    return result;
}

// A parent may discard a retired descriptor on its own stack.
void context_dispose(int64_t address) {
    Context *ctx = (Context *)address;
    if (address == current_context || ctx->mapping ||
        ctx->views || ctx->watches) abort();
    free(ctx->extra);
    free(ctx);
}

int64_t context_free(int64_t address) {
    int64_t status = context_retire(address, 0);
    context_dispose(address);
    return status;
}

// Opaque payload for the Coil owner. The adapter never interprets it.
static int64_t *word(Context *ctx, uint64_t slot) {
    if (slot < CONTEXT_WORDS) return &ctx->words[slot];
    slot -= CONTEXT_WORDS;
    if (slot >= ctx->count) abort();
    return &ctx->extra[slot];
}

int64_t context_read(int64_t address, int64_t slot) {
    return *word((Context *)address, slot);
}

void context_write(int64_t address, int64_t slot, int64_t value) {
    *word((Context *)address, slot) = value;
}

extern void coil_exchange_roots(void **views, void **watches);

void context_bind(int64_t from, int64_t to) {
    // Exactly one side is the driver. On entry, save its roots in the
    // task's context. On return the same exchange restores the driver.
    if (from != current_context || !!from == !!to) abort();
    Context *task = (Context *)(to ? to : from);
    if (!task->mapping) abort();
    coil_exchange_roots(&task->views, &task->watches);
    current_context = to;
}

int64_t context_self(void) {
    return current_context;
}
