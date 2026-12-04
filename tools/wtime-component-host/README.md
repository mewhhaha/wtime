# `wtime-run` & `wtime-component-host`

Native WebAssembly Component Model & WASI runner powered by `wtime-aot-host` (`x86_64` Linux/Windows and `aarch64` Linux/macOS).

## Features

- **Unified binary auto-detection**: runs both core WebAssembly modules (WASI Preview 1 `_start`) and WebAssembly Components (WASI Preview 2 `wasi:cli/run@0.2.0` and `wasi:http/incoming-handler@0.2.0`).
- **OS-confined filesystem sandbox**: handle-relative preopened directories (`openat2(RESOLVE_BENEATH)` on Linux, `dirfd` walk on macOS, handle-anchored Win32 `GetFinalPathNameByHandleW` + reparse/ADS/DOS-device checks on Windows).
- **WASI Preview 2**: clocks, monotonic timers, pollables, streams, filesystems, stdio, terminals, secure & insecure random, `wasi:sockets@0.2.0` (deny-all by default), and `wasi:http@0.2.0` client & HTTP/1.1 server (`wtime-run serve`).
- **Hardening & resource limits**: opt-in `--spectre` bounds clamping + speculation barriers, `--fuel N`, `--epoch-ms N`, and default-deny networking (`--allow-loopback` / `--allow-net`).
- **Rust embedding API (`wtime-component-host`, `#![forbid(unsafe_code)]`)**: `NativeComponent`, `NativeComponentLinker`, zero-allocation `TypedComponentFunc<P, R>`, direct core-to-core flat scalar bypass, and single-threaded cooperative `AsyncComponentRuntime`.

## Quick Start

```bash
# Run a core WASI Preview 1 module or WASI Preview 2 component
wtime-run --ro-dir ./data::/data --fuel 50000000 app.wasm -- arg1 arg2

# Serve a WASI Preview 2 wasi:http/incoming-handler component
wtime-run serve --addr 127.0.0.1:8080 handler.wasm
```

## License

Dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).
