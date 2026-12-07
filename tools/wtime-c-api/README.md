# `wtime-c-api`

Standalone C99 embedding library (`cdylib` and `staticlib`) exposing native AOT WebAssembly execution, precompiled `.cwasm` serialization/deserialization, portable `StoreSnapshot` capture/restore, and sandboxed WASI Preview 1, Preview 2, and Preview 3 command execution.

## Contents

Release archives (`wtime-c-api-<tag>-<target>.{tar.gz,zip}`) contain:

- `include/wtime.h` — self-contained C99 header (`#include "wtime.h"`, C++ `extern "C"` safe)
- `lib/libwtime_c_api.{so,dylib}` and `lib/libwtime_c_api.a` (Linux / macOS) or `lib/wtime_c_api.dll`, `lib/wtime_c_api.dll.lib`, and `lib/wtime_c_api.lib` (Windows MSVC)
- `LICENSE-MIT`, `LICENSE-APACHE`, `README.md`

## API Overview

- **Engine & Config**: `wtime_config_new`, `wtime_config_consume_fuel`, `wtime_config_epoch_interruption`, `wtime_config_enable_compiler`, `wtime_config_cont_stack_size`, `wtime_config_async_stack_size`, `wtime_config_artifact_cache_dir`, `wtime_engine_new`, `wtime_engine_increment_epoch`.
- **Core Modules & Instances**: `wtime_module_new`, `wtime_module_serialize`, `wtime_module_deserialize`, `wtime_store_new`, `wtime_store_set_fuel`, `wtime_store_get_fuel`, `wtime_store_set_epoch_deadline`, `wtime_instance_new`, `wtime_instance_call`, `wtime_instance_call_i32_i32_to_i32`, `wtime_instance_memory_read`, `wtime_instance_memory_write`.
- **Store Snapshots**: `wtime_store_capture_snapshot`, `wtime_snapshot_to_bytes`, `wtime_snapshot_from_bytes`, `wtime_store_restore_snapshot`, `wtime_snapshot_heap_bytes`, `wtime_snapshot_delete`.
- **WASI P1 / P2 / P3 Commands**: `wtime_wasi_config_new`, `wtime_wasi_config_set_args`, `wtime_wasi_config_set_env`, `wtime_wasi_config_inherit_stdio`, `wtime_wasi_config_capture_stdout`, `wtime_wasi_config_capture_stderr`, `wtime_wasi_config_set_stdin`, `wtime_wasi_config_set_fuel`, `wtime_wasi_config_set_epoch_deadline`, `wtime_wasi_config_allow_loopback`, `wtime_wasi_config_allow_all_hosts`, `wtime_wasi_config_preopen_dir`, `wtime_component_new`, `wtime_component_serialize`, `wtime_component_deserialize`, `wtime_run_wasi_p1`, `wtime_run_wasi_p2_command`, `wtime_run_wasi_p3_command`.

## Quick Start (Linux / macOS)

```c
#include <stdio.h>
#include "wtime.h"

int main(void) {
    printf("wtime-c-api %s\n", wtime_version());
    wtime_error_t *err = NULL;
    wtime_engine_t *engine = wtime_engine_new(NULL, &err);
    if (!engine) {
        fprintf(stderr, "engine error: %s\n", wtime_error_message(err));
        wtime_error_delete(err);
        return 1;
    }
    wtime_engine_delete(engine);
    return 0;
}
```

Compile and run against an unpacked release archive (or a local `cargo build --release --locked --manifest-path tools/wtime-c-api/Cargo.toml`):

```bash
cc -std=c99 -I./include main.c -L./lib -lwtime_c_api -Wl,-rpath,'$ORIGIN/lib' -o demo
./demo
```

On macOS, pass `-Wl,-rpath,@executable_path/lib` (the distributed `libwtime_c_api.dylib` carries install name `@rpath/libwtime_c_api.dylib`).

## Safety & Ownership Contract

- Every `wtime_*_delete` function accepts `NULL` safely.
- Fallible functions return either a non-null `wtime_error_t *` or write to `wtime_error_t **err_out`; free errors with `wtime_error_delete` and byte buffers with `wtime_bytes_delete` / `wtime_wasi_result_delete`.
- `wtime_module_deserialize` and `wtime_component_deserialize` load native machine code from precompiled `.cwasm` artifacts; callers must only deserialize trusted artifacts built for a matching `wtime` version and engine configuration.
- `wtime_instance_delete` frees only the C wrapper handle; underlying store linear memories and tables remain owned by the parent `wtime_store_t` until `wtime_store_delete`.

## Building & Testing from Source

```bash
cargo build --release --locked --manifest-path tools/wtime-c-api/Cargo.toml
WTIME_REQUIRE_C_API_TESTS=1 cargo test --locked --manifest-path tools/wtime-c-api/Cargo.toml -- --test-threads=1
```

## License

Dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).
