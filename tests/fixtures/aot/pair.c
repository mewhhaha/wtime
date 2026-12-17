// Exercise the original codegen test's two indirect pair results and
// propagation of an externref from an exported function to the host.
#include <assert.h>
#include <stdint.h>
#include <stddef.h>

typedef int32_t (*callback)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
extern void *wtime_aot_new(void *, callback, uint64_t, uint8_t *);
extern int32_t wtime_aot_call_export(void *, const char *, size_t, uint64_t, uint64_t *, uint8_t *);
extern int32_t wtime_aot_call_allocate(void *, uint32_t, uint32_t *, uint8_t *);
extern void wtime_aot_drop(void *);

static int32_t called(void *data, void *active, uint32_t i, uint64_t token, uint64_t arg, uint64_t *out) {
    assert(active && i == 0 && token == 0x123456789ULL && arg == 0);
    *(int *)data += 1;
    *out = 17;
    return 0;
}

int main(void) {
    int calls = 0;
    uint8_t trap = 0;
    uint64_t result = 0;
    uint32_t addr = 0;
    void *h = wtime_aot_new(&calls, called, 1, &trap);
    assert(h && !trap);
    assert(wtime_aot_call_export(h, "main", 4, 0x123456789ULL, &result, &trap) == 0);
    assert(calls == 1 && !trap);
    assert(wtime_aot_call_allocate(h, 123, &addr, &trap) == 0 && addr == 123);
    wtime_aot_drop(h);
    return 0;
}
