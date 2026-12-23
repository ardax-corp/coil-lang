/* What an app does with a Coil library: open it, start a runtime, call its
 * extern fns. Built with the NDK's clang; run under `adb shell` by
 * scripts/android/emulator_check.sh. */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    void *h = dlopen(argc > 1 ? argv[1] : "./libgame.so", RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        printf("dlopen: %s\n", dlerror());
        return 1;
    }
    void *(*rt_new)(void) = (void *(*)(void))dlsym(h, "coil_runtime_new");
    int64_t (*update)(int64_t) = (int64_t (*)(int64_t))dlsym(h, "update");
    const char *(*greet)(const char *) = (const char *(*)(const char *))dlsym(h, "greet");
    int64_t (*fib)(int64_t) = (int64_t (*)(int64_t))dlsym(h, "fib");
    void (*say)(const char *) = (void (*)(const char *))dlsym(h, "say");
    if (!rt_new || !update || !greet || !fib || !say) {
        printf("missing export\n");
        return 1;
    }
    if (!rt_new()) {
        printf("no runtime\n");
        return 1;
    }
    int64_t t = 0;
    for (int f = 0; f < 4; f++) t = update(f);
    printf("total %lld\n", (long long)t);
    printf("%s\n", greet("android"));
    printf("fib %lld\n", (long long)fib(20));
    say("said from coil");
    printf("hidden %d\n", dlsym(h, "coil_strategy_alloc") == NULL);
    return 0;
}
