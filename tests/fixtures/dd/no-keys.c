#include "wtime.h"
#include <assert.h>
#include <string.h>

/* This private entry point must not fall back to an unkeyed Store. */
extern wtime_store_t *wtime_worker_store_new(const wtime_engine_t *, uint64_t, wtime_error_t **);

int main(void) {
    wtime_error_t *err = NULL;
    wtime_config_t *config = wtime_config_new();
    wtime_engine_t *engine = wtime_engine_new(config, &err);
    assert(engine && !err);
    assert(!wtime_worker_store_new(engine, 65536, &err));
    assert(err && strstr(wtime_error_message(err), "worker protection keys unavailable"));
    wtime_error_delete(err);
    err = NULL;
    wtime_store_t *store = wtime_store_new(engine, &err);
    assert(store && !err);
    wtime_store_delete(store);
    wtime_engine_delete(engine);
    wtime_config_delete(config);
    return 0;
}
