// Additional Rust backend coverage for extended SIMD loads and concurrent workers.
#include <assert.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef int32_t (*HostFn)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
extern void *wtime_aot_new(void *, HostFn, uint64_t, uint8_t *);
extern void wtime_aot_drop(void *);
extern void wtime_aot_mem_data(void *, uint8_t **, size_t *);
extern int32_t wtime_aot_bind_ro_memory(void *, uint32_t, const uint8_t *, size_t);
extern int32_t wtime_aot_bind_rw_memory(void *, uint32_t, uint8_t *, size_t);
extern int32_t wtime_aot_unbind_ro_memory(void *, uint32_t);
extern int32_t wtime_aot_unbind_rw_memory(void *, uint32_t);
extern int32_t wtime_aot_call_export(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
extern int32_t wtime_aot_call_pure_worker(void *, uint32_t, const uint64_t *, uint64_t *, uint8_t *);

struct job {
    void *active;
    uint64_t offset;
    uint8_t expected;
};

static void *run(void *arg) {
    struct job *job = arg;
    uint64_t args[4] = {job->offset, 16 + job->offset, 0, 0}, result = 0;
    uint8_t trap = 0;
    assert(wtime_aot_call_pure_worker(job->active, 1, args, &result, &trap) == 0);
    assert(result == job->expected);
    return NULL;
}

static int32_t dispatch(void *user, void *active, uint32_t idx, uint64_t tok,
                        uint64_t bits, uint64_t *out) {
    const uint8_t *ro = user;
    struct job jobs[2] = {{active, 0, ro[0]}, {active, 1, ro[1]}};
    pthread_t workers[2];
    for (unsigned i = 0; i < 2; ++i)
        assert(pthread_create(&workers[i], NULL, run, &jobs[i]) == 0);
    for (unsigned i = 0; i < 2; ++i)
        assert(pthread_join(workers[i], NULL) == 0);
    *out = bits;
    return 0;
}

int main(void) {
    uint8_t ro[16], rw[16], trap = 0;
    for (unsigned i = 0; i < sizeof ro; ++i)
        ro[i] = (uint8_t)(0x80 + i);
    void *h = wtime_aot_new(ro, dispatch, 3, &trap);
    assert(h);
    uint64_t result, args[4] = {0};
    void *inactive[2] = {h, NULL};
    assert(wtime_aot_call_pure_worker(inactive, 0, args, &result, &trap) == 2 && trap == 19);
    assert(wtime_aot_bind_ro_memory(h, 1, ro, sizeof ro) == 0);
    assert(wtime_aot_bind_rw_memory(h, 2, rw, sizeof rw) == 0);
    for (unsigned op = 1; op <= 0x5d; ++op) {
        if (op > 10 && op < 0x5c)
            continue;
        char name[16];
        snprintf(name, sizeof name, "simd%u", op);
        uint8_t expected[16] = {0};
        unsigned n;
        if (op <= 6) {
            unsigned width = 1u << ((op - 1) / 2);
            n = 8;
            for (unsigned j = 0; j < n; j += width) {
                memcpy(expected + 2*j, ro + sizeof ro - n + j, width);
                memset(expected + 2*j + width, (op & 1) ? 0xff : 0, width);
            }
        } else {
            n = op <= 10 ? 1u << (op - 7) : op == 0x5c ? 4 : 8;
            for (unsigned j = 0; j < (op <= 10 ? 16 : n); j += n)
                memcpy(expected + j, ro + sizeof ro - n, n);
        }
        // The instruction adds one to the dynamic address.
        unsigned last = sizeof ro - n - 1;
        assert(wtime_aot_call_export(h, (uint8_t *)name, strlen(name), last, &result, &trap) == 0);
        assert(memcmp(expected, rw, 16) == 0);
        assert(wtime_aot_call_export(h, (uint8_t *)name, strlen(name), last + 1, &result, &trap) == 1);
        assert(trap == 2 && memcmp(expected, rw, 16) == 0);
    }
    assert(wtime_aot_unbind_rw_memory(h, 2) == 0);
    assert(wtime_aot_call_export(h, (const uint8_t *)"dispatch", 8, 0, &result, &trap) == 0);
    uint8_t *mem;
    size_t len;
    wtime_aot_mem_data(h, &mem, &len);
    assert(len == 65536 && memcmp(mem + 16, ro, 2) == 0);
    assert(wtime_aot_unbind_ro_memory(h, 1) == 0);
    assert(wtime_aot_bind_rw_memory(h, 2, ro, sizeof ro) == 0);
    wtime_aot_drop(h);
    return 0;
}
