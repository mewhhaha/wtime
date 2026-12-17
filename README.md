# wtime (Goose Edition)

**A WebAssembly Core 3.0 + Phase 3–5 runtime, ahead-of-time compiler, WASI host, Component Model toolkit, and conformance runner — rewritten entirely in [Goose](https://github.com/aardappel/goose), compiled with [`goosew`](https://github.com/mewhhaha/goose-to-wasm) and the previous `wtime-aot`.**

**Migrating from Rust?** [v0.16.0](https://github.com/mewhhaha/wtime/releases/tag/v0.16.0) is the final Rust release. The v0.17.4 Goose tools keep the C API and AOT library ABI 8. Projects that import the Rust crates directly should keep a Rust checkout or migrate to the [C header](include/wtime.h) or Goose APIs. Rebuild cached native code after upgrading. See [trusted bundle compatibility](docs/development.md#reading-trusted-rust-bundles-with-goose) before exchanging precompiled artifacts.

The [locked conformance suites](docs/development.md#locked-conformance-suites) cover 145,760 assertions. The [test inventory](docs/reference-coverage.tsv) distinguishes direct comparisons, shared coverage and unmapped Rust tests. [Performance comparisons](https://github.com/mewhhaha/wtime/issues/25) are ongoing. The reports in `docs/verification` describe Rust v0.16.0.

No Rust toolchain required to build wtime · Static default Linux tools with optional host-only TLS · Direct `goosew` -> Wasm64 -> `wtime-aot` native ELF64 bootstrap

---

## Architecture

The runtime and tools in `src/` use Goose arenas (`root struct`). The runtime manages the guest’s WebAssembly GC heap.

| Module / Binary | Entrypoint | Role |
| --- | --- | --- |
| **`wtime-types`** | `src/types/` | Core 3.0 + Phase 3–5 types, `FeatureSet`, `ResourceLimits`, structured `Error`, `Value` |
| **`wtime-decode`** | `src/decode/` | Bounded LEB128/UTF-8 binary decoder, all Core 3.0 + Phase 3–5 opcodes, compact imports, branch-hint metadata |
| **`wtime-validate`** | `src/validate/` | WebAssembly validator with recursive type groups, GC subtyping, custom descriptors, polymorphic stack checker, feature gating |
| **`wtime-runtime`** | `src/runtime/` | Lazy 64 KiB paged linear memory (`memory32`/`memory64`/multi-memory/custom page sizes), floating-point and wide 128-bit arithmetic, software SIMD, GC heap, exceptions (`try_table`/`throw`/`throw_ref`), stack switching continuations, atomics, fuel metering |
| **`wtime-cli`** | `src/wtime_cli.goose` | CLI for `check`, `exports`, `hints`, and `run` with `--profile`, `--fuel`, and exit codes `0..5` |
| **`wtime-aot`** | `src/wtime_aot.goose` | Standalone AOT compiler with pure-Goose `--backend x64` (ELF64 `ET_EXEC` + `--cdylib` ABI 8), `--backend aarch64` (ELF64 `ET_EXEC` + `--cdylib`), `--backend c`, `--backend rust`, and content-addressed `build --cache` |
| **`wtime-wasi`** | `src/wtime_wasi.goose` | WASI Preview 1 host and runner |
| **`wtime-wasi-run`** | `src/wtime_wasi_run.goose` | Native Linux x64 and [ARM64](docs/development.md#arm64-preview-1-commands) Preview 1 command runner with environment, directory mounts, fuel and epoch deadlines |
| **`wtime-goose`** | `src/wtime_goose.goose` | Goose-to-Wasm module host (`goose.*`, `env.gs_os_*`, WASI subset, `--timing-json`) |
| **`wtime-conformance`** | `src/wtime_conformance.goose` | S-expression parser, WAT->Wasm binary encoder (`encode`), and `.wast` spec runner (`run`) with `spectest` host |
| **`wtime-probe`** | `src/wtime_probe.goose` | Development tool for [isolated validation and execution comparisons](docs/development.md#probe-and-feature-profiles) |
| **`wtime-run`** | `src/wtime_run.goose` | Execute core and component commands, serve HTTP, compile and compose |
| **`wtime-component`** | `src/wtime_component.goose` | Check and inspect WIT, core modules and Component Model binaries |
| **`wtime-bindgen`** | `src/wtime_bindgen.goose` | [WIT bindings](docs/development.md#binding-generator) for scalar Rust host functions and Goose interface declarations |
| **`wtime-c-api`** | `src/wtime_c_api.goose` + `include/wtime.h` | [Shared and static C99 libraries](docs/development.md#c-linking-and-embedding) for Linux and macOS on x64 and ARM64, and Windows x64 |

---

## Building with `goosew` and the previous `wtime-aot`

The build script bootstraps all eleven entrypoints in two stages.

1. **`goosew`** compiles each `src/wtime_*.goose` entrypoint to direct WebAssembly (`--target wasm-direct --wasm-memory64 --wasm-max-pages 262144 -O2`). The probe uses 3,072 pages to fit the test harness’s address space limit. The direct x64 `wtime-run.elf` bootstrap uses `-O1` to fit the previous compiler’s signature limit. The Linux x64 launcher uses the second-stage host built at `-O2` by default.
2. **Previous `wtime-aot`** compiles each `.wasm` module to a statically linked native Linux ELF64 executable at `build/<name>.elf`.

The Linux x64 build also produces [`libwtime_tier.so`](docs/wtime-aot/host/examples/auto_tier/README.md) for hosts that opt into per-instance code promotion. To build just the compiler and its companion, run `python3 -B scripts/build.py --target wtime-aot --target wtime-tier`. Package the [single-file Linux compiler](docs/development.md#installing-the-linux-tools), the library and the Pen check with `python3 -B scripts/package_aot.py dist/wtime-aot-linux-x64.tar.gz`.

On Linux x64 a private Goose linker builds `libwtime_c_api.so` and `libwtime_c_api.a`. Both provide the 77 public functions in `include/wtime.h`. Link legacy scalar calls against `build/libwtime_scalar.so`. For generated x64 guest libraries, set `WTIME_AOT_DIRECT_EXPORTS=1` during compilation to request legacy direct integer exports alongside the Library Protocol. Its native module compiler supports a subset of Wasm. Linux ARM64 also ships the separate scalar library.

On Linux x64, `build/wtime-cli` uses a second-stage host for bounded file and stream reads and stdout error handling. The direct bootstrap executable checks the module size after reading the file.

The [Windows and Mac build instructions](docs/development.md#windows-and-mac-command-line-tools) cover `wtime-cli`, `wtime-conformance`, `wtime-probe`, `wtime-wasi` and `wtime-component`. On [Windows x64](https://github.com/mewhhaha/wtime/actions/runs/49871590120/job/153683780294), [Intel Macs](https://github.com/mewhhaha/wtime/actions/runs/49871590120/job/153683780463) and [Apple Silicon](https://github.com/mewhhaha/wtime/actions/runs/49871590120/job/153683780373), the CLI matched 268 Rust cases and the conformance runner matched all 145,760 assertions in the four locked suites at `6d7d241f`. The Preview 1 interpreter supports clocks, random bytes, arguments, binary pipes and handle-relative directory mounts. The [native C tests](scripts/check_c_embedding.py) cover core module exchange, callbacks, snapshots and Preview 1 commands. The [desktop runner](docs/development.md#desktop-http-workers) also serves HTTP/1.1 and HTTP/2.

**Runner support and security.** The `wtime-run` help and error appendix reproduce the Rust v0.15 CLI text for compatibility. The platform and optional feature descriptions there refer to the Rust host. This Goose build provides native Store execution, directory handles and HTTP serving on Linux x64. On [Linux ARM64](docs/development.md#arm64-preview-1-commands) it compiles and loads supported core and component commands, caches native images and serves HTTP/1.1. HTTPS uses system OpenSSL 3 in the optional [Linux](docs/development.md#optional-system-tls-on-linux) and [desktop](docs/development.md#windows-and-mac-command-line-tools) hosts. Pooling and speculation barriers have different coverage across platforms. Only load trusted precompiled files. They execute with host privileges. Read the [Goose isolation limits](docs/architecture/security-model.md) before deploying workers.

On Linux x64 the `build/wtime-run`, `build/wtime-wasi-run` and `build/wtime-wasi` launchers use second-stage executables with [Preview 1 directory handles](docs/development.md#wasi-preview-1). The runner supports [command and per-request fuel and deadlines](docs/development.md#runner-fuel-and-deadlines). The component runner also supports [standard stream polling](docs/development.md#component-execution), [Preview 2 files](docs/development.md#preview-2-files-on-linux-x64), [opt-in TCP and UDP](docs/development.md#preview-2-sockets-on-linux-x64), [Preview 2 HTTP/1.x](docs/development.md#preview-2-http-on-linux-x64) and [Preview 2 and 3 HTTP/2 serving](docs/development.md#plaintext-http2-serving-on-linux-x64). On Linux x64, [`wtime-run compile`](docs/development.md#compiling-store-images-on-linux-x64) generates native Store images for a subset of integer Wasm. The [component command runner](docs/development.md#component-execution) compiles supported Wasm in memory before execution. The runner accepts [trusted native core modules and component bundles](docs/development.md#running-trusted-native-core-modules-on-linux-x64) with explicit `--allow-precompiled`. Those artifacts execute with host privileges. The direct bootstrap executables remain available without these native imports.

```sh
# Type-check all Goose targets
python3 -B scripts/build.py --check-only

# Compile all eleven entrypoints with goosew and the previous wtime-aot
python3 -B scripts/build.py --goosew /path/to/goosew --wtime-aot /path/to/prev-wtime-aot

# Run the full end-to-end verification suite
python3 -B scripts/test.py
```

The full test suite compiles generated C and [Rust guest projects](docs/development.md#rust-source-backend-on-linux). Install a C compiler and Rust 1.99.0 with Cargo for these tests.

`scripts/build.py` automatically discovers `goosew` (`$GOOSEW`, `PATH`, `~/.local/bin/goosew`) and the previous `wtime-aot` (`$WTIME_AOT_BIN`, `PATH`, `~/.local/lib/goose-to-wasm/wtime-aot`, `~/.local/bin/wtime-aot`).

---

## Optimization

The Store automatically selects register bytecode for eligible loops and direct calls across the CLI and embedded hosts. The x64 compiler optimizes each function independently. No mode selection is required. See [automatic optimization](docs/development.md#automatic-optimization) for fallback and compatibility details.

## Quick Start

`wtime-aot` defaults to generating a Rust guest project. For a native Linux executable, specify `--backend x64` or `--backend aarch64` and provide a module with a start section or an exported `_start` function. See [AOT options and checks](docs/development.md#aot-options-and-entry-points).

```sh
# Validate, inspect, and execute Wasm modules
build/wtime-cli check examples/memory64-table64.wasm
build/wtime-cli exports examples/memory64-table64.wasm
build/wtime-cli run examples/memory64-table64.wasm memory_roundtrip

# Inspect WIT and validate a component
build/wtime-component inspect tests/fixtures/wit/calc.wit
build/wtime-component check tests/fixtures/precompiled/p2.wasm

# Run .wast conformance scripts or encode .wat to .wasm
build/wtime-conformance run tests/fixtures/conformance/scalar.wast tests/fixtures/conformance/core_suite.wast
build/wtime-conformance encode tests/fixtures/cli/add.wat -o /tmp/add.wasm

# Run a named suite and save the assertions, input hashes and replay command
build/wtime-conformance run --profile all-phase3-core --suite interactions --report build/report.json

# Compile and run the Goose example on Linux x64
goosew examples/hello.goose --target wasm-direct --wasm-memory64 --wasm-max-pages 32 -O2 -o build/hello.wasm
build/wtime-aot build/hello.wasm --backend x64 -o build/hello
build/hello

# Generate bindings from WIT
build/wtime-bindgen tests/fixtures/wit/calc.wit --lang goose
```

---

## Documentation

- [Development & Verification Guide](docs/development.md)
- [Core Wasm Spec Scope](docs/architecture/scope.md)
- [Rust API & Ownership Reference](docs/architecture/api.md)
- [`wtime-aot` x64 ABI 8 Contract](docs/wtime-aot/x64-abi.md)
- [Changelog](CHANGELOG.md) · [Security](SECURITY.md)
