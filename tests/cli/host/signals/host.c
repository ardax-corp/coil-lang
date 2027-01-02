#include <stdio.h>
#include <stdint.h>
#include <signal.h>
#include <unistd.h>
#include <pthread.h>
typedef struct coil_runtime coil_runtime;
coil_runtime *coil_runtime_load(const char *path);
const void *coil_runtime_lookup(coil_runtime *rt, const char *name);
const char *coil_last_error(void);
int coil_signal_forward(int sig);
int coil_signal_deliver(int sig);
int coil_signal_stop_status(void);
static volatile sig_atomic_t seen, delivered;
static void on_usr(int sig) { seen++; if (coil_signal_deliver(sig)) delivered++; }
static void *poke(void *p) { (void)p; usleep(300000); kill(getpid(), SIGUSR1); return NULL; }
typedef int64_t (*fn0)(void);
int main(int argc, char **argv) {
    (void)argc;
    setvbuf(stdout, NULL, _IONBF, 0);
    struct sigaction sa = {0};
    sa.sa_handler = on_usr;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGUSR1, &sa, NULL);
    sigaction(SIGUSR2, &sa, NULL);
    printf("forward %d\n", coil_signal_forward(SIGUSR1));
    printf("forward kill %d\n", coil_signal_forward(SIGKILL));
    coil_runtime *rt = coil_runtime_load(argv[1]);
    if (!rt) { printf("load: %s\n", coil_last_error()); return 1; }
    printf("usr1 %ld\n", (long)((fn0)coil_runtime_lookup(rt, "arm_usr1"))());
    printf("usr2 %ld\n", (long)((fn0)coil_runtime_lookup(rt, "arm_usr2"))());
    printf("status %d\n", coil_signal_stop_status());
    pthread_t t;
    pthread_create(&t, NULL, poke, NULL);
    long r = (long)((fn0)coil_runtime_lookup(rt, "wait_stop"))();
    pthread_join(t, NULL);
    printf("returned %ld\n", r);
    printf("status %d\n", coil_signal_stop_status());
    printf("host saw %d delivered %d\n", (int)seen, (int)delivered);
    return 0;
}
