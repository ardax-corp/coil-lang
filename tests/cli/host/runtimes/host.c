#include <stdio.h>
#include "app.h"
int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    coil_runtime *a = coil_runtime_new();
    coil_runtime *b = coil_runtime_new();
    coil_thread_attach(a);
    add(5);
    coil_handle ta = tag("a1");
    coil_thread_attach(b);
    long long tb = add(1);
    printf("b %lld\n", tb);
    const char *other = name(ta);
    printf("other %d %d\n", other == NULL, coil_last_error() != NULL);
    coil_handle tb1 = tag("b1");
    printf("%s\n", name(tb1));
    coil_thread_attach(a);
    printf("a %lld %s\n", (long long)add(0), name(ta));
    coil_runtime_free(a);
    coil_thread_attach(b);
    printf("b still %lld %s\n", (long long)add(0), name(tb1));
    coil_runtime_set_heap_limit(b, 1 << 20);
    long long h = hog(1000000);
    printf("hog %lld %d\n", h, coil_runtime_panicked(b));
    coil_runtime_free(b);
    coil_runtime *c = coil_runtime_new();
    printf("c %lld\n", (long long)add(2));
    coil_runtime_free(c);
    return 0;
}
