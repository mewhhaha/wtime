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

int main(int argc, char **argv) {
    assert(argc == 5);
    for (int n = 1; n <= 3; n++)
        check_pool(n, argv);
    return 0;
}
