#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);

static volatile sig_atomic_t handled;

static void host_segv(int sig, siginfo_t *info, void *ctx) {
    if (sig == SIGSEGV && info && info->si_code <= 0 && ctx) handled = 1;
    else _Exit(50);
}

static NewFn g_new;
static DropFn g_drop;
static CallFn g_call;

static int call(void *h, const char *name, uint64_t arg, uint64_t *res, uint8_t *trap) {
    *res = 0; *trap = 0;
    return g_call(h, (const uint8_t *)name, strlen(name), arg, res, trap);
}

static void *thread_worker(void *arg) {
    uint32_t tid = (uint32_t)(uintptr_t)arg;
    uint8_t trap = 0;
    void *h = g_new(NULL, NULL, 0, &trap);
    if (!h) return (void *)1;
    uint64_t res = 0;
    for (uint32_t i = 0; i < 200; i++) {
        uint32_t addr = (tid * 16u) + ((i & 7u) * 4u);
        if (call(h, "store32_at", addr, &res, &trap) != 0 || res != 1) { g_drop(h); return (void *)2; }
        if (call(h, "load32", addr, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) { g_drop(h); return (void *)3; }
        if (call(h, "load32", 65536u + i * 4u, &res, &trap) != 1 || trap != 2) { g_drop(h); return (void *)4; }
    }
    g_drop(h);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc < 3) return 2;
    struct sigaction host = {.sa_sigaction = host_segv, .sa_flags = SA_SIGINFO};
    sigemptyset(&host.sa_mask);
    if (sigaction(SIGSEGV, &host, NULL)) return 51;
    void *dl1 = dlopen(argv[1], RTLD_NOW);
    if (!dl1) { fprintf(stderr, "dlopen1: %s\n", dlerror()); return 3; }
    g_new = (NewFn)dlsym(dl1, "wtime_aot_new");
    g_drop = (DropFn)dlsym(dl1, "wtime_aot_drop");
    g_call = (CallFn)dlsym(dl1, "wtime_aot_call_export");
    // Race first construction and exercise concurrent OOB isolation.
    pthread_t th[4];
    for (uintptr_t i = 0; i < 4; i++) {
        if (pthread_create(&th[i], NULL, thread_worker, (void *)i) != 0) return 30;
    }
    for (int i = 0; i < 4; i++) {
        void *ret = NULL;
        pthread_join(th[i], &ret);
        if (ret != NULL) return 31 + (int)(uintptr_t)ret;
    }

    uint8_t trap = 0;
    uint64_t res = 0;
    void *h = g_new(NULL, NULL, 0, &trap);
    if (!h) return 4;

    if (call(h, "store32_at", 65532, &res, &trap) != 0 || res != 1) return 10;
    if (call(h, "load32", 65532, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 11;
    // Straddling and far OOB reads/writes must trap cleanly with TRAP_OOB (2).
    if (call(h, "load32", 65534, &res, &trap) != 1 || trap != 2) return 12;
    if (call(h, "load32", 0x10000000u, &res, &trap) != 1 || trap != 2) return 13;
    if (call(h, "store32_at", 65536, &res, &trap) != 1 || trap != 2) return 14;
    // Dead OOB load must not be eliminated by the C compiler.
    if (call(h, "dead_load", 65536, &res, &trap) != 1 || trap != 2) return 15;
    if (call(h, "dead_load", 0, &res, &trap) != 0 || res != 77) return 16;
    // OOB load before a store must trap without committing the subsequent store.
    if (call(h, "load_then_store", 65536, &res, &trap) != 1 || trap != 2) return 17;
    if (call(h, "load32", 0, &res, &trap) != 0 || res != 0) return 18;
    // memory.grow unlocks the new page via mprotect and keeps pages past it protected.
    if (call(h, "grow", 1, &res, &trap) != 0 || res != 1) return 19;
    if (call(h, "store32_at", 65536, &res, &trap) != 0 || res != 1) return 20;
    if (call(h, "load32", 65536, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 21;
    if (call(h, "load32", 131072, &res, &trap) != 1 || trap != 2) return 22;
    g_drop(h);

    // Zero-initial-page module traps at address 0 before grow, succeeds after grow.
    void *dl0 = dlopen(argv[2], RTLD_NOW);
    if (!dl0) { fprintf(stderr, "dlopen0: %s\n", dlerror()); return 40; }
    NewFn new0 = (NewFn)dlsym(dl0, "wtime_aot_new");
    DropFn drop0 = (DropFn)dlsym(dl0, "wtime_aot_drop");
    CallFn call0 = (CallFn)dlsym(dl0, "wtime_aot_call_export");
    void *h0 = new0(NULL, NULL, 0, &trap);
    if (!h0) return 41;
    if (call0(h0, (const uint8_t *)"load32", 6, 0, &res, &trap) != 1 || trap != 2) return 42;
    if (call0(h0, (const uint8_t *)"grow", 4, 1, &res, &trap) != 0 || res != 0) return 43;
    if (call0(h0, (const uint8_t *)"store32_at", 10, 0, &res, &trap) != 0 || res != 1) return 44;
    if (call0(h0, (const uint8_t *)"load32", 6, 0, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 45;
    // The second image must pass the first image's faults through.
    h = g_new(NULL, NULL, 0, &trap);
    if (!h || call(h, "load32", 65536, &res, &trap) != 1 || trap != 2) return 46;
    g_drop(h);
    drop0(h0);
    if (raise(SIGSEGV) || !handled) return 52;
    dlclose(dl0);
    dlclose(dl1);
    // Only protocol libraries with DF_1_NODELETE promise this lifetime.
    if (argc == 4 && !strcmp(argv[3], "--nodelete")) {
        handled = 0;
        if (raise(SIGSEGV) || !handled) return 53;
    }
    return 0;
}
