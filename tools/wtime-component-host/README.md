# `wtime-component-host` & `wtime-run`

Native AOT WebAssembly Component Model and WASI Preview 2 (`0.2.0`) host runtime built on
`wtime-aot-host` and `wtime-wasi-host`, together with the unified `wtime-run` CLI.

## Highlights

- **Native AOT execution**: every embedded core WebAssembly module in a component (including
  nested components) is compiled once via `wtime_aot_host::Module::new` (x86-64 and AArch64),
  inheriting Spectre v1 bounds clamping, fuel metering, epoch preemption, pooling, and incremental
  caching.
- **Zero duplicated binary parser & zero new external dependencies**: reuses `wtime-component`'s
  binary decoder/validator, WIT parser, `ComponentVal`, `ComponentType`, `ComponentLimits`, and
  `ResourceTable` directly, while keeping `wtime-component-host` strictly `#![forbid(unsafe_code)]`.
- **Full native Canonical ABI**: bidirectional lifting/lowering over `wtime_aot_host::Memory` and
  `wtime_aot_host::Func` (`cabi_realloc`, `post-return`, `MAX_FLAT_PARAMS = 16`,
  `MAX_FLAT_RESULTS = 1`, UTF-8/UTF-16/Latin-1+UTF-16 strings, lists, records, tuples, variants,
  enums, options, results, flags, `own<R>`/`borrow<R>` with `num_lends`, `memory64` rejection, and
  checked non-wrapping 32-bit pointer arithmetic).
- **WASI Preview 2 (`0.2.0`) on `wtime-wasi-host`**: wires all 13 core WASI `0.2.0` interfaces
  (`wasi:io/{error,poll,streams}`, `wasi:clocks/{wall-clock,monotonic-clock}`,
  `wasi:random/random`, `wasi:cli/{environment,exit,stdin,stdout,stderr}`,
  `wasi:filesystem/{types,preopens}`) backed directly by `wtime_wasi_host::WasiHostCtx` with:
  - OS handle-relative `openat2`/`RESOLVE_BENEATH` (Linux) and dirfd-stack (macOS) filesystem
    confinement,
  - real Unix `poll(2)` / `FIONREAD` readiness and multiplexed polling,
  - atomic `O_APPEND` writes for `append-via-stream`,
  - RAII `OwnedFdGuard` cleanup on `ResourceTable` capacity exhaustion and atomic preopen rollback,
  - bounded 4 KiB cookie-paginated `read-directory` streaming,
  - lock-free deferred guest and host resource destructors.
- **Unified `wtime-run` CLI**: automatically detects Core Wasm (`\0asm\x01\x00\x00\x00`) vs
  Component Wasm (`\0asm\x0d\x00\x01\x00`) and runs WASI Preview 1 (`_start`) or WASI Preview 2
  (`wasi:cli/run@0.2.0::run`) natively.

## `wtime-run` CLI Usage

```sh
cargo run --manifest-path tools/wtime-component-host/Cargo.toml --bin wtime-run -- \
  --dir ./work::/work \
  --ro-dir ./data::/data \
  --env MODE=prod \
  --spectre \
  --fuel 1000000 \
  --epoch-ms 5000 \
  app.wasm -- --guest-arg value
```

## Library Usage

```rust,no_run
use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    DirPerms, FilePerms, NativeComponent, NativeComponentLinker, WasiHostCtx,
    WasiHostCtxBuilder, add_wasi_p2_to_linker, run_wasi_p2_command,
};

fn run_component(bytes: &[u8]) -> wtime_aot_host::Result<(i32, String)> {
    let engine = Engine::new(&Config::new())?;
    let component = NativeComponent::from_binary(&engine, bytes)?;

    let mut linker = NativeComponentLinker::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)?;

    let mut builder = WasiHostCtxBuilder::new();
    builder
        .args(["demo"])
        .env("GREETING", "hello")
        .preopened_dir("/tmp", "/work", DirPerms::READ, FilePerms::READ)
        .map_err(wtime_aot_host::Error::new)?;

    let mut store = Store::new(&engine, builder.build());
    let instance = linker.instantiate(&mut store, &component)?;
    let code = run_wasi_p2_command(&mut store, &instance, |ctx| ctx)?;
    Ok((code, store.data().stdout_string()))
}
```
