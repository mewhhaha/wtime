# `wtime-wasi-host`

Standalone WASI Preview 1 (`wasi_snapshot_preview1`) host implementation and native CLI runner (`wtime-wasi-run`) for `wtime-aot-host`, featuring an OS handle-relative confined filesystem sandbox.

## Highlights

- **Standalone workspace**: `tools/wtime-wasi-host` carries its own `[workspace]` and committed `Cargo.lock`, keeping the zero-dependency core crates untouched.
- **Zero ambient capabilities by default**: `WasiHostCtxBuilder::new()` exposes empty `args`/`env`, null `stdin`, bounded in-memory capturing `stdout`/`stderr`, and no preopened directories.
- **OS handle-relative filesystem sandbox (`src/os_fs.rs`)**:
  - Retains open OS directory descriptors (`OwnedFd` on Unix) for every preopened directory and every opened subdirectory.
  - **Linux**: resolves paths relative to the retained directory FD with `openat2(..., RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` (plus `O_NOFOLLOW` when `!follow_symlinks` and `O_CLOEXEC`), falling back to component-by-component `openat` traversal only when the kernel returns `ENOSYS`.
  - **macOS**: traverses component by component with a stack of open directory descriptors (`openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`), never passes `".."` to the kernel, and executes final mutations via `*at` syscalls (`openat`, `fstatat`, `utimensat(..., AT_SYMLINK_NOFOLLOW)`, `mkdirat`, `unlinkat`, `renameat`, `linkat`, `symlinkat`, `readlinkat`).
  - Handles atomic `O_APPEND` writes alongside strictly positional `pread`/`pwrite` (working around Linux's `pwrite` + `O_APPEND` offset behavior), symlink timestamp updates via `utimensat(..., AT_SYMLINK_NOFOLLOW)`, and descriptor-relative `fd_readdir`.
- **Complete Preview 1 coverage**: registers all 46 `wasi_snapshot_preview1` imports on `wtime_aot_host::Linker<T>`, including real Unix `poll(2)` readiness checks in `poll_oneoff`.

## CLI Usage (`wtime-wasi-run`)

```bash
cargo run --manifest-path tools/wtime-wasi-host/Cargo.toml --bin wtime-wasi-run -- \
  --dir ./work::/work \
  --ro-dir ./assets::/assets \
  --env APP_MODE=prod \
  --spectre \
  --epoch-ms 5000 \
  path/to/app.wasm -- arg1 arg2
```

Supported flags:

| Flag | Description |
| --- | --- |
| `--dir HOST[::GUEST]` | Preopen `HOST` read/write at guest path `GUEST` (defaults to `HOST`) |
| `--ro-dir HOST[::GUEST]` | Preopen `HOST` read-only at guest path `GUEST` (defaults to `HOST`) |
| `--env K=V` | Expose environment variable `K=V` to the guest |
| `--spectre` | Enable Spectre v1 bounds clamping and speculation barriers |
| `--fuel N` | Enable Store fuel metering and supply `N` fuel units |
| `--epoch-ms N` | Interrupt guest execution after `N` milliseconds via epoch interruption |

## Embedding Example

```rust
use std::path::Path;
use wtime_aot_host::{Config, Engine, Linker, Module, Store};
use wtime_wasi_host::{
    DirPerms, FilePerms, WasiHostCtx, WasiHostCtxBuilder, add_to_linker, run_wasi_start,
};

fn run_wasi_module(
    wasm_bytes: &[u8],
    sandbox_dir: &Path,
) -> wtime_aot_host::Result<(i32, String)> {
    let mut config = Config::new();
    config.spectre_mitigations(true);
    let engine = Engine::new(&config)?;
    let module = Module::new(&engine, wasm_bytes)?;

    let mut linker = Linker::new(&engine);
    add_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)?;

    let ctx = WasiHostCtxBuilder::new()
        .args(["app", "--verbose"])
        .env("APP_ENV", "sandbox")
        .stdin_bytes(b"hello stdin\n")
        .preopened_dir(sandbox_dir, "/data", DirPerms::all(), FilePerms::all())
        .map_err(wtime_aot_host::Error::new)?
        .build();

    let mut store = Store::new(&engine, ctx);
    let instance = linker.instantiate(&mut store, &module)?;
    let exit_code = run_wasi_start(&mut store, &instance, |ctx| ctx)?;

    Ok((exit_code, store.data().stdout_string()))
}
```

## Verification

```bash
cargo fmt --manifest-path tools/wtime-wasi-host/Cargo.toml -- --check
cargo clippy --locked --manifest-path tools/wtime-wasi-host/Cargo.toml --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --manifest-path tools/wtime-wasi-host/Cargo.toml
cargo test --locked --manifest-path tools/wtime-wasi-host/Cargo.toml
```
