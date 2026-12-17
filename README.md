# wtime

**A safe-Rust, zero-dependency WebAssembly Core 3.0 runtime — with an optional ahead-of-time compiler for native speed.**

`#![forbid(unsafe_code)]` · **0** external production deps · **Wasm Core 3.0 + Phase 3–5** · **No JIT in the core runtime**

---

## Two Layers

Most WebAssembly runtimes force a choice between a large `unsafe` JIT and an incomplete interpreter. `wtime` separates them:

- **Core runtime (`crates/*`)** — 100% safe Rust, zero third-party deps, full Core 3.0 + Phase 3–5 support (GC, exceptions, threads, memory64, SIMD, continuations), fuel metering, and cancellation.
- **Optional AOT compiler (`tools/wtime-aot`)** — compiles validated `.wasm` ahead of time to native code with pure-Rust backends (`x64`, `aarch64`, zero LLVM) or `c` / `rust` backends.

![wtime two-layer architecture](docs/assets/architecture.svg)

---

## Benchmarks

Every chart below verifies **bit-exact output parity** across all engines. Full tables and reproduction commands live in **[docs/benchmarks.md](docs/benchmarks.md)**.

### At a Glance (vs. Wasmtime)

![At a glance speedup and size reduction vs Wasmtime](tools/wtime-aot/charts/summary.svg)

### Scalar & SIMD Kernels (vs. Node V8 & Bun JSC)

In `v0.1.10`, pure-Rust `--backend x64` sweeps **all 6 kernels** — averaging **1.89× faster than V8** and **1.96× faster than Bun JSC** with `--guard-pages` (**2.03× / 2.12×** total time), and **1.74× / 1.80× faster** with default software bounds checks.

![v0.1.10 scalar and SIMD kernels vs Node V8 and Bun JSC](docs/assets/v0110-vs-v8-jsc.svg)

### Wasm Kernels (vs. Wasmtime & V8)

Pure-Rust `--backend x64` sweeps all 6 kernels over Wasmtime (**7.18×** geomean) and V8 (**5.55×** geomean), including `heapsort_i32` (**24.8 µs** vs. `31.1 µs` V8 and `32.0 µs` Wasmtime).

![Execution time on Wasm kernels comparing wtime-aot backends, Wasmtime, and V8](tools/wtime-aot/charts/runtime-kernels.svg)

### Real Programs & Self-Hosting Compiler

Across 18 real workloads, `--backend rust` runs **1.3–13× faster than Wasmtime** and **2.8–148× faster than V8**.

![wtime-aot execution speedup vs Wasmtime and V8](tools/wtime-goose/charts/run.svg)

### Compile Time, Incremental Rebuilds, & Warm Load

For fast x86-64 cold builds, use [`--baseline`](tools/wtime-aot/README.md#fast-x64-cold-builds).
On two game modules, v0.10.0 baseline builds took **46.5 ms** and **11.6 ms**
versus **250.2 ms** and **59.3 ms** with the same release’s default optimizer.
Large baseline builds can stream validation into the compiler with one or
more workers, reducing [peak memory](docs/benchmarks.md#streaming-validation-and-x64-calls).
The [cold-build measurements](docs/benchmarks.md#x64-cold-builds) cover compile
time, compiler memory, and output size. The default optimizer generally produces
smaller, faster code and supports incremental function reuse.

For Rust hosts, the default [`OptLevel::Speed`](tools/wtime-aot/README.md#store-optimization-levels)
now compiles eligible uncached x64 Store modules one function at a time.
On [Goose and Gdev](docs/benchmarks.md#default-speed-for-x64-store-modules)
it used 21–33% fewer compiler instructions than the previous whole-module
optimizer and produced 4–10% smaller images. Large loops deep in the call
graph can still run more slowly. Existing callers can remove the deprecated
`FastCompile` or `ShortRun` setting.

The Linux x86-64 AOT archive now includes an optional
[online tiering library](tools/wtime-aot/host/examples/auto_tier/README.md).
It lets Pen start with baseline code and optimize frequently called functions
during gameplay. The standalone CLI still defaults to full
optimization.

On a 4,572-function (`6.39 MiB`) Wasm app, pure-Rust `--backend x64` compiles **2.44× faster cold** (`178 ms`), rebuilds 1-function edits **18.0× faster** (`24 ms`), and loads **60× faster** (`0.033 ms`) than Wasmtime.

![Cold compilation time comparing wtime-aot backends and Wasmtime](tools/wtime-aot/charts/compile-cold.svg)

![Incremental rebuild, warm load, and cache hit latency](tools/wtime-aot/charts/compile-hot.svg)

---

## Choosing a Mode

![Choosing a wtime execution mode: compile speed vs. runtime speed](docs/assets/modes.svg)

| Mode | Best for | External tools | Highlights |
| --- | --- | --- | --- |
| **`wtime-runtime`** *(core)* | Untrusted plugins, full spec coverage | None | `#![forbid(unsafe_code)]`, fuel, cancellation, optional `register-executor` |
| **`wtime-aot --backend x64 --baseline`** | Short cold builds | None | Direct scalar and SIMD emission, optional profile-guided optimization |
| **`wtime-aot --backend x64`** / **`aarch64`** | Fast edit-compile-run & zero-LLVM AOT | None | `.so` & static binaries, incremental rebuilds, optional `--guard-pages` |
| **`wtime-aot --backend c`** | C toolchain integration & CET hardening | Clang + `ld.lld` | Sharded `-O2` `.so` builds with shadow-stack support |
| **`wtime-aot --backend rust`** | Peak LLVM `-O3` standalone binaries | `rustc` | `#![forbid(unsafe_code)]` guest codegen, sandboxed executables |

---

## Quick Start

### Safe-Rust interpreter

```sh
cargo run --locked -p wtime-cli -- check module.wasm
cargo run --locked -p wtime-cli -- --fuel 100000 run module.wasm add i32:20 i32:22
```

For Rust embedding, see **[docs/embedding.md](docs/embedding.md)** and **[examples/](examples/README.md)**.

### Ahead-of-time compiler (`wtime-aot`)

```sh
cargo build --locked --release --manifest-path tools/wtime-aot/Cargo.toml

# Pure-Rust x86-64 shared library (no LLVM/Clang)
tools/wtime-aot/target/release/wtime-aot build module.wasm --cache /tmp/aot --cdylib --backend x64

# Fast x86-64 development build
tools/wtime-aot/target/release/wtime-aot module.wasm --backend x64 --baseline --cdylib -o module.so

# Standalone sandboxed binary via safe-Rust codegen
tools/wtime-aot/target/release/wtime-aot build module.wasm --cache /tmp/aot
```

---

## Documentation

- **Performance** — [Benchmarks & methodology](docs/benchmarks.md) · [Goose & interpreter benchmarks](tools/wtime-goose/README.md)
- **Using `wtime`** — [Embedding guide](docs/embedding.md) · [Native examples](examples/README.md) · [CLI, crates, & testing](docs/development.md)
- **AOT Compiler** — [`wtime-aot` guide & threat model](tools/wtime-aot/README.md) · [x64 ABI & safety contract](docs/wtime-aot/x64-abi.md)
- **Component Model, WASI, & SDKs** — [`wtime-run` & WASI P2/P3 host](tools/wtime-component-host/README.md) · [`wtime-bindgen` (WIT bindings)](tools/wtime-bindgen/README.md) · [`wtime-c-api` (C99 embedding SDK)](tools/wtime-c-api/README.md)
- **Architecture & Release** — [Spec scope](docs/architecture/scope.md) · [API contract](docs/architecture/api.md) · [Security model](docs/architecture/security-model.md) · [Release readiness (`v0.16.0`)](docs/release-readiness.md) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md)
