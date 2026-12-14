#define _POSIX_C_SOURCE 200809L
#include "wtime.h"
#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct {
    wtime_engine_t *engine;
    pthread_barrier_t *ready;
    const uint8_t *wasm;
    size_t size;
    int32_t input;
    int32_t result;
} invocation;

static void *run(void *arg) {
    invocation *call = arg;
    int rc = pthread_barrier_wait(call->ready);
    assert(!rc || rc == PTHREAD_BARRIER_SERIAL_THREAD);
    wtime_error_t *e = NULL;
    wtime_module_t *m = wtime_module_new(call->engine, call->wasm, call->size, &e);
    if (e)
        fprintf(stderr, "%s\n", wtime_error_message(e));
    assert(m && !e);
    wtime_store_t *s = wtime_store_new(call->engine, &e);
    assert(s && !e);
    wtime_instance_t *inst = wtime_instance_new(s, m, &e);
    assert(inst && !e);
    wtime_val_t x = {WTIME_I32, {.i32 = call->input}}, y;
    assert(!wtime_instance_call(s, inst, "run", &x, 1, &y, 1));
    assert(y.kind == WTIME_I32);
    call->result = y.of.i32;
    wtime_instance_delete(inst);
    wtime_store_delete(s);
    wtime_module_delete(m);
    return NULL;
}

int main(int argc, char **argv) {
    assert(argc == 6);
    FILE *f = fopen(argv[1], "rb");
    assert(f);
    uint8_t wasm[65536];
    size_t n = fread(wasm, 1, sizeof(wasm), f);
    assert(n && feof(f));
    fclose(f);
    wtime_config_t *cfg = wtime_config_new();
    assert(cfg && !wtime_config_artifact_cache_dir(cfg, argv[2]));
    int count = atoi(argv[3]), fresh = atoi(argv[4]);
    assert(count > 0 && count <= 8);
    pthread_barrier_t ready;
    assert(!pthread_barrier_init(&ready, NULL, count));
    invocation calls[8];
    pthread_t workers[8];
    for (int i = 0; i < count; ++i) {
        wtime_error_t *e = NULL;
        wtime_engine_t *eng = (i && !fresh) ? calls[0].engine : wtime_engine_new(cfg, &e);
        assert(eng && !e);
        calls[i] = (invocation){eng, &ready, wasm, n, atoi(argv[5]), 0};
        assert(!pthread_create(&workers[i], NULL, run, &calls[i]));
    }
    for (int i = 0; i < count; ++i) {
        assert(!pthread_join(workers[i], NULL));
        assert(calls[i].result == calls[0].result);
    }
    printf("%d\n", calls[0].result);
    for (int i = 0; i < (fresh ? count : 1); ++i)
        wtime_engine_delete(calls[i].engine);
    wtime_config_delete(cfg);
    assert(!pthread_barrier_destroy(&ready));
    return 0;
}
