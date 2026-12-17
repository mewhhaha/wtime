/* Each instance wrapper lives until its own delete. The Store and its
 * instance slot can be released independently, including with pooling. */
#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static void rejected(wtime_error_t *e) {
    assert(e && strstr(wtime_error_message(e), "Instance belongs to another Store"));
    puts(wtime_error_message(e));
    wtime_error_delete(e);
}

static void foreign(wtime_store_t *s, wtime_instance_t *i) {
    int32_t x = -1;
    wtime_val_t result = {WTIME_I32, {.i32 = 1234}};
    uint8_t value = 99;
    rejected(wtime_instance_call_i32_i32_to_i32(s, i, "add", 1, 2, &x));
    rejected(wtime_instance_call(s, i, "grow", NULL, 0, &result, 1));
    rejected(wtime_instance_memory_read(s, i, NULL, 0, &value, 1));
    rejected(wtime_instance_memory_write(s, i, NULL, 0, &value, 1));
    assert(value == 99 && x == -1 && result.kind == WTIME_I32 && result.of.i32 == 1234);
}

static void check(const uint8_t *bytes, size_t n, unsigned flags) {
    wtime_error_t *err = NULL;
    wtime_config_t *cfg = wtime_config_new();
    assert(cfg);
    wtime_config_pooling(cfg, flags & 1, 3);
    wtime_config_consume_fuel(cfg, flags & 2);
    wtime_config_epoch_interruption(cfg, flags & 4);
    wtime_engine_t *eng = wtime_engine_new(cfg, &err);
    assert(eng && !err);
    wtime_config_delete(cfg);
    wtime_module_t *m = wtime_module_new(eng, bytes, n, &err);
    assert(m && !err);
    wtime_store_t *s = wtime_store_new(eng, &err);
    assert(s && !err);
    if (flags & 2) assert(!wtime_store_set_fuel(s, 100000));
    if (flags & 4) assert(!wtime_store_set_epoch_deadline(s, 10));
    wtime_instance_t *i = wtime_instance_new(s, m, &err);
    assert(i && !err);
    wtime_store_t *other = wtime_store_new(eng, &err);
    assert(other && !err);
    foreign(other, i);
    wtime_store_delete(s);

    wtime_store_t *next = wtime_store_new(eng, &err);
    assert(next && !err);
    if (flags & 2) assert(!wtime_store_set_fuel(next, 100000));
    if (flags & 4) assert(!wtime_store_set_epoch_deadline(next, 10));
    wtime_instance_t *j = wtime_instance_new(next, m, &err);
    assert(j && !err);
    wtime_store_delete(other);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
    foreign(next, i);
    wtime_instance_delete(i);

    int32_t total;
    uint8_t value = 99;
    wtime_val_t pages;
    assert(!wtime_instance_memory_read(next, j, NULL, 0, &value, 1) && value == 0);
    assert(!wtime_instance_call(next, j, "grow", NULL, 0, &pages, 1) && pages.of.i32 == 1);
    assert(!wtime_instance_call_i32_i32_to_i32(next, j, "add", 32, 10, &total) && total == 42);
    wtime_instance_delete(j);
    wtime_store_delete(next);
}

int main(int argc, char **argv) {
    assert(argc == 2);
    FILE *input = fopen(argv[1], "rb");
    assert(input);
    uint8_t bytes[4096];
    size_t n = fread(bytes, 1, sizeof(bytes), input);
    assert(n && feof(input));
    fclose(input);
    for (unsigned flags = 0; flags < 8; flags++) check(bytes, n, flags);
}
