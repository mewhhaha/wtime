// Drives each compiled module through exactly the same external ABI.
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(x)                                                                                   \
    do {                                                                                           \
        if (!(x)) {                                                                                \
            fprintf(stderr, "line %d: %s\n", __LINE__, #x);                                        \
            abort();                                                                               \
        }                                                                                          \
    } while (0)
typedef int32_t (*Callback)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
static void *(*create)(void *, Callback, uint64_t, uint8_t *);
static void (*destroy)(void *);
static void (*mem_data)(void *, uint8_t **, size_t *);
static int32_t (*bind_ro)(void *, uint32_t, const uint8_t *, size_t);
static int32_t (*bind_rw)(void *, uint32_t, uint8_t *, size_t);
static int32_t (*unbind_ro)(void *, uint32_t), (*unbind_rw)(void *, uint32_t);
static int32_t (*call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
static int32_t (*worker)(void *, uint32_t, const uint64_t *, uint64_t *, uint8_t *);
static void *h;
static uint8_t *guest;
static unsigned callbacks;
static int expect_blocked;

static int32_t inspect(void *u, void *active, uint32_t idx, uint64_t tok, uint64_t arg,
                       uint64_t *out) {
    (void)u;
    (void)idx;
    (void)tok;
    ++callbacks;
    CHECK(bind_rw(h, 2, NULL, 0) == 1 && unbind_rw(h, 2) == 1);
    CHECK(bind_ro(h, 1, NULL, 0) == 1 && unbind_ro(h, 1) == 1);
    uint64_t args[4] = {23}, result = 89;
    uint8_t trap = 0;
    int32_t rc = worker(active, 0, args, &result, &trap);
    if (expect_blocked) {
        CHECK(rc == 2 && trap == 19 && result == 89);
    } else {
        CHECK(rc == 0 && result == 23);
    }
    *out = arg;
    return 0;
}

static uint64_t invoke(const char *name, uint64_t arg, int want_rc) {
    uint64_t result = UINT64_MAX;
    uint8_t trap = 0;
    int rc = call(h, (const uint8_t *)name, strlen(name), arg, &result, &trap);
    if (rc != want_rc)
        fprintf(stderr, "%s(%llu): rc %d, trap %u\n", name, (unsigned long long)arg, rc, trap);
    CHECK(rc == want_rc);
    if (rc)
        CHECK(trap == (rc == 2 ? 19 : 2) && result == UINT64_MAX);
    return result;
}

static void offsets(uint32_t dst, uint32_t src) {
    memcpy(guest, &dst, 4);
    memcpy(guest + 4, &src, 4);
}

int main(int argc, char **argv) {
    CHECK(argc == 3);
    void *dl = dlopen(argv[1], RTLD_NOW);
    CHECK(dl);
#define LOAD(f, suffix)                                                                            \
    do {                                                                                           \
        f = dlsym(dl, "wtime_aot_" suffix);                                                         \
        CHECK(f);                                                                                  \
    } while (0)
    LOAD(create, "new");
    LOAD(destroy, "drop");
    LOAD(mem_data, "mem_data");
    LOAD(call, "call_export");
    LOAD(worker, "call_pure_worker");
    LOAD(bind_ro, "bind_ro_memory");
    LOAD(bind_rw, "bind_rw_memory");
    LOAD(unbind_ro, "unbind_ro_memory");
    LOAD(unbind_rw, "unbind_rw_memory");
    uint8_t trap = 0;
    h = create(NULL, inspect, 3, &trap);
    CHECK(h);
    size_t guest_len;
    mem_data(h, &guest, &guest_len);
    CHECK(guest && guest_len == 65536);

    uint8_t arena[160];
    for (unsigned i = 0; i < sizeof arena; ++i)
        arena[i] = (uint8_t)(i + 1);
    uint8_t *ro = arena + 32, *rw = ro + 32, *rw2 = arena;
    CHECK(bind_rw(NULL, 2, rw, 32) == 1 && unbind_rw(NULL, 2) == 1);
    CHECK(bind_rw(h, 2, NULL, 1) == 1 && bind_ro(h, 1, NULL, 1) == 1);
    CHECK(bind_rw(h, 1, rw, 32) == 1 && bind_ro(h, 2, ro, 32) == 1);
    CHECK(unbind_rw(h, 1) == 1 && unbind_ro(h, 2) == 1);
    CHECK(bind_ro(h, 1, ro, 32) == 0 && bind_ro(h, 4, ro + 1, 16) == 0);
    CHECK(bind_rw(h, 2, ro + 31, 2) == 1);
    CHECK(bind_rw(h, 2, rw, 32) == 0 && bind_rw(h, 3, rw2, 32) == 0);
    CHECK(bind_ro(h, 1, rw + 31, 2) == 1 && bind_rw(h, 3, rw + 1, 1) == 1);
    CHECK(bind_rw(h, 2, rw, 65537) == 1);
    CHECK(bind_ro(h, 1, ro, 65537) == 1);
    CHECK(bind_ro(h, 1, (const uint8_t *)(UINTPTR_MAX - 2), 3) == 1);
    CHECK(bind_rw(h, 2, (uint8_t *)(UINTPTR_MAX - 2), 3) == 1);
    for (size_t off = 7; off < 3 * guest_len; off += guest_len) {
        uint8_t *alias = (uint8_t *)((uintptr_t)guest + off);
        CHECK(bind_rw(h, 2, alias, 1) == 1);
        CHECK(bind_ro(h, 1, alias, 1) == 1);
    }

    if (!strcmp(argv[2], "x64-guard")) {
        uint8_t *guard_page = (uint8_t *)((uintptr_t)guest + ((uintptr_t)1 << 32));
        CHECK(bind_rw(h, 2, guard_page, 1) == 1);
    }

    // Only the destination bytes change, even for adjacent or reverse-address bindings.
    uint8_t *base[] = {guest, ro, rw, rw2};
    const int dirs[][2] = {{0, 0}, {0, 1}, {0, 2}, {2, 0}, {2, 1}, {2, 2}, {3, 2}};
    for (unsigned i = 0; i < sizeof dirs / sizeof dirs[0]; ++i) {
        int d = dirs[i][0], s = dirs[i][1];
        char name[16];
        snprintf(name, sizeof name, "copy%d%d", d, s);
        uint32_t d0 = d ? 2 : 20, s0 = s ? 3 : 32;
        size_t dl = d ? 32 : guest_len, sl = s ? 32 : guest_len;
        uint8_t expected[12];
        for (unsigned j = 0; j < sizeof expected; ++j)
            base[s][s0 + j] = (uint8_t)(i * 13 + j);
        memcpy(expected, base[s] + s0, sizeof expected);
        offsets(d0, s0);
        CHECK(invoke(name, sizeof expected, 0) == sizeof expected);
        CHECK(memcmp(base[d] + d0, expected, sizeof expected) == 0);
        // Snapshot the whole destination after writing the control words into mem0.
        uint8_t before[65536];
        const uint32_t bad_offsets[][3] = {
            {dl - 1, s0, 2}, {d0, sl - 1, 2}, {dl + 1, sl, 0}, {dl, sl + 1, 0}};
        for (unsigned j = 0; j < 4; ++j) {
            offsets(bad_offsets[j][0], bad_offsets[j][1]);
            memcpy(before, base[d], dl);
            invoke(name, bad_offsets[j][2], 1);
            CHECK(memcmp(before, base[d], dl) == 0);
        }
        offsets(dl, sl);
        invoke(name, 0, 0);
    }
    // Same RW interval, overlapping in both directions. Compare all bytes including canaries.
    for (int dir = 0; dir < 2; ++dir) {
        uint8_t expected[32];
        memcpy(expected, rw, 32);
        memmove(expected + dir, expected + 1 - dir, 26);
        offsets(dir, 1 - dir);
        invoke("copy22", 26, 0);
        CHECK(memcmp(rw, expected, 32) == 0);
    }
    CHECK(invoke("scalar", 28, 0) == 42 && rw[28] == 42);
    uint8_t canaries[sizeof arena];
    memcpy(canaries, arena, sizeof arena);
    invoke("scalar", 29, 1);
    CHECK(!memcmp(arena, canaries, sizeof arena));
    CHECK(invoke("vector", 16, 0) == ro[15] && !memcmp(rw + 16, ro, 16));
    memcpy(canaries, arena, sizeof arena);
    invoke("vector", 17, 1);
    CHECK(!memcmp(arena, canaries, sizeof arena));
    CHECK(invoke("lane", 31, 0) == ro[1] && rw[31] == ro[1]);
    invoke("lane", 32, 1);
    offsets(27, 0);
    invoke("fill", 5, 0);
    for (unsigned i = 27; i < 32; ++i)
        CHECK(rw[i] == 33);
    offsets(31, 0);
    memcpy(canaries, arena, sizeof arena);
    invoke("fill", 2, 1);
    CHECK(!memcmp(arena, canaries, sizeof arena));
    offsets(32, 0);
    invoke("fill", 0, 0);
    offsets(33, 0);
    invoke("fill", 0, 1);

    CHECK(unbind_rw(h, 2) == 0);
    invoke("scalar", 0, 1);
    CHECK(bind_rw(h, 2, rw, 32) == 0 && invoke("scalar", 0, 0) == 42);
    expect_blocked = 1;
    invoke("dispatch", 1, 2);
    CHECK(callbacks == 0);
    invoke("inspect", 1, 0);
    CHECK(callbacks == 1);
    CHECK(bind_rw(h, 2, NULL, 0) == 0 && unbind_rw(h, 3) == 0);
    offsets(0, 0);
    invoke("copy22", 0, 0);
    invoke("scalar", 0, 1);
    invoke("dispatch", 1, 2);
    CHECK(callbacks == 1);
    invoke("inspect", 1, 0);
    CHECK(callbacks == 2);
    // Exact declared maximum and memory.size, followed by unconditional release.
    static uint8_t full[65536];
    CHECK(bind_rw(h, 2, full, sizeof full) == 0 && invoke("size", 0, 0) == 1);
    CHECK(unbind_rw(h, 2) == 0 && invoke("size", 0, 0) == 0);
    expect_blocked = 0;
    invoke("inspect", 1, 0);
    invoke("dispatch", 1, 0);
    CHECK(callbacks == 4);
    destroy(h);
    dlclose(dl);
    return 0;
}
