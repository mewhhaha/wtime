#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <stddef.h>
#include <string.h>
#include <dlfcn.h>
#include <fenv.h>

typedef int32_t (*host_fn_t)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
typedef void *(*fn_new)(void *, host_fn_t, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call_export)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
typedef void (*fn_mem_data)(void *, uint8_t **, size_t *);
typedef int32_t (*fn_get_global)(void *, const uint8_t *, size_t, uint64_t *, uint8_t *);
typedef int32_t (*fn_set_global)(void *, const uint8_t *, size_t, uint64_t);
typedef int32_t (*fn_bind_ro)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*fn_bind_rw)(void *, uint32_t, uint8_t *, size_t);

typedef struct {
    uint32_t idx;
    uint64_t tok;
    uint64_t arg;
} HostLogEntry;

typedef struct {
    HostLogEntry log[256];
    size_t count;
} HostState;

static int32_t oracle_host_cb(void *u, void *ac, uint32_t idx, uint64_t tok, uint64_t arg, uint64_t *res) {
    (void)ac;
    HostState *hs = (HostState *)u;
    if (hs->count < 256) {
        hs->log[hs->count].idx = idx;
        hs->log[hs->count].tok = tok;
        hs->log[hs->count].arg = arg;
        hs->count++;
    }
    // Import index 1 fails the host call intentionally to test TRAP_HOST (19) parity!
    if (idx == 1) {
        return 1;
    }
    if (res) {
        *res = (arg ^ 0x55ULL) + (uint64_t)idx * 1000ULL;
    }
    return 0;
}

// A minimal Store embedder exercises the generated Store entry, bump probe and
// collector callback ABI. The callback commits more space in a fixed arena.
typedef struct {
    uint32_t version, flags;
    size_t ctx_size;
    const uint8_t *guest_start, *guest_end, *safepoints, *rodata, *metadata;
    size_t metadata_size;
    const void *init;
    const int32_t *defs, *host_tramps, *export_tramps;
} StoreDesc;
typedef uint32_t (*store_invoke)(void *, const void *, const uint64_t *, uint64_t *);
static _Alignas(16) uint8_t store_state[224], nursery[65536], memory[65536];
static unsigned collect_count;
static void put_word(void *base, size_t offset, uintptr_t word) {
    memcpy((uint8_t *)base + offset, &word, sizeof(word));
}
static uint32_t grow_nursery(void *store, uint64_t size, const void *safepoint) {
    uintptr_t cursor;
    memcpy(&cursor, store, sizeof(cursor));
    uintptr_t end = (uintptr_t)nursery + sizeof(nursery);
    if (!safepoint || cursor > end || size > end - cursor) return 12;
    uintptr_t limit = (cursor + size + 511) & ~(uintptr_t)511;
    put_word(store, 8, limit < end ? limit : end);
    collect_count++;
    return 0;
}
static int run_store(void *dl) {
    typedef void (*get_desc)(StoreDesc *);
    get_desc get = (get_desc)dlsym(dl, "wt_store_get_desc");
    if (!get) return 10;
    StoreDesc desc = {0};
    get(&desc);
    if (!desc.safepoints || !desc.defs || !desc.export_tramps || desc.ctx_size < 256) return 11;
    void *ctx = calloc(1, desc.ctx_size);
    if (!ctx) return 12;
    uint64_t mem_desc[] = {(uintptr_t)memory, sizeof(memory), 1, 0};
    uint64_t mem_desc_ptr = (uintptr_t)mem_desc;
    uint32_t type_headers[16] = {0};
    uint32_t interrupt = 0;
    put_word(ctx, 0, (uintptr_t)memory);
    put_word(ctx, 24, (uintptr_t)mem_desc);
    put_word(ctx, 144, (uintptr_t)store_state);
    put_word(ctx, 152, (uintptr_t)type_headers);
    put_word(ctx, 168, (uintptr_t)&mem_desc_ptr);
    put_word(ctx, 216, (uintptr_t)&interrupt);
    put_word(store_state, 0, (uintptr_t)nursery);
    put_word(store_state, 8, (uintptr_t)nursery); // Force the first GC slow path.
    put_word(store_state, 136, (uintptr_t)grow_nursery);

    printf("TEXT %zu\n", (size_t)(desc.guest_end - desc.guest_start));
    unsigned ordinal;
    unsigned long long input;
    while (scanf("%u %llx", &ordinal, &input) == 2) {
        const void *entry = (const uint8_t *)desc.defs + desc.defs[ordinal];
        // All exports share the same (i32)->i32 signature.
        store_invoke invoke = (store_invoke)((const uint8_t *)desc.export_tramps + desc.export_tramps[0]);
        uint64_t arg = input, result = 0xdeadbeefcafebabeULL;
        uint32_t trap = invoke(ctx, entry, &arg, &result);
        printf("%u %016llx\n", trap, (unsigned long long)result);
    }
    free(ctx);
    return collect_count > 1 ? 0 : 13;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    const int store_mode = argc > 2 && strcmp(argv[2], "--store") == 0;
    const int host_round_down = argc > 2 && !store_mode;
    if (host_round_down && fesetround(FE_DOWNWARD) != 0) return 5;
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 3; }
    if (store_mode) return run_store(dl);
    fn_new b_new = (fn_new)dlsym(dl, "wtime_aot_new");
    fn_drop b_drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call_export b_call = (fn_call_export)dlsym(dl, "wtime_aot_call_export");
    fn_mem_data b_mem = (fn_mem_data)dlsym(dl, "wtime_aot_mem_data");
    fn_get_global b_getg = (fn_get_global)dlsym(dl, "wtime_aot_get_global");
    fn_set_global b_setg = (fn_set_global)dlsym(dl, "wtime_aot_set_global");
    if (!b_new || !b_drop || !b_call || !b_mem || !b_getg || !b_setg) {
        fprintf(stderr, "missing export symbol\n");
        return 4;
    }

    HostState hs;
    memset(&hs, 0, sizeof(hs));
    uint8_t init_trap = 0;
    void *h = b_new(&hs, oracle_host_cb, 0, &init_trap);
    if (!h) {
        printf("NEW_FAIL %u\n", (unsigned)init_trap);
        dlclose(dl);
        return 0;
    }
    printf("NEW_OK\n");

    static uint8_t ro[65536], rw[65536];
    char line[512];
    while (fgets(line, sizeof(line), stdin)) {
        char cmd[32];
        if (sscanf(line, "%31s", cmd) != 1) continue;
        if (strcmp(cmd, "views") == 0) {
            fn_bind_ro bind_ro = (fn_bind_ro)dlsym(dl, "wtime_aot_bind_ro_memory");
            fn_bind_rw bind_rw = (fn_bind_rw)dlsym(dl, "wtime_aot_bind_rw_memory");
            for (size_t i = 0; i < sizeof(ro); i++) ro[i] = (uint8_t)(i * 13 + 19);
            if (!bind_ro || !bind_rw ||
                bind_ro(h, 1, ro, sizeof(ro)) || bind_rw(h, 2, rw, sizeof(rw))) return 7;
        } else if (strcmp(cmd, "call") == 0) {
            char name[128];
            unsigned long long arg = 0;
            if (sscanf(line, "%*s %127s %llx", name, &arg) != 2) continue;
            uint64_t res = 0xdeadbeefcafebabeULL;
            uint8_t tr = 0;
            hs.count = 0;
            int32_t rc = b_call(h, (const uint8_t *)name, strlen(name), (uint64_t)arg, &res, &tr);
            if (host_round_down && fegetround() != FE_DOWNWARD) return 6;
            printf("CALL %d %016llx %u %zu", rc, (unsigned long long)res, (unsigned)tr, hs.count);
            for (size_t i = 0; i < hs.count; i++) {
                printf(" %u:%016llx:%016llx", hs.log[i].idx,
                       (unsigned long long)hs.log[i].tok,
                       (unsigned long long)hs.log[i].arg);
            }
            printf("\n");
        } else if (strcmp(cmd, "getg") == 0) {
            char name[128];
            if (sscanf(line, "%*s %127s", name) != 1) continue;
            uint64_t val = 0;
            uint8_t kind = 255;
            int32_t rc = b_getg(h, (const uint8_t *)name, strlen(name), &val, &kind);
            printf("GLOBAL %d %u %016llx\n", rc, (unsigned)kind, (unsigned long long)val);
        } else if (strcmp(cmd, "mem") == 0) {
            unsigned long off = 0, len = 0;
            if (sscanf(line, "%*s %lu %lu", &off, &len) != 2) continue;
            uint8_t *mp = NULL;
            size_t ml = 0;
            b_mem(h, &mp, &ml);
            printf("MEM %zu ", ml);
            if (mp && off + len <= ml) {
                for (unsigned long i = 0; i < len; i++) {
                    printf("%02x", (unsigned)mp[off + i]);
                }
            }
            printf("\n");
        }
    }

    b_drop(h);
    dlclose(dl);
    return 0;
}
