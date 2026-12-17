#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef void (*MemFn)(void *, uint8_t **, size_t *);
typedef int32_t (*BindRoFn)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*UnbindRoFn)(void *, uint32_t);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 3; }
    NewFn f_new = (NewFn)dlsym(dl, "wtime_aot_new");
    DropFn f_drop = (DropFn)dlsym(dl, "wtime_aot_drop");
    MemFn f_mem = (MemFn)dlsym(dl, "wtime_aot_mem_data");
    BindRoFn f_bind = (BindRoFn)dlsym(dl, "wtime_aot_bind_ro_memory");
    UnbindRoFn f_unbind = (UnbindRoFn)dlsym(dl, "wtime_aot_unbind_ro_memory");
    CallFn f_call = (CallFn)dlsym(dl, "wtime_aot_call_export");
    uint8_t trap = 0;
    void *h = f_new(NULL, NULL, 0, &trap);
    if (!h) return 4;

    // Overlap check: host_ro pointer inside guard span past live mem0 must be rejected.
    uint8_t *mb = NULL; size_t ml = 0;
    f_mem(h, &mb, &ml);
    if (f_bind(h, 1, mb + ml + 4096, 64) == 0) return 5;

    // Fast path: 3 records ("ab;" + u64(10), "cde;" + u64(20), "f;" + u64(30)) + 24 bytes pad.
    uint8_t buf[64];
    memset(buf, 'x', sizeof(buf));
    uint64_t v1 = 10, v2 = 20, v3 = 30;
    memcpy(buf + 0, "ab;", 3); memcpy(buf + 3, &v1, 8);
    memcpy(buf + 11, "cde;", 4); memcpy(buf + 15, &v2, 8);
    memcpy(buf + 23, "f;", 2); memcpy(buf + 25, &v3, 8);
    if (f_bind(h, 1, buf, sizeof(buf)) != 0) return 6;
    uint64_t res = 0;
    if (f_call(h, (const uint8_t *)"scan", 4, 23, &res, &trap) != 0 || res != 60) {
        fprintf(stderr, "fast path failed: res=%llu trap=%u\n", (unsigned long long)res, trap);
        return 7;
    }
    if (f_unbind(h, 1) != 0) return 8;

    // Short binding (fallback path): limit=23 with only 10 bytes bound -> TRAP_OOB (2).
    if (f_bind(h, 1, buf, 10) != 0) return 9;
    if (f_call(h, (const uint8_t *)"scan", 4, 23, &res, &trap) != 1 || trap != 2) {
        fprintf(stderr, "short binding did not trap OOB: trap=%u\n", trap);
        return 10;
    }
    f_unbind(h, 1);
    f_drop(h);
    dlclose(dl);
    return 0;
}
