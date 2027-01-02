#include "app.h"
#include <stdio.h>
int main(void) {
    coil_runtime *rt = coil_runtime_new();
    if (!rt) return 1;
    for (int i = 0; i < 4; ++i) {
        long long live = survivors();
        if (coil_runtime_panicked(rt) || !coil_runtime_collect(rt)) return 2;
        coil_stats stats = {0};
        coil_runtime_stats(rt, &stats);
        if (stats.handles) return 3;
        printf("%lld\n", live);
    }
    coil_runtime_free(rt);
    return 0;
}
