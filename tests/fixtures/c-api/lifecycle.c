#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static void error(wtime_error_t *e) {
    assert(e);
    printf("%s\n", wtime_error_message(e));
    wtime_error_delete(e);
}

int main(void) {
    printf("version=%s\n", wtime_version());
    assert(!strcmp(wtime_error_message(NULL), ""));
    wtime_error_delete(NULL);
    char text[] = "copied";
    wtime_error_t *e = wtime_error_new(text);
    text[0] = '?';
    assert(!strcmp(wtime_error_message(e), "copied"));
    error(e);
    error(wtime_error_new(NULL));
    error(wtime_error_new("bad \xFF\xC0"
                          " end"));
    wtime_wasi_result_t res = {7, {NULL, 0}, {NULL, 0}};
    wtime_wasi_result_delete(&res);
    assert(res.exit_code == 7);
    wtime_bytes_delete(&res.stdout_bytes);
    wtime_wasi_result_delete(NULL);
    wtime_bytes_delete(NULL);

    error(wtime_config_artifact_cache_dir(NULL, "x"));
    wtime_config_t *c = wtime_config_new();
    assert(c);
    error(wtime_config_artifact_cache_dir(c, NULL));
    error(wtime_config_artifact_cache_dir(c, ""));
    error(wtime_config_artifact_cache_dir(c, "\xff"));
    assert(!wtime_store_new(NULL, &e));
    error(e);
    error(wtime_store_set_fuel(NULL, 1));
    error(wtime_store_get_fuel(NULL, NULL));
    error(wtime_store_set_epoch_deadline(NULL, 1));
    for (int i = 0; i < 2; ++i) {
        wtime_config_consume_fuel(c, i);
        wtime_config_epoch_interruption(c, i);
        wtime_config_enable_compiler(c, !i);
        wtime_config_cont_stack_size(c, 256 * 1024);
        wtime_config_async_stack_size(c, 1024 * 1024);
        wtime_config_pooling(c, i, 16);
        e = NULL;
        wtime_engine_t *eng = wtime_engine_new(c, &e);
        assert(eng && !e);
        wtime_engine_increment_epoch(eng);
        wtime_store_t *s = wtime_store_new(eng, &e);
        assert(s && !e);
        wtime_engine_delete(eng);
        assert(!wtime_store_set_epoch_deadline(s, 7));
        uint64_t n = 123;
        error(wtime_store_get_fuel(s, NULL));
        if (i) {
            assert(!wtime_store_get_fuel(s, &n));
            printf("initial=%llu\n", (unsigned long long)n);
            assert(!wtime_store_set_fuel(s, UINT64_MAX));
            assert(!wtime_store_get_fuel(s, &n));
            printf("max=%llu\n", (unsigned long long)n);
        } else {
            error(wtime_store_get_fuel(s, &n));
            assert(n == 123);
            error(wtime_store_set_fuel(s, 1));
        }
        wtime_store_delete(s);
    }
    wtime_config_delete(c);
    wtime_config_delete(NULL);
    wtime_engine_delete(NULL);
    wtime_store_delete(NULL);
    return 0;
}
