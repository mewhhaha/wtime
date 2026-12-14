#include "wtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv) {
    assert(argc == 2);
    FILE *f = fopen(argv[1], "rb");
    assert(f);
    uint8_t bytes[4096];
    size_t n = fread(bytes, 1, sizeof(bytes), f);
    assert(n > 0 && feof(f));
    fclose(f);
    wtime_error_t *e = NULL;
    wtime_config_t *c = wtime_config_new();
    wtime_config_epoch_interruption(c, true);
    wtime_engine_t *eng = wtime_engine_new(c, &e);
    assert(eng && !e);
    wtime_config_delete(c);
    wtime_module_t *m = wtime_module_new(eng, bytes, n, &e);
    assert(m && !e);
    wtime_wasi_config_t *cfg = wtime_wasi_config_new();
    assert(cfg);
    char arg[] = "xyz", value[] = "v";
    const char *args[] = {arg};
    const char *keys[] = {"k"};
    const char *values[] = {value};
    uint8_t input[] = {'a', 0, 'b'};
    assert(!wtime_wasi_config_set_args(cfg, args, 1));
    assert(!wtime_wasi_config_set_env(cfg, keys, values, 1));
    assert(!wtime_wasi_config_set_stdin(cfg, input, 3));
    assert(!wtime_wasi_config_preopen_dir(cfg, ".", "/dir", true));
    wtime_wasi_config_set_epoch_deadline(cfg, 2);
    arg[0] = value[0] = '?';
    input[1] = '!';
    args[0] = NULL;
    e = wtime_wasi_config_set_args(cfg, args, 1);
    assert(e && !strcmp(wtime_error_message(e), "null pointer passed for 'argv[i]'"));
    wtime_error_delete(e);
    wtime_wasi_result_t out;
    for (int i = 0; i < 3; i++) {
        wtime_wasi_config_capture_stdout(cfg, i != 1);
        wtime_wasi_config_capture_stderr(cfg, i != 2);
        e = wtime_run_wasi_p1(eng, m, cfg, &out);
        if (e)
            fprintf(stderr, "%s\n", wtime_error_message(e));
        assert(!e && out.exit_code == 23);
        assert(out.stdout_bytes.len == (i == 1 ? 0 : 12));
        assert(out.stderr_bytes.len == (i == 2 ? 0 : 3));
        if (i != 1)
            assert(!memcmp(out.stdout_bytes.data, "xyz\0k=v\0/dir", 12));
        if (i != 2)
            assert(!memcmp(out.stderr_bytes.data, "a\0b", 3));
        wtime_wasi_result_delete(&out);
    }
    wtime_wasi_config_set_fuel(cfg, 10);
    e = wtime_run_wasi_p1(eng, m, cfg, &out);
    assert(e && !strcmp(wtime_error_message(e), "fuel consumption is not configured on this Store"));
    assert(!out.exit_code && !out.stdout_bytes.len && !out.stderr_bytes.len);
    wtime_error_delete(e);
    wtime_wasi_result_delete(&out);
    wtime_wasi_config_delete(cfg);
    wtime_module_delete(m);
    wtime_engine_delete(eng);
    return 0;
}
