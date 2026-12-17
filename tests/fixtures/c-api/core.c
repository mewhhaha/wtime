#define _POSIX_C_SOURCE 200809L
#include "wtime.h"
#include <assert.h>
#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif
#include <stdio.h>
#include <string.h>
#include <time.h>

static void expect(wtime_error_t *e, const char *text) {
    if (!e || strcmp(wtime_error_message(e), text))
        fprintf(stderr, "expected %s, got %s\n", text, wtime_error_message(e));
    assert(e && !strcmp(wtime_error_message(e), text));
    wtime_error_delete(e);
}

#ifdef _WIN32
static DWORD WINAPI tick(void *engine) {
    Sleep(20);
    wtime_engine_increment_epoch(engine);
    return 0;
}
#else
static void *tick(void *engine) {
    struct timespec delay = {0, 20000000};
    nanosleep(&delay, NULL);
    wtime_engine_increment_epoch(engine);
    return NULL;
}
#endif

int main(int argc, char **argv) {
    assert(argc == 2);
    FILE *f = fopen(argv[1], "rb");
    assert(f);
    uint8_t bytes[4096];
    size_t n = fread(bytes, 1, sizeof(bytes), f);
    assert(n > 0 && feof(f));
    fclose(f);

    wtime_config_t *c = wtime_config_new();
    wtime_config_epoch_interruption(c, true);
    wtime_error_t *e = NULL;
    wtime_engine_t *eng = wtime_engine_new(c, &e);
    assert(eng && !e);
    wtime_config_delete(c);
    wtime_module_t *m = wtime_module_new(eng, bytes, n, &e);
    assert(m && !e);
    wtime_bytes_t image;
    assert(!wtime_module_serialize(m, &image));
    wtime_module_delete(m);
    m = wtime_module_deserialize(eng, image.data, image.len, &e);
    assert(m && !e);
    wtime_bytes_delete(&image);
    assert(!image.data && !image.len);
    wtime_store_t *s = wtime_store_new(eng, &e);
    assert(s && !e);
    wtime_store_t *other = wtime_store_new(eng, &e);
    assert(other && !e);
    wtime_instance_t *i = wtime_instance_new(s, m, &e);
    assert(i && !e);
    wtime_instance_t *j = wtime_instance_new(other, m, &e);
    assert(j && !e);
    wtime_module_delete(m);

    wtime_val_t result;
    assert(!wtime_instance_call(s, i, "extend", NULL, 0, &result, 1) && result.of.i32 == 1);
    assert(!wtime_instance_call(s, i, "indirect", NULL, 0, &result, 1) && result.of.i32 == 42);
    expect(wtime_instance_call(other, j, "indirect", NULL, 0, &result, 1), "out of bounds table access");
    assert(!wtime_instance_call(other, j, "extend", NULL, 0, &result, 1) && result.of.i32 == 1);
    assert(!wtime_instance_call(other, j, "indirect", NULL, 0, &result, 1) && result.of.i32 == 42);

    uint8_t value = 42;
    assert(!wtime_instance_memory_write(s, i, NULL, 16, &value, 1));
    assert(!wtime_instance_memory_read(other, j, NULL, 16, &value, 1) && value == 0);
    wtime_instance_delete(j);
    wtime_store_delete(other);
    assert(!wtime_instance_memory_read(s, i, "memory", 16, &value, 1) && value == 42);
    expect(wtime_instance_memory_read(s, i, NULL, 65536, &value, 1), "out of bounds memory access");
    assert(!wtime_instance_call(s, i, "grow", NULL, 0, &result, 1) && result.of.i32 == 1);
    assert(!wtime_instance_memory_read(s, i, NULL, 65536, &value, 1) && value == 0);
    assert(!wtime_instance_call(s, i, "grow", NULL, 0, &result, 1) && result.of.i32 == -1);

    wtime_val_t p[] = {{WTIME_I32, {.i32 = -3}}, {WTIME_I64, {.i64 = -40}},
                       {WTIME_F32, {.f32 = 0.5f}}, {WTIME_F64, {.f64 = 0.25}}};
    assert(!wtime_instance_call(s, i, "mix", p, 4, &result, 1));
    assert(result.kind == WTIME_F64 && result.of.f64 == -42.25);
    expect(wtime_instance_call(s, i, "add", p, 2, &result, 1), "host value does not match the Wasm type");
    assert(!wtime_store_set_epoch_deadline(s, 1));
#ifdef _WIN32
    HANDLE worker = CreateThread(NULL, 0, tick, eng, 0, NULL);
    assert(worker);
#else
    pthread_t worker;
    assert(!pthread_create(&worker, NULL, tick, eng));
#endif
    expect(wtime_instance_call(s, i, "spin", NULL, 0, NULL, 0), "execution interrupted");
#ifdef _WIN32
    assert(WaitForSingleObject(worker, INFINITE) == WAIT_OBJECT_0);
    assert(CloseHandle(worker));
#else
    assert(!pthread_join(worker, NULL));
#endif
    wtime_engine_delete(eng);
    int32_t sum = 0;
    expect(wtime_instance_call_i32_i32_to_i32(s, i, "add", 10, 32, &sum), "execution interrupted");
    assert(!wtime_store_set_epoch_deadline(s, UINT64_MAX));
    assert(!wtime_instance_call_i32_i32_to_i32(s, i, "add", 10, 32, &sum) && sum == 42);
    wtime_store_delete(s);
    wtime_instance_delete(i);
    return 0;
}
