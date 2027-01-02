#include <stdio.h>
#include "app.h"
typedef int64_t (*hit_fn)(coil_handle, int64_t);
int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    coil_runtime *rt = coil_runtime_new();
    coil_handle p = spawn("ana", 10);
    printf("hp %lld\n", (long long)hit(p, 3));
    printf("%s\n", describe(p));
    printf("mix %.1f\n", mix(1, 0.5, 2, 0.5, 3, 0.5, 4, 0.5, 5, true));
    hit_fn f = (hit_fn)coil_export_lookup("hit");
    printf("lookup %lld %d\n", (long long)f(p, 2), coil_export_lookup("nope") == NULL);
    int r = coil_handle_release(p);
    printf("released %d\n", r);
    long long stale = hit(p, 1);
    printf("stale %lld %d %d\n", stale, coil_last_error() != NULL, coil_handle_release(p));
    coil_handle q = spawn("bo", 5);
    printf("q %d\n", q != 0 && q != p);
    coil_runtime_free(rt);
    return 0;
}
