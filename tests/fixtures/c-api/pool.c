#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static void expect(wtime_error_t *e, const char *text) {
    if (!text) {
        assert(!e);
        return;
    }
    if (!e || strcmp(wtime_error_message(e), text))
        fprintf(stderr, "expected %s, got %s\n", text, e ? wtime_error_message(e) : "success");
    assert(e && !strcmp(wtime_error_message(e), text));
    wtime_error_delete(e);
}

static size_t read_file(const char *path, uint8_t *bytes) {
    FILE *f = fopen(path, "rb");
    assert(f);
    size_t n = fread(bytes, 1, 65536, f);
    assert(n && feof(f));
    fclose(f);
    return n;
}

static void denied(wtime_store_t *s, wtime_module_t *m, const char *text) {
    wtime_error_t *e = NULL;
    assert(!wtime_instance_new(s, m, &e));
    expect(e, text);
}

static const char stores[] = "maximum concurrent stores limit of 1 reached";
static const char instances[] = "maximum concurrent core instances limit of 1 reached";

static void check_pool(int capacity, char **argv) {
    wtime_config_t *c = wtime_config_new();
    wtime_config_pooling(c, true, capacity);
    wtime_error_t *e = NULL;
    wtime_engine_t *eng = wtime_engine_new(c, &e);
    assert(eng && !e);
    wtime_config_delete(c);
    uint8_t bytes[65536];
    wtime_module_t *m = wtime_module_new(eng, bytes, read_file(argv[1], bytes), &e);
    assert(m && !e);
    wtime_module_t *trap = wtime_module_new(eng, bytes, read_file(argv[2], bytes), &e);
    assert(trap && !e);
    wtime_module_t *p1 = wtime_module_new(eng, bytes, read_file(argv[3], bytes), &e);
    assert(p1 && !e);
    wtime_component_t *p2 = wtime_component_new(eng, bytes, read_file(argv[4], bytes), &e);
    assert(p2 && !e);
    wtime_wasi_config_t *cfg = wtime_wasi_config_new();
    wtime_wasi_config_capture_stdout(cfg, true);
    wtime_store_t *other = wtime_store_new(eng, &e);
    assert(other && !e);
    for (int i = 0; i < 5; i++) {
        wtime_store_t *s = wtime_store_new(eng, &e);
        assert(s && !e);
        if (capacity == 1) {
            // An import failure keeps only the Store reservation.
            denied(s, p1, "import count mismatch: expected 2, got 0");
            denied(other, m, stores);
        }
        wtime_instance_t *x = wtime_instance_new(s, m, &e);
        assert(x && !e);
        wtime_val_t old;
        assert(!wtime_instance_call(s, x, "grow", NULL, 0, &old, 1) && old.of.i32 == 1);
        for (size_t pos = 0; pos < 8 * 65536; pos += 65536) {
            uint8_t value = 99;
            assert(!wtime_instance_memory_read(s, x, "memory", pos, &value, 1) && value == 0);
            value = (uint8_t)(i + 1);
            assert(!wtime_instance_memory_write(s, x, "memory", pos, &value, 1));
        }
        wtime_instance_delete(x);
        if (capacity == 1) {
            denied(s, m, instances);
            denied(other, m, stores);
        }
        wtime_wasi_result_t out;
        expect(wtime_run_wasi_p1(eng, p1, cfg, &out), capacity == 1 ? stores : NULL);
        if (capacity != 1)
            assert(out.exit_code == 7);
        wtime_wasi_result_delete(&out);
        expect(wtime_run_wasi_p2_command(eng, p2, cfg, &out),
               capacity == 1 ? stores : capacity == 2 ? "maximum concurrent core instances limit of 2 reached" : NULL);
        if (capacity > 2)
            assert(out.exit_code == 0);
        wtime_wasi_result_delete(&out);
        wtime_store_delete(s);
    }
    // A start trap comes after publication and retains both reservations.
    denied(other, trap, "unreachable");
    if (capacity == 1)
        denied(other, m, instances);
    wtime_store_delete(other);
    wtime_wasi_result_t out;
    expect(wtime_run_wasi_p2_command(eng, p2, cfg, &out), capacity == 1 ? instances : NULL);
    wtime_wasi_result_delete(&out);
    wtime_wasi_config_delete(cfg);
    wtime_component_delete(p2);
    wtime_module_delete(p1);
    wtime_module_delete(trap);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
}

// A module can exhaust memories or tables before exhausting instance
// slots. The limits cover all Stores on an Engine, including WASI calls.
static void check_resources(int tables, const char *p1_file, const char *p2_file) {
    const char *full = tables ? "maximum concurrent tables limit of 4 reached"
                              : "maximum concurrent memories limit of 4 reached";
    const char *too_many = tables ? "pool max_tables_per_module exceeded"
                                  : "pool max_memories_per_module exceeded";
    wtime_config_t *config = wtime_config_new();
    wtime_config_pooling(config, true, 4);
    wtime_error_t *e = NULL;
    wtime_engine_t *eng = wtime_engine_new(config, &e);
    assert(eng && !e);
    wtime_config_delete(config);
    uint8_t bytes[65536];
    wtime_module_t *p1 = wtime_module_new(eng, bytes, read_file(p1_file, bytes), &e);
    assert(p1 && !e);
    size_t off = read_file(p2_file, bytes);
    assert(off + 64 < sizeof(bytes));
    uint8_t *core = bytes + off + 2;
    memcpy(core, "\0asm\1\0\0\0", 8);
    core[8] = tables ? 4 : 5;
    for (unsigned count = 5; count >= 2; --count) {
        size_t n = 11;
        for (unsigned i = 0; i < count; ++i) {
            if (tables) core[n++] = 0x70;
            core[n++] = 0;
            core[n++] = 1;
        }
        core[9] = n - 10;
        core[10] = count;
        bytes[off] = 1;
        bytes[off+1] = n;
        // Instantiate the third module of the Preview 2 command.
        memcpy(core+n, "\2\4\1\0\2\0", 6);
        size_t size = off + 2 + n + 6;
        wtime_module_t *m = wtime_module_new(eng, core, n, &e);
        if (count == 5) {
            assert(!m);
            expect(e, too_many);
            assert(!wtime_component_new(eng, bytes, size, &e));
            expect(e, too_many);
            wtime_engine_t *plain = wtime_engine_new(NULL, &e);
            assert(plain && !e);
            m = wtime_module_new(plain, core, n, &e);
            assert(m && !e);
            wtime_bytes_t image;
            expect(wtime_module_serialize(m, &image), NULL);
            assert(!wtime_module_deserialize(eng, image.data, image.len, &e));
            expect(e, too_many);
            wtime_bytes_delete(&image);
            wtime_module_delete(m);
            wtime_component_t *bundle = wtime_component_new(plain, bytes, size, &e);
            assert(bundle && !e);
            expect(wtime_component_serialize(bundle, &image), NULL);
            assert(!wtime_component_deserialize(eng, image.data, image.len, &e));
            expect(e, too_many);
            wtime_bytes_delete(&image);
            wtime_component_delete(bundle);
            wtime_engine_delete(plain);
            continue;
        }
        assert(m && !e);
        wtime_component_t *p2 = wtime_component_new(eng, bytes, size, &e);
        assert(p2 && !e);
        wtime_wasi_config_t *cfg = wtime_wasi_config_new();
        wtime_wasi_config_capture_stdout(cfg, true);
        wtime_store_t *s = wtime_store_new(eng, &e);
        assert(s && !e);
        wtime_store_t *other = wtime_store_new(eng, &e);
        assert(other && !e);
        wtime_instance_t *x = wtime_instance_new(s, m, &e);
        assert(x && !e);
        wtime_instance_delete(x);
        // A live Store keeps the allocations even after the handle is gone.
        if (count > 2) denied(other, m, full);
        wtime_wasi_result_t out;
        expect(wtime_run_wasi_p1(eng, p1, cfg, &out), !tables && count == 4 ? full : NULL);
        wtime_wasi_result_delete(&out);
        expect(wtime_run_wasi_p2_command(eng, p2, cfg, &out), tables && count == 2 ? NULL : full);
        wtime_wasi_result_delete(&out);
        wtime_store_delete(s);
        // A Preview 2 stdio write also needs a Preview 1 bridge memory.
        expect(wtime_run_wasi_p2_command(eng, p2, cfg, &out), !tables && count >= 3 ? full : NULL);
        wtime_wasi_result_delete(&out);
        x = wtime_instance_new(other, m, &e);
        assert(x && !e);
        wtime_instance_delete(x);
        wtime_store_delete(other);
        wtime_wasi_config_delete(cfg);
        wtime_component_delete(p2);
        wtime_module_delete(m);
    }
    wtime_module_delete(p1);
    wtime_engine_delete(eng);
}

int main(int argc, char **argv) {
    assert(argc == 5);
    check_resources(0, argv[3], argv[4]);
    check_resources(1, argv[3], argv[4]);
    for (int n = 1; n <= 3; n++)
        check_pool(n, argv);
    return 0;
}
