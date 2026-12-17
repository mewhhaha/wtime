#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static int drops;
static int calls;
static void drop(void *data) {
    assert(data == &calls);
    ++drops;
}

static wtime_error_t *convert(void *data, const wtime_val_t *args, size_t np,
                              wtime_val_t *results, size_t nr) {
    assert(data == &calls && np == 2 && nr == 1);
    assert(args[0].kind == WTIME_I64 && args[1].kind == WTIME_F32);
    assert(results[0].kind == WTIME_F64 && results[0].of.f64 == 0);
    if (++calls == 1)
        return wtime_error_new("callback trapped");
    if (calls == 2)
        results[0].kind = WTIME_I32;
    else
        results[0].of.f64 = (double)args[0].of.i64 + args[1].of.f32;
    return NULL;
}

static wtime_error_t *wide(void *data, const wtime_val_t *args, size_t np,
                           wtime_val_t *results, size_t nr) {
    assert(!data && np == 18 && nr == np);
    for (int j = 0; j < 18; j += 2) {
        assert(args[j].kind == WTIME_I64 && args[j].of.i64 == (1LL << 48) + j);
        assert(args[j+1].kind == WTIME_F32 && args[j+1].of.f32 == 0.5f - j);
        assert(results[j].kind == WTIME_I64 && results[j+1].kind == WTIME_F32);
        results[j].of.i64 = -args[j].of.i64;
        results[j+1].of.f32 = -args[j+1].of.f32;
    }
    return NULL;
}

static void expect(wtime_error_t *e, const char *msg) {
    assert(e && !strcmp(wtime_error_message(e), msg));
    wtime_error_delete(e);
}

int main(int argc, char **argv) {
    assert(argc == 2);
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
    wtime_linker_t *l = wtime_linker_new(eng, &e);
    assert(l && !e);
    const uint8_t params[] = {WTIME_I64, WTIME_F32};
    const uint8_t results[] = {WTIME_F64};
    assert(!wtime_linker_define_func(l, "test", "convert", params, 2, results, 1, convert, &calls, drop));
    expect(wtime_linker_define_func(l, "test", "convert", params, 2, results, 1, convert, &calls, drop),
           "import of `test::convert` defined twice");
    uint8_t kinds[18];
    wtime_val_t inputs[18], outputs[18];
    for (int j = 0; j < 18; j += 2) {
        kinds[j] = WTIME_I64;
        kinds[j+1] = WTIME_F32;
        inputs[j] = (wtime_val_t){WTIME_I64, {.i64 = (1LL << 48) + j}};
        inputs[j+1] = (wtime_val_t){WTIME_F32, {.f32 = 0.5f - j}};
    }
    assert(!wtime_linker_define_func(l, "test", "wide", kinds, 18, kinds, 18, wide, NULL, NULL));
    wtime_store_t *s = wtime_store_new(eng, &e);
    assert(s && !e);
    wtime_store_t *other = wtime_store_new(eng, &e);
    assert(other && !e);
    wtime_instance_t *i = wtime_linker_instantiate(l, s, m, &e);
    assert(i && !e);
    wtime_instance_t *j = wtime_linker_instantiate(l, other, m, &e);
    assert(j && !e);
    wtime_linker_delete(l);
    wtime_instance_delete(j);
    wtime_store_delete(other);
    assert(!drops);
    wtime_val_t p[] = {{WTIME_I64, {.i64 = -101}}, {WTIME_F32, {.f32 = 1.5f}}};
    wtime_val_t v;
    expect(wtime_instance_call(s, i, "run", p, 2, &v, 1), "callback trapped");
    expect(wtime_instance_call(s, i, "run", p, 2, &v, 1),
           "host callback result[0] kind mismatch: expected 3, got 0");
    assert(!wtime_instance_call(s, i, "run", p, 2, &v, 1));
    assert(v.kind == WTIME_F64 && v.of.f64 == -99.5);
    p[0].of.i64 = 10;
    assert(!wtime_instance_call(s, i, "forward", p, 2, &v, 1));
    assert(v.kind == WTIME_F64 && v.of.f64 == 11.5);
    assert(!wtime_instance_call(s, i, "wide", inputs, 18, outputs, 18));
    for (int k = 0; k < 18; k += 2) {
        assert(outputs[k].kind == WTIME_I64 && outputs[k].of.i64 == -inputs[k].of.i64);
        assert(outputs[k+1].kind == WTIME_F32 && outputs[k+1].of.f32 == -inputs[k+1].of.f32);
    }
    wtime_instance_delete(i);
    assert(!drops);
    wtime_store_delete(s);
    assert(drops == 1 && calls == 4);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
    return 0;
}
