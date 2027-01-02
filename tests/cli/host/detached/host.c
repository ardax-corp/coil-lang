#include <stdio.h>
#include "app.h"
int main(void) {
    coil_runtime *rt = coil_runtime_new();
    printf("%lld ", (long long)one());
    coil_thread_detach();
    long long d = one();
    printf("%lld %d ", d, coil_last_error() != NULL);
    coil_thread_attach(rt);
    printf("%lld\n", (long long)one());
    coil_runtime_free(rt);
    return 0;
}
