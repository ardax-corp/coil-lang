#include <stdio.h>
#include "app.h"
int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    long long a = SDL_main(argc, argv);
    long long b = SDL_main(argc, argv);
    printf("calls %lld %lld\n", a, b);
    return 0;
}
