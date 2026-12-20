#include <stdbool.h>
#include <stdint.h>
#include <string.h>

typedef struct { int32_t z; int64_t a; } Control;
static int closed;

int32_t app_check(const char *name, const Control *c, const unsigned char *data,
                  int64_t n, unsigned char *first, uint32_t *out) {
    if (strcmp(name, "\xcf\x80") || c->z != 19 || c->a != INT64_C(4294967555)
        || n != 2 || memcmp(data, "go", 2)) return 1;
    *first = data[0];
    *out = UINT32_MAX;
    return -7;
}
void app_close(void) { closed++; }
bool app_closed(void) { return closed == 1; }
