/* What an iOS app does with a Coil library: link it (here, as Xcode would),
 * start a runtime, call its extern fns. Built with the simulator SDK's clang
 * and run in the simulator by scripts/ios/simulator_check.sh. */
#include <stdint.h>
#include <stdio.h>

#include "game.h"

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (!coil_runtime_new()) {
        printf("no runtime\n");
        return 1;
    }
    int64_t t = 0;
    for (int f = 0; f < 4; f++) t = update(f);
    printf("total %lld\n", (long long)t);
    printf("%s\n", greet("ios"));
    printf("fib %lld\n", (long long)fib(20));
    say("said from coil");
    return 0;
}
