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

## Security & Confinement Threat Model

Because `wtime-wasi` enforces `#![forbid(unsafe_code)]` with zero external dependencies, all filesystem operations use Rust's standard library rather than `unsafe` descriptor-relative kernel confinement syscalls (`openat2(..., RESOLVE_BENEATH)`).

Within that constraint, `wtime-wasi` applies defense-in-depth confinement:

- Guest paths are resolved component-by-component against the canonicalized preopen root, rejecting absolute paths, `..` escapes, and symlink escapes with `ENOTCAPABLE`.
- On Unix, resolved file opens pass `O_NOFOLLOW` so a concurrently substituted final-component symlink cannot be followed by the kernel.
- Destructive file operations (`O_TRUNC` truncation via `File::set_len(0)` and `path_filestat_set_times`) occur only after post-open canonical confinement verification (and Unix `(dev, ino)` identity verification) succeeds.
- File creation uses atomic exclusive `create_new(true)` after re-verifying parent confinement rather than opening with `O_CREAT | O_TRUNC`.
- `FdFlags::APPEND` writes execute through a dedicated OS `O_APPEND` handle so concurrent writers cannot overwrite each other, while `fd_pwrite` remains strictly positional on the primary handle.

**Host-concurrency assumption**: Without kernel-enforced `openat2`/`RESOLVE_BENEATH`, path-based host calls cannot completely prevent host-side TOCTOU races if an untrusted host process concurrently mutates directory layout (e.g., renaming ancestor directories or swapping intermediate directories for symlinks) inside a preopened tree. Preopened host directories MUST NOT be concurrently mutated by untrusted host processes.

## Verification

```bash
cargo fmt --manifest-path tools/wtime-wasi/Cargo.toml -- --check
cargo clippy --locked --all-targets --manifest-path tools/wtime-wasi/Cargo.toml -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --manifest-path tools/wtime-wasi/Cargo.toml
cargo test --locked --manifest-path tools/wtime-wasi/Cargo.toml
```
