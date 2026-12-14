#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static int32_t call(wtime_store_t *s, wtime_instance_t *i, const char *name) {
    wtime_val_t v;
    assert(!wtime_instance_call(s, i, name, NULL, 0, &v, 1));
    assert(v.kind == WTIME_I32);
    return v.of.i32;
}

static wtime_instance_t *instantiate(wtime_store_t *s, wtime_module_t *m) {
    wtime_error_t *e = NULL;
    wtime_instance_t *i = wtime_instance_new(s, m, &e);
    assert(i && !e);
    return i;
}

int main(int argc, char **argv) {
    assert(argc == 2 || argc == 3);
    int byte_pages = argc == 3;
    int32_t initial = byte_pages ? 3 : 1;
    size_t offset = byte_pages ? 3 : 70000;
    FILE *f = fopen(argv[1], "rb");
    assert(f);
    uint8_t bytes[4096];
    size_t n = fread(bytes, 1, sizeof(bytes), f);
    assert(n > 0 && feof(f));
    fclose(f);
    wtime_error_t *e = NULL;
    wtime_engine_t *eng = wtime_engine_new(NULL, &e);
    assert(eng && !e);
    wtime_module_t *m = wtime_module_new(eng, bytes, n, &e);
    assert(m && !e);
    wtime_store_t *s = wtime_store_new(eng, &e);
    assert(s && !e);
    wtime_instance_t *i = instantiate(s, m);
    wtime_instance_t *j = instantiate(s, m);
    assert(call(s, i, "next") == 6);
    assert(call(s, j, "grow") == initial);
    uint8_t value = 81;
    assert(!wtime_instance_memory_write(s, j, NULL, offset, &value, 1));
    wtime_snapshot_t *snap = wtime_store_capture_snapshot(s, &e);
    assert(snap && !e && wtime_snapshot_heap_bytes(snap) == 0);
    wtime_instance_delete(i);
    wtime_instance_delete(j);
    wtime_store_delete(s);

    wtime_bytes_t wire;
    assert(!wtime_snapshot_to_bytes(snap, &wire));
    wtime_snapshot_delete(snap);
    assert(wire.len > 4096);
    wire.data[10] ^= 1;
    assert(!wtime_snapshot_from_bytes(wire.data, wire.len, &e));
    assert(e && !strcmp(wtime_error_message(e), "StoreSnapshot SHA-256 checksum mismatch"));
    wtime_error_delete(e);
    wire.data[10] ^= 1;
    e = NULL;
    snap = wtime_snapshot_from_bytes(wire.data, wire.len, &e);
    assert(snap && !e);
    wtime_bytes_delete(&wire);

    s = wtime_store_new(eng, &e);
    assert(s && !e);
    i = instantiate(s, m);
    e = wtime_store_restore_snapshot(s, snap);
    assert(e && strstr(wtime_error_message(e), "instance count mismatch"));
    wtime_error_delete(e);
    assert(call(s, i, "next") == 6);
    assert(call(s, i, "grow") == initial);
    assert(!wtime_instance_memory_write(s, i, NULL, offset, &value, 1));
    j = instantiate(s, m);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
    assert(!wtime_store_restore_snapshot(s, snap));
    assert(call(s, i, "next") == 7 && call(s, j, "next") == 6);
    assert(!wtime_instance_memory_read(s, i, NULL, offset, &value, 1) && value == 0);
    assert(!wtime_instance_memory_read(s, j, NULL, offset, &value, 1) && value == 81);
    if (byte_pages) {
        e = wtime_instance_memory_read(s, j, NULL, 4, &value, 1);
        assert(e);
        wtime_error_delete(e);
    }
    assert(!wtime_store_restore_snapshot(s, snap));
    assert(call(s, i, "next") == 7 && call(s, j, "next") == 6);
    wtime_instance_delete(i);
    wtime_instance_delete(j);
    wtime_store_delete(s);
    wtime_snapshot_delete(snap);
    return 0;
}
