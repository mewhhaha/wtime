# `wtime-run` & `wtime-component-host`

Native AOT WebAssembly Component Model & WASI runner powered by `wtime-aot-host` (`x86_64` Linux/Windows and `aarch64` Linux/macOS).

## Features

- **Unified binary auto-detection**:
  - Core WebAssembly (`\0asm\x01\x00\x00\x00`): WASI Preview 1 (`_start`) plus automatic `wasi:threads` (`wasi::thread-spawn` / `wasi_thread_start`) when a module imports `wasi:thread-spawn` and shared memory.
  - WebAssembly Components (`\0asm\x0d\x00\x01\x00`): WASI Preview 2 (`wasi:cli/run@0.2.x`, `wasi:http/incoming-handler@0.2.x`) and WASI Preview 3 (`wasi:cli/run@0.3.x`, `wasi:http/handler@0.3.x`), including SemVer-compatible interface resolution.
  - Precompiled native `.cwasm` artifacts (`WTAOT*` core modules and `WTCMP01\0` component bundles): compiled ahead of time via `wtime-run compile` and loaded with explicit `--allow-precompiled` (zero AOT compiler invocation at startup).
- **OS handle-relative filesystem sandbox**:
  - Linux: `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`.
  - macOS: `O_NOFOLLOW` `dirfd`-stack traversal.
  - Windows: handle-anchored `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT)` with reparse-point, ADS, and DOS-device rejection.
- **Full WASI Preview 2 (`0.2.0`) & Preview 3 (`0.3.0`) host support**:
  - Clocks, monotonic timers, pollables, streams, filesystems, stdio, terminals, OS CSPRNG & per-store insecure random, default-deny `wasi:sockets` (`--allow-loopback` / `--allow-net`), and `wasi:http` client (HTTP/1.1 Keep-Alive connection pooling + HTTPS TLS 1.3 + ALPN `h2` when built with `--features tls`).
  - WASI Preview 3 native Component Model Async (`stream<u8>` zero-boxing byte channels, `future<T>`, `waitable-set`, `task.return`) across CLI, clocks, filesystem, sockets, and `wasi:http/client@0.3.0` + `wasi:http/handler@0.3.0`.
- **Production HTTP/1.1, HTTP/2 (`h2`/`h2c`), & TLS 1.3 server (`wtime-run serve`)**:
  - Serves both WASI Preview 2 (`wasi:http/incoming-handler@0.2.x`) and WASI Preview 3 (`wasi:http/handler@0.3.x`) components with per-worker pre-linked `NativeComponentInstancePre`, optional warm virtual-memory pooling (`--pooling` / `--pooling-max-instances`, defaulting to `64 KiB` resident async stacks and `256 KiB` resident linear memories), HTTP/2 multiplexing (`h2` over TLS ALPN and cleartext `h2c`, or `--no-http2`), inbound TLS 1.3 (`--tls-cert` / `--tls-key` with `--features tls`), structured access logs (`--access-log`), per-request `--fuel` and `--epoch-ms`, and graceful `SIGINT`/`SIGTERM` connection draining (`ShutdownSignal`, `--shutdown-timeout-ms`).
- **Native multi-component composition (`wtime-run compose`, `--plug`, Rust APIs)**:
  - Zero-dependency static binary composition (`wtime_component::ComponentComposer` / `compose_plug` + `encode_component`) with Kahn topological ordering, exact + SemVer interface matching, diamond host-import deduplication, and self-validation.
  - Zero-recompilation native composition (`NativeComponentComposer`, `.cwasm`-serializable), imperative store-scoped linking (`NativeComponentContext` + `NativeComponentLinker::define_{export,instance_bag,export_from,instance_from,all_exports_from}` with shared guest resources and destructors), and cooperative single-fiber async suspension across composed sync and Component Model Async `0.3` chains.
- **Rust embedding API (`wtime-component-host`, `#![forbid(unsafe_code)]`)**:
  - `NativeComponent`, `NativeComponentComposer`, `NativeComponentContext`, `NativeComponentLinker`, `NativeComponentInstancePre`, `TypedComponentFunc<P, R>`, direct core-to-core flat scalar bypass, single-threaded cooperative `AsyncComponentRuntime`, and `serve_wasi_http` / `serve_wasi_p3_http`.

## Quick Start

```bash
# Run a Core WASI P1 (+ wasi:threads), WASI P2, or WASI P3 command
wtime-run --ro-dir ./data::/data --fuel 50000000 app.wasm -- arg1 arg2

# Ahead-of-time compile a module or component into a .cwasm bundle, then run it
wtime-run compile --fuel --epoch app.wasm -o app.cwasm
wtime-run --allow-precompiled --fuel 50000000 app.cwasm

# Compose components at runtime (`--plug`) or emit a standalone composed component binary
wtime-run --plug middleware.wasm --plug logger.wasm app.wasm
wtime-run compose --plug middleware.wasm --plug logger.wasm app.wasm -o composed.wasm

# Serve a WASI P2 or WASI P3 HTTP handler component with pooling, HTTP/2, and TLS 1.3
wtime-run serve \
  --addr 0.0.0.0:8443 \
  --workers 0 \
  --pooling \
  --tls-cert ./cert.pem --tls-key ./key.pem \
  --epoch-ms 5000 \
  --access-log \
  handler.wasm
```

## CLI Reference

### `wtime-run [OPTIONS] <module.wasm|artifact.cwasm> [-- args...]`

| Flag | Description |
| --- | --- |
| `--dir HOST[::GUEST]` | Preopen `HOST` directory read/write at `GUEST` (default: `HOST`) |
| `--ro-dir HOST[::GUEST]` | Preopen `HOST` directory read-only at `GUEST` (default: `HOST`) |
| `--env K=V` | Expose environment variable `K=V` to the guest |
| `--spectre` | Enable Spectre v1 bounds clamping and speculation barriers |
| `--fuel N` | Enable Store fuel metering and supply `N` fuel units |
| `--epoch-ms N` | Interrupt guest execution after `N` milliseconds via epoch deadline |
| `--max-threads N` | Max concurrent `wasi:threads` child threads (default: `64`) |
| `--allow-net` | Allow outbound WASI P2/P3 sockets and HTTP to all hosts |
| `--allow-loopback` | Allow WASI P2/P3 sockets and HTTP strictly to loopback |
| `--tls-ca-cert PATH` | Trust additional PEM root CA certificate for outbound HTTPS (`tls`) |
| `--cache-dir DIR` | Hardened on-disk AOT artifact cache directory |
| `--allow-precompiled` | Trust and load precompiled native `.cwasm` artifacts |
| `--plug [IMPORT=]PATH` | Repeatable plug component satisfying matching imports of the root component |

### `wtime-run serve [SERVE OPTIONS] <component.wasm|component.cwasm>`

Supports `--addr HOST:PORT`, `--workers N` (`0` = auto-detect CPUs), `--pooling`, `--pooling-max-instances N`, `--fuel N`, `--epoch-ms N`, `--shutdown-timeout-ms N` (default `30000`), `--access-log`, `--no-http2`, `--allow-precompiled`, `--plug [IMPORT=]PATH`, `--tls-cert PATH`, `--tls-key PATH`, `--allow-net`, `--allow-loopback`, `--tls-ca-cert PATH`, `--cache-dir DIR`, `--dir`, `--ro-dir`, `--env`, and `--spectre`.

### `wtime-run compile [COMPILE OPTIONS] <input.wasm> -o <output.cwasm>`

Supports `-o, --output PATH` (required), `--plug [IMPORT=]PATH`, `--fuel`, `--epoch` / `--epoch-ms [N]`, `--spectre`, and `--cache-dir DIR`.

### `wtime-run compose --plug [IMPORT=]PATH ... <socket.wasm> -o <output.wasm>`

Statically composes one or more plug components into `<socket.wasm>` via `wtime_component::ComponentComposer` (validating exact/SemVer interface wiring, diamond host imports, and cycle-free topological order) and writes a standalone WebAssembly Component Model binary to `-o, --output PATH`.

## Building & Testing

```bash
cargo build --release --locked --features tls --manifest-path tools/wtime-component-host/Cargo.toml --bin wtime-run
cargo test --locked --manifest-path tools/wtime-component-host/Cargo.toml --features tls -- --test-threads=1
```

## License

Dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).
