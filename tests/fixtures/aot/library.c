// Test-only C caller for Library Protocol v1.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef int32_t (*callback)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *);
extern uint32_t wtime_aot_abi_version(void);
extern uint32_t wtime_aot_import_count(void);
extern int32_t wtime_aot_import_name(uint32_t, const char **, size_t *, const char **, size_t *);
extern int32_t wtime_aot_trap_message(uint8_t, const char **, size_t *);
extern void *wtime_aot_new(void *, callback, uint64_t, uint8_t *);
extern void wtime_aot_drop(void *);
extern int32_t wtime_aot_call_export(void *, const char *, size_t, uint64_t, uint64_t *, uint8_t *);
extern int32_t wtime_aot_call_allocate(void *, uint32_t, uint32_t *, uint8_t *);
extern int32_t wtime_aot_call_reset(void *, uint32_t, uint32_t *, uint8_t *);
extern int32_t wtime_aot_call_finish_invocation(void *, uint32_t *, uint8_t *);
extern void wtime_aot_mem_data(void *, uint8_t **, size_t *);
extern int64_t wtime_aot_mem_grow(void *, uint64_t);
extern int32_t wtime_aot_get_global(void *, const char *, size_t, uint64_t *, uint8_t *);
extern int32_t wtime_aot_set_global(void *, const char *, size_t, uint64_t);
extern void wtime_aot_active_mem_data(void *, uint8_t **, size_t *);
extern int32_t wtime_aot_active_get_global(void *, const char *, size_t, uint64_t *, uint8_t *);
extern int32_t wtime_aot_active_allocate(void *, uint32_t, uint32_t *, uint8_t *);
extern int32_t wtime_aot_active_reset(void *, uint32_t, uint32_t *, uint8_t *);

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "%d failed %s\n", __LINE__, #expr); return 1; } } while (0)

static int32_t host(void *opaque, void *active, uint32_t i, uint64_t tok, uint64_t arg, uint64_t *out) {
    void *h = *(void **)opaque;
    CHECK(i == 0 && tok == 0 && h);
    uint8_t *mem = NULL, kind = 255, trap = 0;
    size_t len = 0;
    uint64_t value = 0;
    uint32_t result[2] = {0, 0x1234};
    wtime_aot_active_mem_data(active, &mem, &len);
    CHECK(mem && len == 65536);
    mem[4] = 123;
    wtime_aot_mem_data(h, &mem, &len);
    CHECK(!mem && !len && wtime_aot_mem_grow(h, 1) == -1);
    CHECK(wtime_aot_get_global(h, "g_mut", 5, &value, &kind) == 1);
    CHECK(wtime_aot_set_global(h, "g_mut", 5, 0) == 1);
    CHECK(wtime_aot_call_export(h, "div_trap", 8, 1, &value, &trap) == 2 && trap == 19);
    wtime_aot_drop(h);
    CHECK(!wtime_aot_active_get_global(active, "g_mut", 5, &value, &kind) && kind == 0);
    if (!arg) return 1;
    if (value != 101) fprintf(stderr, "callback observed %llu, expected 101\n", (unsigned long long)value);
    CHECK(value == 101);
    CHECK(!wtime_aot_active_allocate(active, 10, result, &trap) && result[0] == 111);
    *out = arg * 2 + value + result[0];
    CHECK(!wtime_aot_active_reset(active, 111, result, &trap) && result[0] == 112);
    CHECK(result[1] == 0x1234);
    return 0;
}

int main(void) {
    CHECK(wtime_aot_abi_version() == 1 && wtime_aot_import_count() == 1);
    const char *s = NULL, *module = NULL;
    size_t n = 0, m = 0;
    CHECK(!wtime_aot_import_name(0, &module, &m, &s, &n));
    CHECK(m == 3 && !memcmp(module, "env", 3) && n == 2 && !memcmp(s, "cb", 2));
    CHECK(wtime_aot_import_name(1, NULL, NULL, NULL, NULL) == 1);
    uint8_t trap = 0, kind = 255;
    uint64_t value = 0;
    uint32_t result[2] = {0, 0x5678};
    void *h = wtime_aot_new(&h, host, 2, &trap);
    void *other = wtime_aot_new(NULL, NULL, 0, &trap);
    CHECK(h && other);
    CHECK(!wtime_aot_call_export(h, "choose", 6, 0, &value, &trap) && value == 83);
    CHECK(!wtime_aot_call_export(h, "choose", 6, 1, &value, &trap) && value == 6);
    CHECK(!wtime_aot_call_export(h, "choose", 6, 2, &value, &trap) && value == 5);
    CHECK(!wtime_aot_call_export(h, "init", 4, 0, &value, &trap) && value == 65);
    CHECK(wtime_aot_call_export(h, "init", 4, 0, &value, &trap) == 1 && trap == 2);
    CHECK(!wtime_aot_call_export(other, "init", 4, 0, &value, &trap) && value == 65);
    CHECK(!wtime_aot_call_export(h, "call_cb", 7, 5, &value, &trap) && value == 222);
    CHECK(!wtime_aot_call_allocate(h, 9, result, &trap) && result[0] == 120);
    CHECK(!wtime_aot_call_reset(h, 50, result, &trap) && result[0] == 51);
    CHECK(!wtime_aot_call_finish_invocation(h, result, &trap) && result[0] == 50);
    CHECK(result[1] == 0x5678);
    CHECK(!wtime_aot_get_global(h, "g_neg", 5, &value, &kind) && value == 0xfffffffb);
    CHECK(wtime_aot_set_global(h, "g_neg", 5, 0) == 1);
    CHECK(!wtime_aot_get_global(h, "g_i64", 5, &value, &kind) && value == 0x1122334455667788 && kind == 1);
    CHECK(!wtime_aot_get_global(other, "g_mut", 5, &value, &kind) && value == 100);
    CHECK(wtime_aot_call_export(h, "load", 4, 4, &value, &trap) == 3);
    CHECK(!wtime_aot_call_export(h, "load\0byte", 9, 4, &value, &trap) && value == 123);
    CHECK(!wtime_aot_call_export(other, "load\0byte", 9, 4, &value, &trap) && value == 0);
    CHECK(wtime_aot_call_export(h, "load\0byte", 9, 65536, &value, &trap) == 1 && trap == 2);
    CHECK(wtime_aot_call_export(h, "call_cb", 7, 0, &value, &trap) == 2 && trap == 19);
    CHECK(wtime_aot_mem_grow(h, 1) == 1 && wtime_aot_mem_grow(h, 1) == -1);
    CHECK(!wtime_aot_call_export(h, "load\0byte", 9, 65536, &value, &trap) && value == 0);
    CHECK(wtime_aot_call_export(h, "div_trap", 8, 0, &value, &trap) == 1 && trap == 5);
    CHECK(!wtime_aot_trap_message(trap, &s, &n));
    CHECK(n == strlen("Trap: integer divide by zero") && !memcmp(s, "Trap: integer divide by zero", n));
    CHECK(!wtime_aot_call_export(h, "div_trap", 8, 4, &value, &trap) && value == 25);
    wtime_aot_drop(h);
    wtime_aot_drop(other);
    wtime_aot_drop(NULL);
    return 0;
}
