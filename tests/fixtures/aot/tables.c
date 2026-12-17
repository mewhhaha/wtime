// Compare the original native oracle call sequences, including state after traps.
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void dump(const uint8_t *base, size_t count) {
    putchar(' ');
    for (size_t j = 0; j < count; ++j) printf("%02x", base[j]);
}

int main(int argc, char **argv) {
    if (argc != 4) return 1;
    void *lib = dlopen(argv[1], RTLD_NOW);
    if (!lib) { fprintf(stderr, "%s\n", dlerror()); return 2; }
    void *(*create)(void *, void *, uint64_t, uint8_t *) = dlsym(lib, "wtime_aot_new");
    int32_t (*call)(void *, const char *, size_t, uint64_t, uint64_t *, uint8_t *)
        = dlsym(lib, "wtime_aot_call_export");
    void (*mem)(void *, uint8_t **, size_t *) = dlsym(lib, "wtime_aot_mem_data");
    void (*drop)(void *) = dlsym(lib, "wtime_aot_drop");
    if (!create || !call || !mem || !drop) return 3;
    int count = atoi(argv[3]);
    int multi = !strcmp(argv[2], "multi");
    int wide = !strcmp(argv[2], "wide");
    int bulk = !strcmp(argv[2], "bulk");
    const char *names[] = {"check_init", "rw_and_simd", "grow_and_bulk", "oob_mem1",
                           "oob_mem1", "oob_copy12", "oob_copy12"};
    const uint64_t args[] = {12345, 0x13579bdf, 0x42, 131068, 131072, 4, 200000};
    const char *ops[] = {"add128", "sub128", "mul_wide_s", "mul_wide_u"};
    const int64_t inputs[] = {0, 1, -1, 7, -7, INT64_MIN, INT64_MAX, 0x0123456789abcdef};
    if ((multi && count != 7) || (wide && count != 32)) return 4;
    for (int pass = 0; pass < 2; ++pass) {
        uint8_t trap = 0;
        void *h = create(NULL, NULL, 0, &trap);
        if (!h) { fprintf(stderr, "new trap %d\n", trap); return 5; }
        for (int i = 0; i < count; ++i) {
            uint64_t value = 0;
            trap = 0;
            const char *name = multi ? names[i] : wide ? ops[i % 4] : "dispatch";
            uint64_t arg = multi ? args[i] : wide ? (uint64_t)inputs[i / 4] : (uint64_t)i;
            int rc = call(h, name, strlen(name), arg, &value, &trap);
            printf("%d %d %u %llu", i, rc, rc ? trap : 0, rc ? 0 : (unsigned long long)value);
            if (multi || bulk) {
                size_t len = 0;
                uint8_t *base = NULL;
                mem(h, &base, &len);
                if (!base || len < (multi ? 288u : 32u)) return 6;
                printf(" %zu", len);
                dump(base, multi ? 16 : 32);
                if (multi) dump(base + 256, 32);
            }
            puts("");
        }
        drop(h);
    }
    return dlclose(lib);
}
