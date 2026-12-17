// ABI 8 timing driver for the prepare(i32), run(i32) -> i32 kernels.
#define _POSIX_C_SOURCE 200809L
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef int32_t (*host_fn)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
typedef void *(*fn_new)(void *, host_fn, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) exit(1);
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    uint64_t arg = strtoull(argv[2], NULL, 10);
    int iters = atoi(argv[3]);
    if (iters <= 0) return 2;
    uint64_t start = now_ns();
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "%s\n", dlerror()); return 3; }
    fn_new create = (fn_new)dlsym(dl, "wtime_aot_new");
    uint64_t load_ns = now_ns() - start;
    fn_drop drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call call = (fn_call)dlsym(dl, "wtime_aot_call_export");
    if (!create || !drop || !call) return 4;
    uint8_t trap = 0;
    void *h = create(NULL, NULL, 0, &trap);
    if (!h) return 5;
    uint64_t result = 0, hash = 0;
    for (int pass = 0; pass < 2; pass++) {
        if (call(h, (const uint8_t *)"prepare", 7, arg, &result, &trap)) goto failed;
        int n = pass ? iters : 20;
        hash = 0;
        start = now_ns();
        for (int i = 0; i < n; i++) {
            if (call(h, (const uint8_t *)"run", 3, arg, &result, &trap)) goto failed;
            hash = hash * 1315423911ULL ^ result;
        }
    }
    printf("%.9f %.9f %016llx\n", load_ns / 1e6, (now_ns() - start) / 1e3 / iters,
           (unsigned long long)hash);
    drop(h);
    dlclose(dl);
    return 0;
failed:
    fprintf(stderr, "kernel trapped (%u)\n", trap);
    drop(h);
    return 6;
}
