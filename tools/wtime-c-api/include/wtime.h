/*
 * wtime C99 Embedding API
 *
 * Exposes native AOT core WebAssembly execution and StoreSnapshot capture/restore
 * (wtime-aot-host), precompiled `.cwasm` serialization/deserialization,
 * WASI Preview 1 command execution (wtime-wasi-host), and Component Model
 * WASI Preview 2 & Preview 3 command execution (wtime-component-host).
 *
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

#ifndef WTIME_H
#define WTIME_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* -------------------------------------------------------------------------
 * Opaque handle types
 * ------------------------------------------------------------------------- */

typedef struct wtime_config wtime_config_t;
typedef struct wtime_engine wtime_engine_t;
typedef struct wtime_store wtime_store_t;
typedef struct wtime_linker wtime_linker_t;
typedef struct wtime_module wtime_module_t;
typedef struct wtime_instance wtime_instance_t;
typedef struct wtime_component wtime_component_t;
typedef struct wtime_snapshot wtime_snapshot_t;
typedef struct wtime_error wtime_error_t;
typedef struct wtime_wasi_config wtime_wasi_config_t;
typedef struct wtime_http_config wtime_http_config_t;
typedef struct wtime_http_server wtime_http_server_t;

/* -------------------------------------------------------------------------
 * Value & buffer types
 * ------------------------------------------------------------------------- */

typedef enum wtime_val_kind {
    WTIME_I32 = 0,
    WTIME_I64 = 1,
    WTIME_F32 = 2,
    WTIME_F64 = 3
} wtime_val_kind_t;

typedef union wtime_val_union {
    int32_t i32;
    int64_t i64;
    float f32;
    double f64;
} wtime_val_union_t;

typedef struct wtime_val {
    uint8_t kind;
    wtime_val_union_t of;
} wtime_val_t;

typedef struct wtime_bytes {
    uint8_t *data;
    size_t len;
} wtime_bytes_t;

typedef struct wtime_wasi_result {
    int32_t exit_code;
    wtime_bytes_t stdout_bytes;
    wtime_bytes_t stderr_bytes;
} wtime_wasi_result_t;

/* -------------------------------------------------------------------------
 * Lifecycle & error reporting
 * ------------------------------------------------------------------------- */

/** Returns the NUL-terminated crate version string (static lifetime). */
const char *wtime_version(void);

/**
 * Allocates a new error object from a UTF-8 message string (useful for returning host traps
 * from `wtime_host_callback_t`). If `message_utf8` is NULL, defaults to `"host error"`.
 */
wtime_error_t *wtime_error_new(const char *message_utf8);

/**
 * Returns a NUL-terminated UTF-8 error message owned by `err`.
 * Valid until `wtime_error_delete(err)` is called. Returns `""` if `err == NULL`.
 */
const char *wtime_error_message(const wtime_error_t *err);

/** Frees an error object returned by any `wtime_*` function. Safe to pass NULL. */
void wtime_error_delete(wtime_error_t *err);

/** Frees a byte buffer populated by wtime and zeroes its fields. Safe to pass NULL. */
void wtime_bytes_delete(wtime_bytes_t *bytes);

/** Frees both stdout and stderr buffers inside a WASI execution result. Safe to pass NULL. */
void wtime_wasi_result_delete(wtime_wasi_result_t *result);

/* -------------------------------------------------------------------------
 * Config, Engine, and Store
 * ------------------------------------------------------------------------- */

/** Creates a new engine configuration with default settings. */
wtime_config_t *wtime_config_new(void);

/** Deletes an engine configuration. Safe to pass NULL. */
void wtime_config_delete(wtime_config_t *config);

/** Enables or disables fuel metering on compiled modules. */
void wtime_config_consume_fuel(wtime_config_t *config, bool enable);

/** Enables or disables epoch-based preemption interruption. */
void wtime_config_epoch_interruption(wtime_config_t *config, bool enable);

/**
 * Enables or disables the native AOT compiler on `config` (default `true`).
 * Setting `enable` to `false` creates a load-only engine that can deserialize precompiled
 * `.cwasm` modules and components via `wtime_module_deserialize` / `wtime_component_deserialize`
 * without compiling raw `.wasm` binaries.
 */
void wtime_config_enable_compiler(wtime_config_t *config, bool enable);

/**
 * Configures the virtual stack size in bytes for WebAssembly `stack-switching` continuation
 * fibers (`cont.new` / `resume` / `suspend` / `switch`).
 */
void wtime_config_cont_stack_size(wtime_config_t *config, size_t bytes);

/**
 * Configures the virtual stack size in bytes for managed async guest fibers.
 */
void wtime_config_async_stack_size(wtime_config_t *config, size_t bytes);

/**
 * Enables or disables the warm virtual-memory pooling allocator on `config` (with `64 KiB`
 * resident async stacks and `256 KiB` resident linear memories). When `enable` is `true` and
 * `max_instances > 0`, caps pooled instances, memories, tables, stacks, and GC heaps to
 * `max_instances`.
 */
void wtime_config_pooling(wtime_config_t *config, bool enable, uint32_t max_instances);

/** Configures an on-disk precompiled native artifact cache directory (UTF-8 path). */
wtime_error_t *wtime_config_artifact_cache_dir(wtime_config_t *config, const char *dir_utf8);

/**
 * Creates a new compilation engine from `config` (or default config if `config == NULL`).
 * On failure returns NULL and writes a newly allocated error to `*err_out` (if non-NULL).
 */
wtime_engine_t *wtime_engine_new(const wtime_config_t *config, wtime_error_t **err_out);

/** Deletes an engine handle. Safe to pass NULL. */
void wtime_engine_delete(wtime_engine_t *engine);

/** Increments the engine's monotonic epoch counter (thread-safe). */
void wtime_engine_increment_epoch(const wtime_engine_t *engine);

/**
 * Creates a new core WebAssembly store associated with `engine`.
 * On failure returns NULL and sets `*err_out` (if non-NULL).
 */
wtime_store_t *wtime_store_new(const wtime_engine_t *engine, wtime_error_t **err_out);

/** Deletes a store handle. Safe to pass NULL. */
void wtime_store_delete(wtime_store_t *store);

/** Sets the remaining fuel balance for `store` (requires `wtime_config_consume_fuel(cfg, true)`). */
wtime_error_t *wtime_store_set_fuel(wtime_store_t *store, uint64_t fuel);

/** Writes the remaining fuel balance of `store` into `*fuel_out`. */
wtime_error_t *wtime_store_get_fuel(const wtime_store_t *store, uint64_t *fuel_out);

/** Sets the store epoch deadline relative to the engine's current epoch. */
wtime_error_t *wtime_store_set_epoch_deadline(wtime_store_t *store, uint64_t ticks_beyond_current);

/* -------------------------------------------------------------------------
 * Core WebAssembly module & instance execution
 * ------------------------------------------------------------------------- */

/** Compiles a core WebAssembly binary (`wasm_bytes[0..wasm_len]`) into a native module. */
wtime_module_t *wtime_module_new(
    const wtime_engine_t *engine,
    const uint8_t *wasm_bytes,
    size_t wasm_len,
    wtime_error_t **err_out
);

/**
 * Serializes a compiled core module into a self-contained precompiled `.cwasm` artifact.
 * On success returns NULL and populates `bytes_out` (caller must free with `wtime_bytes_delete`).
 */
wtime_error_t *wtime_module_serialize(
    const wtime_module_t *module,
    wtime_bytes_t *bytes_out
);

/**
 * Deserializes a precompiled `.cwasm` core module produced by `wtime_module_serialize` for a
 * compatible `engine` without invoking the AOT compiler.
 *
 * Security: `cwasm_bytes` contains native machine code; callers MUST only pass trusted artifacts.
 */
wtime_module_t *wtime_module_deserialize(
    const wtime_engine_t *engine,
    const uint8_t *cwasm_bytes,
    size_t cwasm_len,
    wtime_error_t **err_out
);

/** Deletes a compiled core module. Safe to pass NULL. */
void wtime_module_delete(wtime_module_t *module);

/** Instantiates a core WebAssembly module (with no imports) inside `store`. */
wtime_instance_t *wtime_instance_new(
    wtime_store_t *store,
    const wtime_module_t *module,
    wtime_error_t **err_out
);

/* -------------------------------------------------------------------------
 * Core WebAssembly Linker & Host Callbacks
 * ------------------------------------------------------------------------- */

/**
 * Host callback invoked when WebAssembly calls a function defined via `wtime_linker_define_func`.
 *
 * Returning `NULL` indicates success (with `results[0..num_results]` populated). Returning a
 * non-NULL `wtime_error_t *` (created via `wtime_error_new`) transfers ownership of the error to
 * wtime and traps the guest call with its message.
 */
typedef wtime_error_t *(*wtime_host_callback_t)(
    void *user_data,
    const wtime_val_t *params,
    size_t num_params,
    wtime_val_t *results,
    size_t num_results
);

/** Optional destructor invoked once when all references to `user_data` are released. */
typedef void (*wtime_finalizer_t)(void *user_data);

/** Creates a new core WebAssembly linker bound to `engine`. */
wtime_linker_t *wtime_linker_new(const wtime_engine_t *engine, wtime_error_t **err_out);

/** Deletes a linker handle. Safe to pass NULL. */
void wtime_linker_delete(wtime_linker_t *linker);

/**
 * Defines a host function import `(module_name, func_name)` with scalar signature
 * `param_kinds[0..num_params] -> result_kinds[0..num_results]` (each element a `wtime_val_kind_t`).
 *
 * On success, `finalizer` (if non-NULL) is invoked once with `user_data` when both `linker` and
 * every `wtime_store_t` holding an instantiation of this callback have been deleted. On failure,
 * `finalizer` is NOT called and ownership of `user_data` remains with the caller.
 */
wtime_error_t *wtime_linker_define_func(
    wtime_linker_t *linker,
    const char *module_name,
    const char *func_name,
    const uint8_t *param_kinds,
    size_t num_params,
    const uint8_t *result_kinds,
    size_t num_results,
    wtime_host_callback_t callback,
    void *user_data,
    wtime_finalizer_t finalizer
);

/** Instantiates a core WebAssembly `module` inside `store` using host imports registered on `linker`. */
wtime_instance_t *wtime_linker_instantiate(
    const wtime_linker_t *linker,
    wtime_store_t *store,
    const wtime_module_t *module,
    wtime_error_t **err_out
);

/**
 * Deletes an instance handle. Safe to pass NULL.
 *
 * Note: This frees only the C handle wrapper. The underlying instance slots,
 * tables, linear memories, and store quota entries remain owned by the parent
 * `wtime_store_t` and are reclaimed when `wtime_store_delete` frees that store.
 * Embedders performing repeated instantiations should rotate stores.
 */
void wtime_instance_delete(wtime_instance_t *instance);

/** Convenience typed call invoking an exported `(i32, i32) -> i32` function. */
wtime_error_t *wtime_instance_call_i32_i32_to_i32(
    wtime_store_t *store,
    const wtime_instance_t *instance,
    const char *export_name,
    int32_t a,
    int32_t b,
    int32_t *result_out
);

/**
 * Generic call invoking an exported core WebAssembly function with `i32`/`i64`/`f32`/`f64`
 * parameters (`params[0..num_params]`) and results (`results[0..num_results]`).
 */
wtime_error_t *wtime_instance_call(
    wtime_store_t *store,
    const wtime_instance_t *instance,
    const char *export_name,
    const wtime_val_t *params,
    size_t num_params,
    wtime_val_t *results,
    size_t num_results
);

/**
 * Reads `len` bytes from linear memory `memory_name` (or `"memory"` if NULL) at `offset`
 * into `out_buf`.
 */
wtime_error_t *wtime_instance_memory_read(
    wtime_store_t *store,
    const wtime_instance_t *instance,
    const char *memory_name,
    size_t offset,
    uint8_t *out_buf,
    size_t len
);

/**
 * Writes `len` bytes from `in_buf` into linear memory `memory_name` (defaults to `"memory"` if
 * `NULL`) at `offset`.
 */
wtime_error_t *wtime_instance_memory_write(
    wtime_store_t *store,
    const wtime_instance_t *instance,
    const char *memory_name,
    size_t offset,
    const uint8_t *in_buf,
    size_t len
);

/* -------------------------------------------------------------------------
 * StoreSnapshot capture, serialization, and restore
 * ------------------------------------------------------------------------- */

/**
 * Captures a portable binary snapshot of `store`'s compacted GC heap, globals, linear memories,
 * tables, and weak/ephemeron entries.
 */
wtime_snapshot_t *wtime_store_capture_snapshot(
    wtime_store_t *store,
    wtime_error_t **err_out
);

/**
 * Serializes `snapshot` into an owned byte buffer written to `bytes_out`
 * (caller must free with `wtime_bytes_delete`).
 */
wtime_error_t *wtime_snapshot_to_bytes(
    const wtime_snapshot_t *snapshot,
    wtime_bytes_t *bytes_out
);

/** Deserializes a `wtime_snapshot_t` from bytes produced by `wtime_snapshot_to_bytes`. */
wtime_snapshot_t *wtime_snapshot_from_bytes(
    const uint8_t *bytes,
    size_t len,
    wtime_error_t **err_out
);

/**
 * Restores `snapshot` into `store`, replacing its GC heap, globals, linear memories, and tables
 * while rebasing all GC heap and funcref pointers.
 */
wtime_error_t *wtime_store_restore_snapshot(
    wtime_store_t *store,
    const wtime_snapshot_t *snapshot
);

/** Returns the compacted GC heap byte size recorded in `snapshot`, or `0` if `snapshot == NULL`. */
size_t wtime_snapshot_heap_bytes(const wtime_snapshot_t *snapshot);

/** Deletes a snapshot handle. Safe to pass NULL. */
void wtime_snapshot_delete(wtime_snapshot_t *snapshot);

/* -------------------------------------------------------------------------
 * WASI Preview 1 & Component Model WASI Preview 2 / Preview 3 execution
 * ------------------------------------------------------------------------- */

/**
 * Creates a reusable WASI sandbox configuration with zero ambient capabilities by default
 * (no args, no env, no preopened directories, empty stdin, in-memory stdout/stderr capture).
 */
wtime_wasi_config_t *wtime_wasi_config_new(void);

/** Deletes a WASI configuration handle. Safe to pass NULL. */
void wtime_wasi_config_delete(wtime_wasi_config_t *cfg);

/** Replaces guest CLI arguments with `argv[0..argc]` (UTF-8 strings). */
wtime_error_t *wtime_wasi_config_set_args(
    wtime_wasi_config_t *cfg,
    const char *const *argv,
    size_t argc
);

/** Replaces guest environment variables with `(keys[i], vals[i])` for `0 <= i < count`. */
wtime_error_t *wtime_wasi_config_set_env(
    wtime_wasi_config_t *cfg,
    const char *const *keys,
    const char *const *vals,
    size_t count
);

/**
 * Configures guest stdin, stdout, and stderr to inherit the host process's stdio streams.
 * Individual streams can subsequently be overridden independently via `wtime_wasi_config_set_stdin`,
 * `wtime_wasi_config_capture_stdout`, or `wtime_wasi_config_capture_stderr`.
 */
void wtime_wasi_config_inherit_stdio(wtime_wasi_config_t *cfg);

/**
 * Enables or disables in-memory capture of guest stdout (`false` discards output unless stdout
 * is configured to inherit). Updates only stdout without changing stdin or stderr.
 */
void wtime_wasi_config_capture_stdout(wtime_wasi_config_t *cfg, bool capture);

/**
 * Enables or disables in-memory capture of guest stderr (`false` discards output unless stderr
 * is configured to inherit). Updates only stderr without changing stdin or stdout.
 */
void wtime_wasi_config_capture_stderr(wtime_wasi_config_t *cfg, bool capture);

/**
 * Sets guest stdin bytes from an in-memory buffer (`data[0..len]`).
 * Updates only stdin without changing stdout or stderr.
 */
wtime_error_t *wtime_wasi_config_set_stdin(
    wtime_wasi_config_t *cfg,
    const uint8_t *data,
    size_t len
);

/**
 * Sets the initial fuel budget applied to the command's execution store before instantiation
 * in `wtime_run_wasi_p1`, `wtime_run_wasi_p2_command`, and `wtime_run_wasi_p3_command` (requires
 * `wtime_config_consume_fuel(cfg, true)` on the engine). Safe to pass NULL (no-op).
 */
void wtime_wasi_config_set_fuel(wtime_wasi_config_t *cfg, uint64_t fuel);

/**
 * Sets the relative epoch deadline applied to the command's execution store before instantiation
 * in `wtime_run_wasi_p1`, `wtime_run_wasi_p2_command`, and `wtime_run_wasi_p3_command` (requires
 * `wtime_config_epoch_interruption(cfg, true)` on the engine). Safe to pass NULL (no-op).
 */
void wtime_wasi_config_set_epoch_deadline(wtime_wasi_config_t *cfg, uint64_t ticks_beyond_current);

/**
 * Configures outbound networking policy for WASI Preview 2 and Preview 3 commands:
 * `allow == true` permits loopback (`127.0.0.1` / `::1` / `localhost`) connections only;
 * `allow == false` restores default-deny (`DenyAll`). Safe to pass NULL (no-op).
 */
void wtime_wasi_config_allow_loopback(wtime_wasi_config_t *cfg, bool allow);

/**
 * Configures outbound networking policy for WASI Preview 2 and Preview 3 commands:
 * `allow == true` permits outbound connections to all hosts; `allow == false` restores
 * default-deny (`DenyAll`). Safe to pass NULL (no-op).
 */
void wtime_wasi_config_allow_all_hosts(wtime_wasi_config_t *cfg, bool allow);

/** Grants sandboxed access to `host_path` mapped at `guest_path` (read-only or read-write). */
wtime_error_t *wtime_wasi_config_preopen_dir(
    wtime_wasi_config_t *cfg,
    const char *host_path,
    const char *guest_path,
    bool read_only
);

/**
 * Instantiates and runs a Core WASI Preview 1 command module (`_start`).
 * On success returns NULL and populates `result_out` (caller must free with
 * `wtime_wasi_result_delete` or `wtime_bytes_delete`).
 */
wtime_error_t *wtime_run_wasi_p1(
    const wtime_engine_t *engine,
    const wtime_module_t *module,
    const wtime_wasi_config_t *wasi_cfg,
    wtime_wasi_result_t *result_out
);

/** Compiles a WebAssembly Component Model binary (`component_bytes[0..component_len]`). */
wtime_component_t *wtime_component_new(
    const wtime_engine_t *engine,
    const uint8_t *component_bytes,
    size_t component_len,
    wtime_error_t **err_out
);

/**
 * Serializes a compiled WebAssembly Component and all of its embedded core modules into a
 * self-contained precompiled `.cwasm` bundle (`WTCMP01\0`).
 * On success returns NULL and populates `bytes_out` (caller must free with `wtime_bytes_delete`).
 */
wtime_error_t *wtime_component_serialize(
    const wtime_component_t *component,
    wtime_bytes_t *bytes_out
);

/**
 * Deserializes a precompiled `.cwasm` component bundle produced by `wtime_component_serialize`
 * for a compatible `engine` without invoking the AOT compiler.
 *
 * Security: `cwasm_bytes` contains native machine code; callers MUST only pass trusted artifacts.
 */
wtime_component_t *wtime_component_deserialize(
    const wtime_engine_t *engine,
    const uint8_t *cwasm_bytes,
    size_t cwasm_len,
    wtime_error_t **err_out
);

/** Deletes a compiled Component handle. Safe to pass NULL. */
void wtime_component_delete(wtime_component_t *component);

/**
 * Instantiates and runs a Component Model WASI Preview 2 command (`wasi:cli/run@0.2.x`).
 * On success returns NULL and populates `result_out` (caller must free with
 * `wtime_wasi_result_delete` or `wtime_bytes_delete`).
 */
wtime_error_t *wtime_run_wasi_p2_command(
    const wtime_engine_t *engine,
    const wtime_component_t *component,
    const wtime_wasi_config_t *wasi_cfg,
    wtime_wasi_result_t *result_out
);

/**
 * Instantiates and runs a Component Model WASI Preview 3 async command (`wasi:cli/run@0.3.x`)
 * on a managed async component runtime.
 * On success returns NULL and populates `result_out` (caller must free with
 * `wtime_wasi_result_delete` or `wtime_bytes_delete`).
 */
wtime_error_t *wtime_run_wasi_p3_command(
    const wtime_engine_t *engine,
    const wtime_component_t *component,
    const wtime_wasi_config_t *wasi_cfg,
    wtime_wasi_result_t *result_out
);

/* -------------------------------------------------------------------------
 * WASI HTTP Server (auto-dispatches WASI Preview 2 & Preview 3 handlers)
 * ------------------------------------------------------------------------- */

/** Creates a default HTTP server configuration (`127.0.0.1:8080`, 1 worker, HTTP/1.1 + HTTP/2). */
wtime_http_config_t *wtime_http_config_new(void);

/** Deletes an HTTP server configuration handle. Safe to pass NULL. */
void wtime_http_config_delete(wtime_http_config_t *cfg);

/** Sets the TCP bind address (`HOST:PORT`, e.g. `"127.0.0.1:0"` for an ephemeral port). */
wtime_error_t *wtime_http_config_set_bind_addr(wtime_http_config_t *cfg, const char *addr_utf8);

/** Sets the number of HTTP server worker threads (`0` = auto-detect host CPUs). */
void wtime_http_config_set_workers(wtime_http_config_t *cfg, size_t workers);

/** Sets the per-request WebAssembly fuel budget (`0` = unlimited). */
void wtime_http_config_set_max_fuel(wtime_http_config_t *cfg, uint64_t max_fuel);

/** Sets the per-request epoch preemption timeout in milliseconds (`0` = disabled). */
void wtime_http_config_set_epoch_timeout_ms(wtime_http_config_t *cfg, uint64_t timeout_ms);

/** Sets the graceful shutdown drain timeout in milliseconds (default `30000`). */
void wtime_http_config_set_shutdown_timeout_ms(wtime_http_config_t *cfg, uint64_t timeout_ms);

/** Enables or disables HTTP/2 (`h2c` / ALPN `h2`; default `true`). */
void wtime_http_config_set_enable_http2(wtime_http_config_t *cfg, bool enable);

/**
 * Copies sandbox settings (env, args, preopened directories, network policy) from `wasi_cfg` into
 * `cfg`. Passing `wasi_cfg == NULL` resets to default zero-capability settings.
 */
wtime_error_t *wtime_http_config_set_wasi(
    wtime_http_config_t *cfg,
    const wtime_wasi_config_t *wasi_cfg
);

/**
 * Starts a non-blocking WASI HTTP server on a background thread, automatically dispatching
 * `wasi:http/handler@0.3.x` (Preview 3) or `wasi:http/incoming-handler@0.2.x` (Preview 2).
 *
 * The TCP listener is bound synchronously before returning so bind errors are reported immediately
 * and `wtime_http_server_port` returns the live bound port right away.
 */
wtime_http_server_t *wtime_http_server_start(
    const wtime_engine_t *engine,
    const wtime_component_t *component,
    const wtime_http_config_t *http_cfg,
    wtime_error_t **err_out
);

/** Returns the bound local TCP port of `server`, or `0` if `server == NULL`. */
uint16_t wtime_http_server_port(const wtime_http_server_t *server);

/**
 * Signals `server` to drain active connections and waits for the background server thread to exit.
 * Safe to call multiple times; returns any fatal server error encountered before exit.
 */
wtime_error_t *wtime_http_server_shutdown(wtime_http_server_t *server);

/** Shuts down `server` (if still running) and frees its handle. Safe to pass NULL. */
void wtime_http_server_delete(wtime_http_server_t *server);

/**
 * Blocking convenience entrypoint that binds and serves a WASI HTTP Preview 2 or Preview 3
 * component on the calling thread until `SIGINT`/`SIGTERM` is received.
 */
wtime_error_t *wtime_serve_wasi_http(
    const wtime_engine_t *engine,
    const wtime_component_t *component,
    const wtime_http_config_t *http_cfg
);

#ifdef __cplusplus
}
#endif

#endif /* WTIME_H */
