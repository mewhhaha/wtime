# `wtime-wasi`

Standalone WASI Preview 1 (`wasi_snapshot_preview1`) host implementation for `wtime-runtime`.

- **Outside the core workspace**: `tools/wtime-wasi` has its own `[workspace]` and `Cargo.lock`, keeping the core zero-dependency runtime crates completely untouched.
- **Safe, zero-dependency Rust**: `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, and zero external crates (only path dependencies on `wtime-types` and `wtime-runtime`).
- **Capability-sandboxed by default**: a new `WasiCtxBuilder` exposes zero ambient filesystem, arguments, environment, or host stdio. Preopened directories enforce `DirPerms`/`FilePerms` and canonicalize every component to reject absolute paths, `..` traversal, and symlink escapes with `ENOTCAPABLE`.
- **Deterministic or host-backed**: supports in-memory `MemoryPipe` stdio capture, `DeterministicClock`, and seeded `RandomSource::Deterministic` alongside real OS clocks, entropy, and inherited stdio.

## Embedding Example

```rust
use std::path::Path;
use wtime_runtime::{Config, Engine, Linker, Store};
use wtime_wasi::{
    DirPerms, FilePerms, WasiCtxBuilder, instantiate_wasi, register_wasi_preview1,
    run_wasi_start,
};

fn run_wasi(wasm_bytes: &[u8], sandbox_dir: &Path) -> Result<(i32, String), Box<dyn std::error::Error>> {
    let engine = Engine::new(Config::default())?;
    let module = engine.compile(wasm_bytes)?;
    let mut store = Store::new(&engine);
    let mut linker = Linker::new(&engine);

    let ctx = WasiCtxBuilder::new()
        .args(["app", "--verbose"])
        .env("APP_ENV", "sandbox")
        .stdin_bytes(b"input payload\n")
        .preopened_dir(sandbox_dir, "/data", DirPerms::READ, FilePerms::READ)?
        .build();

    register_wasi_preview1(&mut store, &mut linker, &ctx)?;
    let instance = instantiate_wasi(&mut store, &linker, &module, &ctx)?;
    let exit_code = run_wasi_start(&mut store, instance, &ctx)?;

    Ok((exit_code, ctx.stdout_string()))
}
```

## Verification

```bash
cargo fmt --manifest-path tools/wtime-wasi/Cargo.toml -- --check
cargo clippy --locked --all-targets --manifest-path tools/wtime-wasi/Cargo.toml -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --manifest-path tools/wtime-wasi/Cargo.toml
cargo test --locked --manifest-path tools/wtime-wasi/Cargo.toml
```
