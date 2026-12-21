// Linux x86-64 link experiment. See docs/internals/vector-runtime.md.
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

extern uint64_t coil_bootstrap_rc_vector_capacity(const uint64_t *, uint64_t, int64_t);
extern uint64_t coil_bootstrap_system_alloc(uint64_t);
extern uint64_t coil_bootstrap_system_resize(uint64_t, uint64_t, uint64_t);
extern uint64_t coil_bootstrap_system_free(uint64_t, uint64_t);

#ifdef TRAP_UNRELATED_HOOKS
// The current archive puts the slab and cleanup hooks in the same object.
// Fail immediately if this test actually reaches either service.
uint64_t coil_bootstrap_primitive(const uint64_t *ctx, uint64_t id, uint64_t a,
                                  uint64_t b, uint64_t c, uint64_t atomic) {
    (void)ctx;
    (void)id;
    (void)a;
    (void)b;
    (void)c;
    (void)atomic;
    abort();
}

uint64_t coil_cleanup_host(uint64_t context, uint64_t op, size_t index) {
    (void)context;
    (void)op;
    (void)index;
    abort();
}
#endif

int main(void) {
    const char data[] = "abcdefgh";
    uint64_t cap = coil_bootstrap_rc_vector_capacity(NULL, 0, -1);
    if (cap != sizeof(data) - 1) return 1;
    uint64_t addr = coil_bootstrap_system_alloc(cap);
    if (!addr) return 2;
    memcpy((void *)addr, data, cap);

    uint64_t next = coil_bootstrap_rc_vector_capacity(NULL, cap, -9);
    if (next != 16) {
        coil_bootstrap_system_free(addr, cap);
        return 3;
    }
    uint64_t grown = coil_bootstrap_system_resize(addr, cap, next);
    if (!grown) {
        coil_bootstrap_system_free(addr, cap);
        return 4;
    }
    int changed = memcmp((const void *)grown, data, cap);
    coil_bootstrap_system_free(grown, next);
    return changed ? 5 : 0;
}
