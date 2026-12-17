#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <dlfcn.h>
#include <pthread.h>
#if defined(__linux__)
#include <errno.h>
#include <sys/mman.h>
#include <unistd.h>
#endif

typedef void *(*fn_new)(void *, void *, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
typedef void (*fn_mem)(void *, uint8_t **, size_t *);

static int call_i32(fn_call call, void *h, const char *name, uint64_t arg, uint64_t *res, uint8_t *tr) {
    *res = 0; *tr = 0;
    return call(h, (const uint8_t *)name, strlen(name), arg, res, tr);
}

typedef struct {
    fn_call call;
    void *h;
    int rc;
} SmallStackArg;

static void *small_stack_worker(void *p) {
    SmallStackArg *a = (SmallStackArg *)p;
    uint64_t res = 0;
    uint8_t tr = 0;
    // Shallow recursion succeeds on a 128 KiB host pthread.
    if (call_i32(a->call, a->h, "recurse", 5, &res, &tr) != 0 || (int32_t)res != 5) {
        fprintf(stderr, "small-stack recurse(5) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        a->rc = 20;
        return NULL;
    }
    // Deep recursion traps cleanly with TRAP_CALL_STACK (8) without hitting the 128 KiB guard page.
    if (call_i32(a->call, a->h, "recurse", 200000, &res, &tr) != 1 || tr != 8) {
        fprintf(stderr, "small-stack recurse(200000) did not trap call stack: tr=%u\n", tr);
        a->rc = 21;
        return NULL;
    }
    // 160 KiB prologue function traps cleanly via pre-prologue entry stub on 128 KiB pthread!
    if (call_i32(a->call, a->h, "big_frame", 0, &res, &tr) != 1 || tr != 8) {
        fprintf(stderr, "small-stack big_frame() did not trap call stack: tr=%u\n", tr);
        a->rc = 22;
        return NULL;
    }
    a->rc = 0;
    return NULL;
}

int main(int argc, char **argv) {
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 1; }
    fn_new cdylib_new = (fn_new)dlsym(dl, "wtime_aot_new");
    fn_drop cdylib_drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call cdylib_call = (fn_call)dlsym(dl, "wtime_aot_call_export");
    fn_mem cdylib_mem = (fn_mem)dlsym(dl, "wtime_aot_mem_data");
    uint8_t tr = 0;
    void *h = cdylib_new(NULL, NULL, 16, &tr);
    if (!h) { fprintf(stderr, "new failed trap=%u\n", tr); return 2; }
    uint64_t res = 0;

    // 1. FMA-off IEEE-754 exactness + tricky C99 escaped export names (`\x01a`, `a??=b`)
    if (call_i32(cdylib_call, h, "fma_off", 0, &res, &tr) != 0 || res != 0) {
        fprintf(stderr, "fma_off failed: res=0x%llx tr=%u\n", (unsigned long long)res, tr);
        return 3;
    }
    if (call_i32(cdylib_call, h, "\001a", 0, &res, &tr) != 0 || res != 0) {
        fprintf(stderr, "escaped \\001a export failed: res=0x%llx tr=%u\n", (unsigned long long)res, tr);
        return 14;
    }
    // 2. Selective materialize regression
    if (call_i32(cdylib_call, h, "mat_slot", 42, &res, &tr) != 0 || (int32_t)res != 342) {
        fprintf(stderr, "mat_slot failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 4;
    }
    if (call_i32(cdylib_call, h, "a\?\?=b", 42, &res, &tr) != 0 || (int32_t)res != 342) {
        fprintf(stderr, "escaped trigraph a\?\?=b export failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 15;
    }
    // 3. Coalesced constant store (in-bounds)
    if (call_i32(cdylib_call, h, "cstore_run", 256, &res, &tr) != 0 || (int32_t)res != 120) {
        fprintf(stderr, "cstore_run ok failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 5;
    }
    // 4. Coalesced constant store partial OOB: base=65528 writes words 0 (10) & 1 (20), traps on word 2!
    if (call_i32(cdylib_call, h, "cstore_run", 65528, &res, &tr) != 1 || tr != 2) {
        fprintf(stderr, "cstore_run oob trap failed: tr=%u\n", tr);
        return 6;
    }
    uint8_t *mp = NULL; size_t ml = 0;
    cdylib_mem(h, &mp, &ml);
    uint32_t w0 = 0, w1 = 0;
    memcpy(&w0, mp + 65528, 4); memcpy(&w1, mp + 65532, 4);
    if (w0 != 10 || w1 != 20) {
        fprintf(stderr, "cstore_run partial OOB prefix mismatch: w0=%u w1=%u\n", w0, w1);
        return 7;
    }
    // 5. Coalesced variable store + load run: 11+3+11+9+11+15 = 60
    if (call_i32(cdylib_call, h, "vstore_load", 512, &res, &tr) != 0 || (int32_t)res != 60) {
        fprintf(stderr, "vstore_load failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 8;
    }

    // Every sign-bit pattern from an unaligned vector load. Low bits vary
    // independently to check that only each lane's high bit contributes.
    for (unsigned signs = 0; signs <= 0xffff; ++signs) {
        for (unsigned lane = 0; lane < 16; ++lane) {
            mp[1023 + lane] = (uint8_t)((((signs >> lane) & 1u) << 7) | ((lane * 41u) & 127));
        }
        if (call_i32(cdylib_call, h, "byte_signs", 1023, &res, &tr) != 0 || res != signs) {
            fprintf(stderr, "byte_signs failed: signs=0x%x res=0x%llx tr=%u\n",
                    signs, (unsigned long long)res, tr);
            return 17;
        }
    }

    // Two v128 loads can share one guard, including unaligned and last-byte accesses.
    for (unsigned lane = 0; lane < 32; ++lane) {
        uint8_t value = (uint8_t)((((0xd625e184u >> lane) & 1) << 7) | (lane * 3u));
        mp[2049 + lane] = value;
        mp[ml - 32 + lane] = value;
    }
    if (call_i32(cdylib_call, h, "byte_pair_signs", 2049, &res, &tr) != 0 || res != 0xd625e184u ||
        call_i32(cdylib_call, h, "byte_pair_signs", ml - 32, &res, &tr) != 0 || res != 0xd625e184u ||
        call_i32(cdylib_call, h, "byte_pair_signs", ml - 31, &res, &tr) != 1 || tr != 2 ||
        call_i32(cdylib_call, h, "byte_pair_signs", 0xfffffff0u, &res, &tr) != 1 || tr != 2) {
        fprintf(stderr, "byte_pair_signs failed: res=0x%llx tr=%u\n",
                (unsigned long long)res, tr);
        return 23;
    }

    // 6. call_indirect static table (slot 3 -> f7 -> (10+3)+(10*3) = 43; slot 7 -> trap 4)
    if (call_i32(cdylib_call, h, "ci_sum", 3, &res, &tr) != 0 || (int32_t)res != 43) {
        fprintf(stderr, "ci_sum(3) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 9;
    }
    if (call_i32(cdylib_call, h, "ci_sum", 7, &res, &tr) != 1 || tr != 4) {
        fprintf(stderr, "ci_sum(7) trap failed: tr=%u\n", tr);
        return 10;
    }
    // 7. Outlined big function with non-zero baseline stack height:
    // mode=0: normal fallthrough -> 1000 + 750 = 1750
    // mode=1: outer br at step 350 -> 1000 + 351 = 1351
    // mode=2: return inside chunk at step 500 -> 7777
    if (call_i32(cdylib_call, h, "outlined_big", 0, &res, &tr) != 0 || (int32_t)res != 1750) {
        fprintf(stderr, "outlined_big(0) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 11;
    }
    if (call_i32(cdylib_call, h, "outlined_big", 1, &res, &tr) != 0 || (int32_t)res != 1351) {
        fprintf(stderr, "outlined_big(1) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 12;
    }
    if (call_i32(cdylib_call, h, "outlined_big", 2, &res, &tr) != 0 || (int32_t)res != 7777) {
        fprintf(stderr, "outlined_big(2) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 13;
    }
    // 8. Large-frame function succeeds on the main 8 MiB stack, and both deep recursion and
    // large-frame entry trap cleanly with TRAP_CALL_STACK (8) on a 128 KiB worker pthread.
    if (call_i32(cdylib_call, h, "big_frame", 0, &res, &tr) != 0 || (int32_t)res != 141) {
        fprintf(stderr, "main-stack big_frame() failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 16;
    }
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    if (pthread_attr_setstacksize(&attr, 128 * 1024) != 0) {
        fprintf(stderr, "pthread_attr_setstacksize(128 KiB) failed\n");
        return 17;
    }
    SmallStackArg sarg = { cdylib_call, h, -1 };
    if (pthread_create(&th, &attr, small_stack_worker, &sarg) != 0) {
        fprintf(stderr, "pthread_create failed\n");
        return 18;
    }
    pthread_attr_destroy(&attr);
    pthread_join(th, NULL);
    if (sarg.rc != 0) return sarg.rc;
#if defined(__linux__)
    uintptr_t base = (uintptr_t)mp;
#endif
    cdylib_drop(h);
#if defined(__linux__)
    if (argc > 2) {
        // Check that drop releases both the live memory and the growth reservation.
        size_t page = (size_t)sysconf(_SC_PAGESIZE);
        unsigned char resident;
        if (mincore((void *)base, page, &resident) != -1 || errno != ENOMEM ||
            mincore((void *)(base + 3 * ml - page), page, &resident) != -1 || errno != ENOMEM) {
            fprintf(stderr, "linear memory mapping survived drop\n");
            return 24;
        }
    }
#endif
    dlclose(dl);
    return 0;
}
