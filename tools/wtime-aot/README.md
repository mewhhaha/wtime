# wtime-aot: Ahead-of-time WebAssembly compiler (Rust, C99/Clang, direct x86-64, and AArch64)

`wtime-aot` is a standalone opt-in AOT compiler excluded from the core workspace
dependency graph. It validates each WebAssembly module with `wtime`'s decoder and
validator and compiles it ahead of time through one of four backends:

- **`--backend rust`** (default): translates admitted Wasm into safe-Rust crates
  (`#![forbid(unsafe_code)]` for all generated Wasm code and `wtime-aot-rt`)
  compiled by `rustc`/LLVM — supports standalone Goose executables and
  `--cdylib` shared libraries (the latter adds a thin C-ABI FFI boundary
  for opaque instance/active-call handles, MXCSR isolation, and calling-thread
  stack-floor checks).
- **`--backend c`** (`--cdylib`, `--c-opt auto|O2|O1|O0`): emits sharded
  C99 with a content-addressed, SHA-256-verified per-shard object cache
  (`c-obj/`) compiled by Clang/GCC and linked with `ld.lld`/`ld` (with
  `-fcf-protection=return` CET shadow-stack hardening, `-fstack-clash-protection`,
  and calling-thread stack checks on Linux x86-64). Supports all 236 fixed-width
  Wasm SIMD opcodes, with guest floating-point control isolated from the host
  on x86-64 (MXCSR) and AArch64 (FPCR).
- **`--backend x64`** (`--cdylib` or standalone static Linux x86-64
  `ET_EXEC`): a self-contained pure-Rust (`#![forbid(unsafe_code)]`) SSA
  optimizer, register allocator, independent IR/allocation verifier (enabled by
  default in `X64CompileOptions`, single-shot CLI, and debug builds; opt-in via
  `WTIME_AOT_VERIFY=1` for release `build --cache`), x86-64 assembler (with
  `x64-v3` BMI1/BMI2/AVX2 + runtime OSXSAVE/XGETBV gating), and ELF64 linker
  with zero external compilers, zero subprocesses, and zero `libc`/`DT_NEEDED`
  runtime dependencies. Supports `memory32`, `memory64` (with 1-branch
  wrap-proof bounds checks), `multi-memory` (up to 64 extra memories),
  `table64` (64-bit table indexing/bounds checks and mixed 64↔32 `table.copy`),
  `function-references` (`call_ref`, `return_call_ref`, `ref.as_non_null`,
  `br_on_null`, `br_on_non_null`, typed `(ref $t)`/`(ref null $t)`, explicit
  table initializers), full passive/declarative bulk memory & table ops
  (`memory.init`, `data.drop`, `table.init`, `elem.drop`, `table.copy`,
  `table.grow`, `table.size`, `table.fill`, `ref.func`, `ref.null`, dynamic
  `call_indirect` & growable `funcref`/`externref`/`exnref` tables with zero
  overhead on static modules), `wide-arithmetic` (`0xfc13..=0xfc16`),
  `exception_handling` (`try_table`/`throw`/`throw_ref`/`exnref`), `tail_call`
  (`return_call` / `return_call_indirect` / `return_call_ref` with O(1) frame
  reuse), all 236 fixed-width 128-bit Wasm SIMD opcodes + all 20 `relaxed_simd`
  opcodes, `.delta` incremental cache sidecars, and standalone `ET_EXEC`
  `8 GiB + 64 KiB` guard-page BCE + Goose Ryū float/OS/search sandbox imports
  (`env::gs_os_*`, `env::gs_find_*`, `--allow-files`, `--allow-env`, `openat2`
  + `RESOLVE_BENEATH` + `O_NOFOLLOW`, zero signal handlers in `--cdylib`).
  See [docs/wtime-aot/x64-abi.md](../../docs/wtime-aot/x64-abi.md) for the
  exact admission, ABI, stack, signal, and CET `rdsspq` contract.
- **`--backend aarch64`** (`--cdylib` or standalone static Linux AArch64
  `ET_EXEC`): a self-contained pure-Rust (`#![forbid(unsafe_code)]`) multi-core
  ARMv8-A backend (`--jobs`) with full 236+20 NEON SIMD, `table64`,
  `function-references`, passive/declarative bulk memory & table ops,
  `wide-arithmetic`, `multi-memory`, `exception_handling`, O(1)-stack
  `tail_call`, and `memory64` parity, constant rematerialization, 2-pass
  hot-fallthrough trace block layout, vote-counted coalescing + ABI hints,
  branch inversion (`cbz`/`b.cond`), zero-frame leaf prologue stack-check
  elision, per-function incremental caching (`<cache>/a64-inc/` + companion
  `.vidx` incremental validation, byte-for-byte ELF identical to cold builds),
  standalone `ET_EXEC` `8 GiB + 64 KiB` guard-page BCE (`memory32` only, zero
  signal handlers in `--cdylib`) + WASI/Goose/Ryū/OS-sandbox runtime
  parity, paired `stp`/`ldp` frames, `[mem_base, addr, uxtw]` addressing,
  `val_upper32_zero` redundant-`uxtw` elision, shifted-`ADD`/`SUB` multiply
  strength reduction, and `madd`/`msub` fusion, emitting Linux AArch64 ELF64
  shared libraries (wtime-aot cdylib ABI 8) and static executables with zero external
  compilers or cross-toolchains (tested natively on `ubuntu-24.04-arm` in CI).

Nothing is JIT-compiled at run time.

## Backends and benchmarks

Measured on AMD Ryzen 7 7800X3D (8C/16T), Linux 7.3.5, Clang 23.1.5, Rust 1.99.0,
Wasmtime 49.0.3, and Node v26.5.0 (`2026-11-25`) with exact output parity
verified across every engine (`tools/wtime-aot/charts/results.json`; full tables
and methodology in [docs/benchmarks.md](../../docs/benchmarks.md)).

Reproduce the self-contained kernel dataset and charts anywhere with `clang`,
`rustc`, and `node`:

```sh
cargo build --locked --release --manifest-path tools/wtime-aot/Cargo.toml
python3 -B tools/wtime-aot/bench.py --kernels-only --cold-rounds 5 -o target/aot-kernels.json
python3 -B tools/wtime-aot/chart.py target/aot-kernels.json -o target/aot-charts
```

Pass `--wasmtime-driver PATH` and/or `--large-wasm PATH` to include Wasmtime
and a multi-thousand-function `.wasm` module in the cold, incremental, and warm
load benchmarks.

### Representative Wasm kernels runtime

![Representative Wasm kernels runtime](charts/runtime-kernels.svg)

### Cold compilation time (empty cache, multi-core)

![Cold compilation time](charts/compile-cold.svg)

### Incremental rebuild, warm load, & cache hit

![Incremental rebuild, warm load, and cache hit](charts/compile-hot.svg)

## Usage

For untrusted modules, use `wtime-aot build` (see [Uploaded modules](#uploaded-modules)):

```sh
# Standalone sandboxed Goose program (--backend rust)
program=$(tools/wtime-aot/target/release/wtime-aot build upload.wasm --cache /srv/aot)
$program --allow-files /srv/job/42 --time-limit 10 -- program arguments < input

# Shared library (cdylib) with the direct pure-Rust x86-64 or AArch64 backend (zero external compiler deps)
lib=$(tools/wtime-aot/target/release/wtime-aot build game.wasm --cache /srv/aot --cdylib --backend x64)
lib_arm64=$(tools/wtime-aot/target/release/wtime-aot build game.wasm --cache /srv/aot --cdylib --backend aarch64)

# Standalone static Linux executable with pure-Rust x86-64 or AArch64 backend
bin=$(tools/wtime-aot/target/release/wtime-aot build prog.wasm --cache /srv/aot --backend x64)

# Shared library (cdylib) with the sharded C99/Clang backend
lib=$(tools/wtime-aot/target/release/wtime-aot build game.wasm --cache /srv/aot --cdylib --backend c --c-opt auto)
```

To generate a Rust crate by hand:

```sh
cargo build --locked --release --manifest-path tools/wtime-aot/Cargo.toml
tools/wtime-aot/target/release/wtime-aot module.wasm -o out/ [--name NAME] [--module-path PATH]
cd out && cargo build --release
out/target/release/aot-module [--timing-json path] [-- program arguments]
```

When linking C sources emitted by `--backend c --cdylib` on Linux,
`-DWT_LINEAR_MEMORY_NO_THP` gives each guest's linear memory its own mapping
and requests base pages with `MADV_NOHUGEPAGE`. This can reduce peak RSS for
guests that touch a small part of their reservation on hosts with transparent
huge pages enabled. The advice is best effort. The Wasm memory limits and
wtime-aot cdylib ABI stay the same.

## Fast x64 cold builds

Use `--backend x64 --baseline` for shorter compile times when developing
standalone executables or ABI 8 shared libraries. The default x64 compiler
remains the better choice for execution speed and smaller binaries.

```sh
aot=tools/wtime-aot/target/release/wtime-aot
WTIME_AOT_TIMINGS=1 "$aot" game.wasm --backend x64 --baseline --cdylib -o game.so
"$aot" build game.wasm --backend x64 --baseline --cdylib --cache /tmp/my-aot-cache

# Use the same private cache directory before and after each edit.
WTIME_AOT_TIMINGS=1 "$aot" build game.wasm --backend x64 --baseline --incremental \
  --cdylib --cache "$HOME/.cache/wtime/dev"

# Train a standalone program and optimize its frequently executed functions.
"$aot" prog.wasm --backend x64 --pgo-gen prog.wtpgo -o train
./train
"$aot" prog.wasm --backend x64 --baseline --pgo-use prog.wtpgo -o prog
```

For eligible inputs of 256 KiB through 12 MiB without an active profile,
baseline, automatic tiering and the optimizer share a compact instruction
format produced by [streaming validation](../../docs/architecture/api.md#projected-validation),
including with `--jobs 1`. The decoder passes local accesses, `i32.const`
and scalar numeric instructions directly to the type checker and compiler
visitor. Each worker retains the instructions needed for x64 admission
and records six-byte operations and a separate array of 64-bit literals.
Direct emission consumes these arrays after validation and releases them as
each function finishes. For cold optimized builds, each worker expands one
function at a time into a reusable buffer for SSA lowering. If a conservative
resource check fails, the compiler uses full validation for exact accounting
and diagnostics.

For larger inputs the optimizer keeps full validation. Baseline and automatic
tiering retain only the admission projection and decode bodies again on
demand. All paths share the same ABI.

After Wasm validation and x64 admission, workers compile the largest functions
first. The linker receives the results in module order. The compiler scans
local lifetimes, places frequently used locals within short displacement
range of either frame base, and keeps short-lived values in registers.
When a callee-saved register is free,
it can hold a frequently accessed local across calls. Arguments and results
can move directly between registers and local slots. A single-use temporary
can stay on the operand stack across a neighboring local read. Integer arithmetic can
consume register locals directly and fold an operand into a commutative
operation even when the computed result is on the right. Scalar loads from
the same address local can share one range check across pure arithmetic and
other loads. The scan stops at control flow, stores, changes to the address
local and instructions that could raise a different trap.
The compiler emits scalar operations and common SIMD operations directly,
with stack and memory checks. Functions
with vector arguments or results, dynamic indirect calls, or instructions
outside the direct emitter's subset use SSA with a reduced set of passes.

For smaller shared libraries, `--baseline --guard-pages` uses the existing
[guard-page trap handler](../../docs/wtime-aot/x64-abi.md) for eligible memory32
accesses. This reserves just over 8 GiB of virtual address space per instance,
installs a SIGSEGV handler and keeps the library mapped after `dlclose`.
The default shared library uses explicit checks. Both modes can fold constant
addresses inside the declared memory minimum.

With a matching profile, either a hot entry count or a hot branch count selects
the full per-function optimizer. Hot callers can inline small helpers that
read the same module's linear memory. The optimizer carries their bounds
checks into the caller. Cross-module inlining still requires pure helpers.
Selection happens at build time. Execution never triggers recompilation.

For standalone targets, GC, exceptions, continuations, threads, shared
memory, memory64, profile generation, debug info, fuel metering, size
optimization, Spectre mitigations and custom IR limits use the regular
pipeline. [Store modules](#store-optimization-levels) always use SSA.
IR and register allocation verification apply to functions that use SSA.

The baseline caches whole artifacts by default. For repeated small edits,
`build --backend x64 --baseline --incremental` also saves verified validation
summaries and unlinked function bodies. On a matching module shell and
compiler configuration it can reuse unchanged functions and relink the
library. A missing code entry triggers fresh compilation. The first build
costs extra CPU, memory and disk space. Leave the flag off for one-shot
builds. It cannot be combined with PGO or Spectre mitigations.

Set `WTIME_AOT_TIMINGS=1` on a cache miss to see the number of functions and
instructions compiled directly, profile-selected hot functions, and fallback
functions. Incremental builds report `reused` and `compiled` counts instead.
The Rust entry point for one-shot builds is `x64::compile_wasm_to_x64_baseline` with
the same input and options as `x64::compile_wasm_to_x64_so`.

Linux x64 also has an opt-in [tiering host and Pen integration](host/examples/auto_tier/README.md).
It starts with counting baseline code and optimizes frequently entered functions
in the background. The guest thread installs completed batches between calls or
while suspended in a synchronous host callback. Tiering is separate from
the compiler CLI and Store defaults.

<a id="short-lived-x64-store-modules"></a>

### Store optimization levels

Rust hosts can leave `Config::new()` unchanged for the default `Speed` policy.

| `OptLevel` | Behavior |
| --- | --- |
| `Speed` (default) | Optimizes one function at a time on eligible uncached x64 Store builds. Uses whole-module optimization otherwise. |
| `SpeedAndSize` | Uses the size-conscious optimizer. |
| `None` | Disables optimization. |

`ShortRun` and `FastCompile` are deprecated. Remove either setting or replace
it with `OptLevel::Speed`. Both `Config::opt_level` and `Config::cranelift_opt_level`
accept the old names. Engine getters and cache keys use `Speed` for both.

On eligible x64 builds, the compiler validates the entire module, including
Memory64, and compiles every function up front. Each worker optimizes and
emits one function at a time. Calls conservatively invalidate facts about
mutable state. The Store does not promote functions at runtime.

The compiler applies full loop optimization to functions with up to 256
Wasm instructions and to all loops in modules of up to 8,192 instructions.
It also follows up to eight direct calls from each export and the start
function, visiting functions with up to 8,192 instructions. Export order
does not affect selection. Each selected function can inspect up to eight
small helpers for inlining, including one level of wrappers. The compiler
skips this optimization plan if its global-write table would exceed 8 MiB.

Modules dominated by loops may cost as much to compile as with
whole-module optimization. Large loops reached through indirect calls or
deep call chains can still run more slowly. See the
[Store benchmarks](../../docs/benchmarks.md#default-speed-for-x64-store-modules).

Enabling a cache selects whole-module optimization. An empty cache and a
warm cache produce identical images for the same configuration. Disabling
caching can change the serialized bytes. Hosts that compare image hashes
should keep cache settings consistent.

The compiler also uses whole-module optimization for profiles, custom
function ordering or outlining, cross-module inlining, non-default
validation features, fuel metering, debug information, Spectre mitigations,
custom function limits, and module features such as multiple memories,
shared memory and GC. Other architectures, the compiler CLI and the Store
ABI are unchanged.

## Supported Features by Target

- **Goose standalone (`--backend rust`)**:
  - One non-shared 32- or 64-bit memory with 64 KiB pages.
  - Direct Goose host imports (`wtime_aot_rt::goose`), numeric globals, active
    data segments, extended-const initializers, active element bounds checks
    (no table instructions or `call_indirect`), sign extension, saturating
    truncations, `memory.copy`/`memory.fill`, and 16-byte `v128` load/store/const
    + `i64x2` splat/extract/replace.
- **wtime-aot cdylib ABI 8 shared libraries (`--cdylib` across `x64`, `aarch64`, `c`, `rust`)** and **pure-Rust static Linux executables (`--backend x64` / `--backend aarch64`)**:
  - One non-shared Wasm32 memory (`max <= 65_536` pages; plus `memory64`,
    `multi-memory` up to 64 extra memories, `table64`, `function-references`
    `call_ref`/`return_call_ref`/`ref.as_non_null`/`br_on_null`/
    `br_on_non_null`/explicit table initializers, `wide-arithmetic`
    `0xfc13..=0xfc16`, `exception_handling` `try_table`/`throw`/`throw_ref`/
    `exnref`, `tail_call` `return_call`/`return_call_indirect`/
    `return_call_ref`, all 236 fixed-width 128-bit Wasm SIMD opcodes, and all
    20 `relaxed_simd` opcodes on both `--backend x64` and `--backend aarch64`),
    static and dynamic `funcref`/`(ref $t)`/`externref`/`exnref` tables,
    `br_table`, multi-value blocks/functions, cdylib host function imports
    (including byte-exact embedded NUL names), exported globals (including
    `externref`), and all 18 wtime-aot cdylib ABI 8 C exports with identical MXCSR
    (`0x1f80`) isolation, `in_call` reentry/drop guards, and null-handle
    defensive behavior. Standalone `--backend x64` and `--backend aarch64`
    `ET_EXEC` binaries also support direct-syscall WASI Preview 1, Goose
    stdout/Ryū shortest round-trip float formatting (`goose::*`),
    `env::bench_input*`, and `8 GiB + 64 KiB` guard-page `memory32` bounds
    checks (zero signal handlers in `--cdylib`).
  The standalone x64 Goose host also supports atomic file replacement,
  directory creation and sorted listing through `--allow-files`, plus
  `getcwd` with a file grant and the `frexp` / `ldexp` math imports.

The CLI builds with the selected backend. For `--backend x64`, an admission
rejection exits with code `4`. I/O failures, timeouts, and internal errors exit
with code `1`.

## Not covered (standalone / single-module `--cdylib` / C / Rust backends)

- **Fuel, epoch interruption, & in-process cancellation**: supported for
  multi-module `StoreCdylib` builds via `wtime-aot-host` (`consume_fuel`,
  `fuel_async_yield_interval`, `epoch_interruption`, `InterruptHandle`);
  standalone `ET_EXEC` and single-module `--cdylib` artifacts run unmetered
  (use `wtime-aot-host`, the safe-Rust core interpreter `wtime-runtime`, or OS
  cgroups + `--time-limit`).
- **WasmGC, threads/atomics, `stack-switching` continuations, & custom page sizes**:
  all supported for multi-module `StoreCdylib` builds via `wtime-aot-host` on
  both `--backend x64` and `--backend aarch64` (including ~31 ns/hop 1-hop
  peer-to-peer `switch` and ~68 ns `resume`/`suspend` round-trips, contiguous
  `FiberStackSlab` pooling, host-captured `call_resumable`, Linux CoW `memfd`
  leaf-prefix `StoreSnapshot` sharing, and direct `call_async` /
  `func_wrap_async` / fuel-yield bridging through active continuations), and
  remain unsupported only in standalone `ET_EXEC`, single-module `--cdylib`,
  `--backend c`, and `--backend rust`.

## Uploaded modules & Threat Model

`wtime-aot build module.wasm --cache DIR` validates the input, generates the
artifact, and caches it under a SHA-256 key binding all compiler, runtime,
toolchain, target-CPU, and active Cargo-config inputs (with owner-private `0700`
directories and immutable SHA-256 sidecars).

Per-backend input and build bounds:
- **Max input `.wasm` size**: `64 MiB` for `--backend x64` and
  `--backend aarch64`; `256 MiB` for `--backend c` and `--backend rust` (inputs
  must be regular files, opened non-blockingly on Unix to reject FIFOs/devices
  immediately, and read directly in deadline-checked 1 MiB chunks under the
  hard byte cap).
- **Build timeout**: `--time-limit SECONDS` (default `3600`) bounds regular-file
  reads, validation, codegen, and child compiler/linker processes (run builds on
  untrusted inputs inside an OS memory cgroup as well).
- **Source & compiler bounds**: `--backend rust`/`c` cap generated source at
  `1 GiB` (cooperatively enforced across parallel C workers), nesting at `512`,
  instructions at `100M`, and locals at `1M`. `--backend x64` enforces tighter
  per-function IR, liveness (`16 MiB` per function / `256 MiB` concurrent), and
  emitted `.text`/`.rodata` caps (see [x64-abi.md](../../docs/wtime-aot/x64-abi.md)).
- **Goose runtime sandbox (`wtime-aot-rt`)**: `--allow-files DIR`,
  `--allow-env NAME`, `--time-limit SECONDS` (bounds stalled stdin as well as
  guest execution), `--memory-limit-pages N`, `--output-limit BYTES` (default
  `256 MiB`), and `--stack-limit-mib N`.
- **Toolchain trust boundary**:
  - `--backend rust` runs `cargo --offline` with a sanitized environment
    (`PATH`, `HOME`, `RUSTUP_HOME`, `CARGO_HOME`) and snapshots `wtime-aot-rt`
    into a private per-build workspace; `--toolchain` defaults to `1.99.0`
    (matching `rust-toolchain.toml`). Both `f32.div` and `f64.div` shield zero
    divisors via `wtime_aot_rt::f32_div`/`f64_div` so Rust 1.99.0/LLVM cannot
    mis-fold `0.0 / (cmp as f64)` from `NaN` to `0.0`.
  - `--backend c` runs the operator's host C compiler (`clang`/`gcc`) and linker
    with a sanitized environment and verifies compiler/linker/header identity
    before publishing to `c-obj/`; host C compiler soundness is part of the
    build trust boundary.
  - `--backend x64` invokes no external compilers or linkers at all, includes an
    independent IR and register-allocation verifier (`WTIME_AOT_VERIFY=1` for
    release `build --cache`; enabled by default in single-shot CLI and debug
    builds), and fails closed (`TRAP_UNSUPPORTED_ISA = 22`) on CPUs missing
    SSE4.1/POPCNT (or ABM/BMI1 for `x64-v3`) or on threads with active Linux
    CET hardware shadow stacks (`rdsspq != 0`).
  - `--backend aarch64` likewise invokes no external compilers or linkers and
    emits Linux AArch64 ELF64 wtime-aot cdylib ABI 8 `.so` libraries and static `ET_EXEC`
    executables directly in pure safe Rust.
