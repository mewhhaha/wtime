#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
int main(int argc, char **argv) {
    if (argc < 2) return 2;
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) return 3;
    NewFn f_new = (NewFn)dlsym(dl, "wtime_aot_new");
    DropFn f_drop = (DropFn)dlsym(dl, "wtime_aot_drop");
    CallFn f_call = (CallFn)dlsym(dl, "wtime_aot_call_export");
    uint8_t trap = 0;
    uint64_t res = 0;
    void *h = f_new(NULL, NULL, 0, &trap);
    if (!h) return 4;
    if (f_call(h, (const uint8_t *)"inbounds", 8, 0x123456789abcdef0ULL, &res, &trap) != 0 || res != 0x123456789abcdef0ULL) return 5;
    if (f_call(h, (const uint8_t *)"oob", 3, 5, &res, &trap) != 1 || trap != 2) return 6;
    if (f_call(h, (const uint8_t *)"simd_ops", 8, 0x35, &res, &trap) != 0 || res != 11) {
        fprintf(stderr, "simd_ops failed: res=%llu trap=%u\n", (unsigned long long)res, trap);
        return 7;
    }
    f_drop(h);
    dlclose(dl);
    return 0;
}
