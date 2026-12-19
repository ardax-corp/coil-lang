// The compiler proves one start and one join on every successful start.
// Creation publishes input. Only a successful wait permits reading result.
#include <stdint.h>
#if defined(RF_GNU) && defined(__linux__) && defined(__GLIBC__) && defined(__x86_64__)
#include <pthread.h>
#elif defined(__APPLE__) && ((defined(RF_ARM) && defined(__aarch64__)) || (defined(RF_INTEL) && defined(__x86_64__)))
#include <pthread.h>
#elif defined(RF_WIN) && defined(__MINGW64__) && defined(__x86_64__)
#include <windows.h>
#else
#error Wrong SDK or architecture for runtime-free target
#endif

extern int64_t coil_bootstrap_rf_worker(int64_t);
extern int64_t coil_bootstrap_rf_main(void);
static int64_t input, result;
static int failed;

#ifdef RF_WIN
static HANDLE handle;
static DWORD WINAPI run(LPVOID unused) {
    (void)unused;
    result = coil_bootstrap_rf_worker(input);
    return 0;
}
int64_t rf_start(int64_t value) {
    // After a failed wait the old worker may still own the slot.
    if (failed) return 0;
    input = value;
    handle = CreateThread(NULL, 0, run, NULL, 0, NULL);
    return handle != NULL;
}
int64_t rf_join(void) {
    failed = WaitForSingleObject(handle, INFINITE) != WAIT_OBJECT_0;
    if (!CloseHandle(handle)) failed = 1;
    return failed ? 0 : result;
}
#else
static pthread_t handle;
static void *run(void *unused) {
    (void)unused;
    result = coil_bootstrap_rf_worker(input);
    return &result;
}
int64_t rf_start(int64_t value) {
    // After a failed wait the old worker may still own the slot.
    if (failed) return 0;
    input = value;
    return pthread_create(&handle, NULL, run, NULL) == 0;
}
int64_t rf_join(void) {
    void *returned;
    failed = pthread_join(handle, &returned) != 0 || returned != &result;
    return failed ? 0 : result;
}
#endif

int64_t rf_failed(void) { return failed; }
int main(void) {
    (void)coil_bootstrap_rf_main();
    return 0;
}
