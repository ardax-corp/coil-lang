#include <stdio.h>
#include "app.h"
int main(void) {
    coil_runtime *rt = coil_runtime_new();
    printf("%lld\n", (long long)run(4));
    coil_runtime_free(rt);
    return 0;
}
