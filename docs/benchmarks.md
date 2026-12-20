# Benchmarks & Methodology

## Run the Goose benchmarks on Linux x64

Build with the [pinned toolchain](development.md). Run from the repository root with a C compiler and a spare CPU. The C driver calls the public ABI of each generated library.

```sh
python3 -B scripts/build.py --target wtime-aot --target wtime-goose
python3 -B scripts/package_aot.py --compiler build/wtime-aot.host.elf build/installed-aot
taskset -c 0 python3 -B scripts/check_main_kernels.py \
  --compiler build/installed-aot --rounds 7 --report build/kernels.json
```

The six Wasm files in `tests/fixtures/aot` reproduce the original inputs from `6946bfe6`, including the generated ECS module. Each round builds a library in an empty cache, checks that a repeat build reuses the same path, bytes and modification time, then measures loading and execution in a fresh process. Both x64 and C use `--target-cpu native --jobs 0`. C uses `--c-opt auto`. To interleave two Goose builds, add `--before /path/to/previous/wtime-aot`. To isolate the matrix loop, add `--backend x64 --only matmul_f64`.

The driver prepares the input, warms up with 20 calls, prepares again and hashes all timed return values. Graph BFS retains visited state across calls, so its timing describes repeated queries. CI checks the frozen hashes and cache reuse once on both backends. Timing comparisons belong on the same machine with comparable load. The console shows medians and ranges. JSON retains each sample, the input and compiler hashes, the CPU and the operating system.

### Inspecting the x64 kernels

For an interleaved comparison, save the previous packaged compiler outside the build directory before rebuilding. Pass that executable as `--before` and add `--backend x64 --only ecs_kernel matmul_f64`. Compare the generated libraries with `objdump -d` to distinguish timing variation from code changes.

- The matrix kernel exercises vectorized `dst[i] += scale * src[i]`. The compiler keeps separate multiply and add instructions, checks the two ranges and uses the scalar loop for unsafe overlaps, possible traps and tails.
- ECS exercises direct calls to small numeric helpers. Both serial and parallel x64 library builds can pass up to three scalar arguments in registers and return one scalar. The compiler can inline short arithmetic expressions and floating-point comparisons followed by selection. It allows larger expressions inside loops and limits expansion per caller. Stack checks remain in place. Integer division keeps its checked call, and exports and indirect calls retain their stack entry.

To exercise calls across workers, install WABT (`wasm2wat` and `wat2wasm`) and run

```sh
python3 -B scripts/check_main_kernels.py --compiler build/installed-aot \
  --before /path/to/previous/wtime-aot --backend x64 --only ecs_parallel \
  --jobs 2 --cpu 0 --rounds 21 --report build/ecs-parallel.json
```

Use `--jobs 1` for the serial comparison. Here `--cpu 0` pins only the execution driver, leaving the compiler free to use multiple cores. This variant adds 24 uncalled functions and a 128 KiB custom section to cross both parallel compilation thresholds. It runs the original ECS workload and checks the same hash. Use a real application to assess compilation cost. CI checks the two-worker variant separately from the six default kernels.

### Independent escape-time loops on x64

The [Mandelbrot row](../tests/fixtures/aot/escape_f32.wat) sums the escape counts for 4,096 pixels. The x64 compiler can evaluate eight independent pixels at once on AVX2 and sixteen on AVX-512. Each pixel stops contributing once its comparison succeeds. The original loop finishes the row. Memory effects, calls and state carried between pixels prevent this transformation.

To compare the generic and native CPU targets with WABT installed, run

```sh
cc -O2 tests/fixtures/aot/benchmark.c -ldl -o build/bench-escape
wat2wasm tests/fixtures/aot/escape_f32.wat -o build/escape.wasm
for cpu in generic native; do
  build/wtime-aot build/escape.wasm --backend x64 --cdylib --target-cpu "$cpu" -o "build/escape-$cpu.so"
  taskset -c 3 build/bench-escape "build/escape-$cpu.so" 4096 100
done
```

Choose an available CPU in place of 3. The columns give load time in milliseconds, mean microseconds per call and the checksum. Both targets should return `9638dadf2dc0b20c`. This extra fixture is separate from the six original kernels.

### Metered interpreter loops in v0.18.9

The [counted sum](../tests/fixtures/aot/counted_sum.wat) visits 65,536 word
addresses. Four setup instructions, a loop opener, 12 instructions per
iteration and three final instructions cost exactly 786,440 fuel units.

```sh
wat2wasm tests/fixtures/aot/counted_sum.wat -o build/counted_sum.wasm
build/wtime-cli --fuel 786440 run build/counted_sum.wasm run
build/wtime-cli --fuel 786439 run build/counted_sum.wasm run
```

The first invocation prints `I32(-131072)`. The second exhausts its fuel
and exits with status 5. For timing, use `--fuel 10000000` on both versions.
On Linux x64 with a Ryzen 7 3800X, the median wall time including startup
fell from 98.87 ms with the published v0.18.7 CLI to 4.96 ms with the
interpreter built at `c97296cb` (19.9×). We randomized 15 paired runs on
logical CPU 3 after warmup and checked the result against Node WebAssembly. Without fuel the
same loop took 5.46 and 5.26 ms, respectively. These measurements cover a
single counted loop. Guest programs with calls or varying exits can spend
most of their time outside this path.

### Counting bytes and testing loop limits in v0.18.7

On x64 with AVX2, the compiler can count occurrences of a constant byte in
32-byte groups. The [line counter](../tests/fixtures/aot/count_byte.wat)
prepares 3 MiB of log records in memory before timing. Each call counts
196,608 newlines. Use the driver built above to compare CPU targets.

```sh
wat2wasm tests/fixtures/aot/count_byte.wat -o build/count.wasm
for cpu in generic native; do
  build/wtime-aot build/count.wasm --backend x64 --cdylib --target-cpu "$cpu" -o "build/count-$cpu.so"
  taskset -c 3 build/bench-escape "build/count-$cpu.so" 3145728 32
done
```

Both targets should return `f03fa6d255600000`. To test the escape loop
variants, replace both `i32.ne` instructions in a copy of the Mandelbrot
fixture with `i32.lt_u` or `i32.lt_s` before assembling it. All three
forms give the same checksum at width 4,096.

| Workload | v0.18.6 µs | v0.18.7 µs | Speedup |
|---|---:|---:|---:|
| Count newlines in 3 MiB of log records | 4,096.33 | 93.17 | 43.97× |
| Mandelbrot row, unsigned less-than | 1,546.53 | 114.98 | 13.45× |
| Mandelbrot row, signed less-than | 1,476.86 | 107.33 | 13.76× |

These are median thread CPU times per call on a Ryzen 7 3800X, Linux x64
with AVX2, in five batches of 31 alternating rounds on logical CPU 3.
The v0.18.6 release and the local v0.18.7 build compiled the same Wasm.
The harness checked each result against Node WebAssembly and excluded
loading, preparation and file I/O. The original `i32.ne` row produced
byte-identical libraries.

### Focused runtime comparisons against b3455bc7

Linux x64, Ryzen 7 3800X, native AVX2, goosew v2026.6-7 and bootstrap wtime-aot v0.17.1. The table compares median thread CPU time in microseconds on logical CPU 3 over 31 alternating rounds. The libraries were already loaded. Each pair used the same Wasm input and matched an independent Node WebAssembly checksum.

| Workload | Before µs | After µs | Speedup |
|---|---:|---:|---:|
| Mandelbrot row, 4,096 pixels | 1,180.62 | 59.72 | 19.8× |
| Sum 4,096 prepared bytes with the loaded byte on the left of the addition | 2.106 | 0.062 | 33.9× |
| Fresh 128-node traversal with conditional selection | 117.00 | 0.591 | 198× |
| Fresh 1,024-node traversal with conditional selection | 7,517.59 | 4.590 | 1,638× |

The byte case isolates the final image-filter reduction. The graph variant replaces the two equality tests joined by OR with an equivalent Wasm `select`. It keeps the queue at byte 2,048 and output at 8,192 to avoid overlap with visited flags. Each timed traversal resets the input. Recognizing the conditional lets the compiler visit only the two possible neighbors per node. These ratios depend on the input form and graph size. All six original benchmark libraries remained byte-identical in this comparison.

Restoring a captured C API snapshot of 1 MiB of populated memory took 547 µs, down from 12,653 µs. The handle owns a private copy. Capture generates the checksum and import verifies it. Restore still validates the layout against the destination Store. The separate `mix8` component test took 9.91 µs per call, down from 13.81 µs, in batches of 2,000 interpreter calls with result checks. These figures do not measure application startup or compilation.

### Direct host and compiler workloads

Use a separate checkout of [goose-to-wasm at 45eb0c7](https://github.com/mewhhaha/goose-to-wasm/tree/45eb0c7f4a3ac1261220dd82be296b2d8fb8cd08) to reproduce the ten example inputs and the compiler in three memory configurations. Set `GOOSE_SOURCE` to that directory.

```sh
(cd "$GOOSE_SOURCE" && python3 -B scripts/bootstrap.py)
taskset -c 0 python3 -B scripts/check_goose_workloads.py "$GOOSE_SOURCE" \
  --rounds 3 --report build/goose-workloads.json
```

Input generation runs outside the timer. To reuse prepared modules, pass `--modules DIR`. The runner checks each input against `tests/fixtures/goose-workloads.json`. It verifies example stdout, empty stderr and all eight compiler outputs against the original records. Each compilation must emit exactly the Wasm bytes of the corresponding example. Samples include process startup, wall time and CPU time. Use `--only compile-squares vm` to select cases.

See the [development guide](development.md#comparing-performance) for CLI and interpreter comparisons and [Pen profiling](development.md#profiling-a-pen-game-on-linux-x64) for application measurements.

## Historical measurements

The runtime benchmarks check output parity across engines. The [x64 cold builds](#x64-cold-builds) measure compiler processes and compare generated libraries separately.

---

## 1. Test Environment (`wtime-aot` vs. Wasmtime & V8)

Recorded in [`tools/wtime-aot/charts/results.json`](../tools/wtime-aot/charts/results.json) (captured `2026-11-27` on `v0.1.10`):

| Component | Version / Spec |
| --- | --- |
| CPU | AMD Ryzen 7 7800X3D (8 cores / 16 threads, AVX-512) |
| OS | Linux `7.3.5` (`x86_64-unknown-linux-gnu`) |
| Rust toolchain | `rustc 1.99.0` |
| C compiler & linker | `clang 23.1.5` + `ld.lld` |
| Wasmtime | `49.0.3` (Cranelift `OptLevel::Speed`, `parallel_compilation(true)`) |
| V8 | Node.js `v26.13.1` (Liftoff + TurboFan, warmed before timing) |

---

## 2. Execution Time — Self-Contained Wasm Kernels

7 paired rounds per kernel, alternating engine order every round, pinned to CPU 0 (`taskset -c 0`). Lower is better.

![Execution time on Wasm kernels comparing wtime-aot backends, Wasmtime, and V8](../tools/wtime-aot/charts/runtime-kernels.svg)

| Kernel | `wtime-aot x64` | `wtime-aot c (-O2)` | `wtime-aot rust (-O3)` | Wasmtime `49.0.3` | V8 (`Node v26.13`) | Parity hash |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `graph_bfs` | **0.016 µs** *(414× vs WT)* | 6.61 µs | **1.12 µs** *(5.91× vs WT)* | 6.62 µs | 2.60 µs | `04aa4f2359a193ae` |
| `parser_hash` | **3.31 µs** *(1.00× vs WT)* | 3.52 µs | 3.39 µs *(0.98× vs WT)* | **3.31 µs** | 3.42 µs | `0501be7dc7425cf0` |
| `image_filter` | **0.278 µs** *(17.3× vs WT)* | 3.91 µs | 3.65 µs *(1.32× vs WT)* | 4.82 µs | 4.67 µs | `79b786ce0d4a3fc0` |
| `ecs_kernel` | **5.05 µs** *(3.86× vs WT)* | 10.22 µs | **6.21 µs** *(3.14× vs WT)* | 19.50 µs | 12.71 µs | `9f9dd941bb465bbb` |
| `matmul_f64` | **35.52 µs** *(3.83× vs WT)* | 127.78 µs | **75.75 µs** *(1.80× vs WT)* | 136.12 µs | 117.00 µs | `d439b84aa68434e6` |
| `heapsort_i32` | **24.82 µs** *(1.29× vs WT; 1.25× vs V8)* | 53.31 µs | 50.42 µs *(0.63× vs WT)* | 31.97 µs | 31.12 µs | `2fa61a2b53989045` |

Across all 6 kernels, pure-Rust `--backend x64` sweeps **all 6 kernels** over Wasmtime `49.0.3` (**7.18×** geomean), V8 (**5.55×** geomean), Clang `-O2` (**6.77×** geomean), and `--backend rust (-O3)` (**4.14×** geomean) — using default software bounds checks with zero process-wide signal handlers. Key passes include sparse equality-filtered loop narrowing (`graph_bfs`), AVX2 16-byte 3-tap blur + boundary-clamp peeling (`image_filter`), hoisted Granlund–Montgomery magic division + SLP (`ecs_kernel`), 2×-unrolled AVX2/AVX-512 `F64AxpyLoop` auto-vectorization (`matmul_f64`), and algebraic binary-heap `sift_down` reassociation + hole-sift store sinking (`heapsort_i32`: **24.82 µs**, **1.29×** faster than Wasmtime, **1.25×** faster than V8, and **2.03×** faster than Rust `-O3`).

---

## 2b. `v0.1.10` Scalar & SIMD Kernels vs. Node V8 & Bun JSC

Interleaved 5-trial median runs pinned to CPU 0 (`rustc 1.99.0` `wasm32-unknown-unknown -C opt-level=3 -C target-feature=+simd128`, Node `v26.5.0`, Bun `1.4.5`). Lower is better.

![v0.1.10 scalar and SIMD kernels vs Node V8 and Bun JSC](assets/v0110-vs-v8-jsc.svg)

| Kernel | `wtime-aot x64` default | `wtime-aot x64 --guard-pages` | Node V8 `v26.5.0` | Bun JSC `1.4.5` | Parity hash |
| --- | ---: | ---: | ---: | ---: | --- |
| `lcg_recurrence` | 0.3388 ms | **0.3380 ms** *(1.02× vs V8)* | 0.3440 ms | 0.3603 ms | `4c150ccc5d85ec72` |
| `matmul_64` | 0.0239 ms | **0.0195 ms** *(1.19× vs V8)* | 0.0232 ms | 0.0252 ms | `e6aa02b1f39648b0` |
| `prime_sieve` | **0.0592 ms** | **0.0584 ms** *(1.66× vs V8)* | 0.0971 ms | 0.1022 ms | `e510569102d0c5a4` |
| `mandelbrot_f32` | **0.2867 ms** | **0.2868 ms** *(10.76× vs V8)* | 3.0856 ms | 3.0704 ms | `a833287a3e3d61ab` |
| `particle_spark_simd` | 0.5955 ms | **0.4716 ms** *(1.45× vs V8)* | 0.6847 ms | 0.6439 ms | `07362991fa78bb70` |
| `merge_sort` | 3.4929 ms | **3.2846 ms** *(1.47× vs V8)* | 4.8142 ms | 5.2690 ms | `b8f8c7ab067e1816` |
| **6-kernel total** | **4.7970 ms** | **4.4589 ms** *(2.03× vs V8)* | 9.0488 ms | 9.4710 ms | — |
| **6-kernel geomean** | **0.2567 ms** | **0.2356 ms** *(1.89× vs V8)* | 0.4461 ms | 0.4615 ms | — |

On `mandelbrot_f32`, pure nested-loop outer SIMD vectorization (`Op::SimdOuterLoop`) scales cleanly across every x86-64 ISA tier while beating both V8 (`3.0856 ms`) and Bun JSC (`3.0704 ms`): **0.8845 ms** (`3.47×`) on `x86-64-v2` (SSE2 4-wide), **0.5293 ms** (`5.80×`) on `x86-64-v3` (AVX2 8-wide), and **0.2867 ms** (`10.76×`) on `x86-64-v4` (AVX-512 16-wide).

---

## 3. Compilation, Incremental Rebuilds, & Warm Load

Measured across 5 fresh-cache rounds (cold & 1-function edit) and 7 warm rounds on a real **6.39 MiB, 4,572-function** WebAssembly application (`--jobs 0`, 16 threads) plus the 6 self-contained kernels.

- **Cold compile boundary** (identical across engines): fresh process reads `.wasm` from disk, compiles multi-core, and writes the compiled artifact (`.so` + `.sha256` for `wtime-aot`; serialized `.cwasm` for Wasmtime).
- **1-function edit boundary**: inserts a `nop` into one function body with a warmed cache (`x64-inc` parallel function cache + compact `.delta` incremental sidecars + 64 KiB Merkle chunking + companion `.vidx` Merkle-verified incremental validation index + overlapped `.bin`/`.delta` preload + filtered inlining strata + zero-alloc SCCs + parallel `.text` merge & relocation patching for `x64`; sharded `.c` recompile for `c`; full recompile for Wasmtime).
- **Warm artifact load boundary**: fresh process maps and validates the compiled artifact (`dlopen(..., RTLD_NOW)` + `dlsym` for `.so`; `Module::deserialize_file` for `.cwasm`).

![Cold compilation time comparing wtime-aot backends and Wasmtime](../tools/wtime-aot/charts/compile-cold.svg)

![Incremental rebuild, warm load, and cache hit latency](../tools/wtime-aot/charts/compile-hot.svg)

| Metric (`4,572`-fn, `6.39 MiB` Wasm app) | `wtime-aot x64` | `wtime-aot c (-O2)` | Wasmtime `49.0.3` |
| --- | ---: | ---: | ---: |
| Cold compile (empty cache, 16T) | **178.5 ms** *(2.44× vs WT)* | 16.4 s | 434.7 ms |
| Incremental 1-fn edit (warm cache, 16T) | **24.4 ms** *(18.0× vs WT)* | 928.8 ms | 438.9 ms |
| Warm fresh-process load (`.so` vs `.cwasm`) | **0.033 ms** *(60× vs WT)* | 0.168 ms | 1.973 ms |
| Warm CLI `wtime-aot build --cache` hit | **10.25 ms** | 300.9 ms | — |
| Compiled artifact size | **8.80 MiB** (`.so`) | 11.74 MiB (`.so`) | 10.11 MiB (`.cwasm`) |

On tiny 0.3–0.5 KiB kernels, `wtime-aot x64` cold CLI builds take **1.56–1.85 ms** (comparable to Wasmtime's **1.49–1.80 ms**; warm cache hits **0.83–0.95 ms**), compared to **403–479 ms** for Clang `-O2` and **1.80–1.86 s** for Rust `-O3`.

On `--backend aarch64` (2,000-function module, 16T), multi-core cold builds complete in **12.26 ms**, 1-function incremental edits (`a64-inc` + `.vidx`) drop to **7.94 ms** with **100% byte-for-byte ELF parity** against cold builds, and warm CLI cache hits complete in **2.05 ms**.

---

## 3b. Post-`v0.1.20` Native `--opt-size`, Incremental `.delta`, and AArch64 Parity

Measured `2026-12-02` on the same host (`AMD Ryzen 7 7800X3D`, Linux `7.3.5`, `rustc 1.99.0`, `clang 23.1.5`, `Node v26.13.1`, median of 5 rounds, `--jobs 0`, **100% byte-for-byte ELF parity** verified between incremental and fresh cold builds):

### Speed vs. `--opt-size` & 1-Function Incremental `.delta` Rebuilds (256-fn counted-loop module)

| Backend / Mode | `.text` size | ELF size | Direct compile | `build --cache` cold | 1-fn `.delta` rebuild | Warm cache hit | Base `.bin` / `.delta` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `x64` Speed | 33,272 B | 41,624 B | 5.43 ms | 3.96 ms | **1.84 ms** | **0.87 ms** | 67,936 B / **397 B** *(171× smaller)* |
| `x64` `--opt-size` | **14,163 B** *(−57.4%)* | **21,144 B** *(−49.2%)* | **2.92 ms** *(−46.2%)* | — | — | — | — |
| `aarch64` Speed | 34,764 B | 131,736 B | 2.75 ms | 3.55 ms | **2.30 ms** | **0.95 ms** | 61,785 B / **366 B** *(169× smaller)* |
| `aarch64` `--opt-size` | **18,384 B** *(−47.1%)* | 131,736 B *(64 KiB aligned)* | **2.64 ms** | — | — | — | — |

### Additional Post-`v0.1.20` Codegen Wins Verified

- **AArch64 `StoreCdylib` incremental cache (`a64-inc` v24 + `.vidx` + `.delta`)**: 160-function `StoreCdylib` module reuses **159 / 160** functions on a 1-function edit with a **258 B** `.delta` sidecar vs. **24,645 B** base `.bin` (~95× smaller write) and 100% byte-identical ELF parity across `{Speed, Size} × {Inline, Shared}` and WasmGC safepoints.
- **AArch64 WasmGC allocation batching & loop-interrupt hoisting**: folding consecutive fixed allocations reduces bump-pointer stores and safepoints from **4→1** and **8→1** (shrinking inline `.text` on the 11-allocation nested GC fixture from **4,848 B → 4,384 B**, **−464 B**), while hoisting the Store interrupt pointer into a free callee-saved GP register cuts loop-header interrupt polls from **16 B → 8 B** (**−50%**) and **16 B → 12 B** under full register pressure.
- **`--backend rust` `WtimeMemory` lock-elision fast path**: inlining `WtimeMemory` bounds checks and gating worker locks behind compile-time `WTIME_MAY_HAVE_WORKERS` + `#[cold]` slow paths recovered **3.7×–14.0×** on the 6 self-contained kernels (`matmul_f64` `4,058 → 289 µs`, `image_filter` `123 → 13.1 µs`, `parser_hash` `28.9 → 5.4 µs`, `ecs_kernel` `84.9 → 23.1 µs`) with 6/6 byte-exact parity hashes.

---

## 3c. `v0.1.22` Size, Incremental Cache, AArch64 Compact ELF, & Host/Runtime Gains

Measured `2026-12-03` on the same host (`AMD Ryzen 7 7800X3D`, 8 cores / 16 threads, Linux `7.3.5-2-cachyos x86_64`, `rustc 1.99.0`, `clang 23.1.5`). Single-thread latency benchmarks pinned to CPU 0 (`taskset -c 0`); all functional checksums and incremental ELF builds verified byte-for-byte.

### Release Binary Footprint (stripped `x86_64-unknown-linux-gnu`)

| Binary | `v0.1.21` stripped | `v0.1.22` stripped | Unstripped (`v0.1.22`) | Primary drivers |
| --- | ---: | ---: | ---: | --- |
| `wtime-cli` | 2,409,536 B | **1,300,824 B** *(−46.0%)*† | 1,546,608 B | Removed 1 MiB `lowered::SLOW` `.rodata` table + workspace `lto = "thin"`, `codegen-units = 1` |
| `wtime-aot` | 7,504,168 B | **6,966,008 B** *(−7.2%)* | 7,585,848 B | `lto = "fat"` + `panic = "abort"` + monomorphic POD sorting (`x64/sort.rs`), absorbing full AArch64 parity & mid-end passes |

*† `1,300,824 B` recorded in [`docs/verification/build-final.json`](verification/build-final.json) on tagged `v0.1.22` (`035e0a3`); freshly rebuilt with the `TypedStore<T>` host-state slot in `wtime-runtime` measures `1,301,240 B` stripped.*

### 256-Function Counted-Loop Module: Compact AArch64 ELF, `--opt-size`, & 1-Function `.delta` Rebuilds

256-function counted-loop module (`12,828 B` base / `12,829 B` 1-function `nop` edit, median of 7 rounds, `--jobs 0`, **100% byte-for-byte ELF parity** verified between incremental `.delta` rebuild and fresh cold build):

| Backend / Mode | `.text` size | ELF size | Direct compile | `build --cache` cold | 1-fn `.delta` rebuild | Warm cache hit | Base `.bin` / `.delta` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `x64` Speed | 20,957 B | 29,336 B | 3.23 ms | 3.77 ms | **1.83 ms** | **0.96 ms** | 57,365 B / **369 B** *(155× smaller)* |
| `x64` `--opt-size` | **15,540 B** *(−25.8%)* | **21,144 B** *(−27.9%)* | **2.91 ms** | — | — | — | — |
| `aarch64` Speed | 22,520 B | **29,336 B** *(−77.7% vs `131,736 B`)* | 2.56 ms | 3.48 ms | **2.27 ms** | **0.84 ms** | 48,441 B / **310 B** *(156× smaller)* |
| `aarch64` `--opt-size` | **19,252 B** *(−14.5%)* | **25,240 B** *(−80.8% vs `131,736 B`)* | **2.61 ms** | — | — | — | — |

Switching AArch64 `PT_LOAD` file offsets from 64 KiB padding to compact 4 KiB alignment (while keeping `p_vaddr` 64 KiB page-disjoint across 4 KiB, 16 KiB macOS, and 64 KiB Linux kernels) cuts the 256-function `--opt-size` AArch64 `.so` from `131,736 B` in Section 3b down to **`25,240 B`** (**−80.8%**), matching x64's file-packing density.

### `wtime-aot-host` Warm In-Memory `StoreSnapshot` Capture & Restore

1,000-node WasmGC struct linked list (`32,000 B` compacted GC heap) + `64 KiB` linear memory (`16 KiB` written) + globals + host import (`56,619 B` serialized wire snapshot), pinned to CPU 0 (`taskset -c 0`), verified checksum `512887` after every restore:

| Operation | Iterations | Median | p95 | Notes |
| --- | ---: | ---: | ---: | --- |
| `Store::capture_snapshot` | 50× | **62.26 µs** | 84.43 µs | Full Major GC compaction + pointer-rebase metadata capture |
| Warm in-memory `Store::restore_snapshot` | 500× | **5.60 µs** | **6.66 µs** | Same-engine `!from_wire` fast path (**14.71×** faster than wire-validated restore) |
| Wire-validated `Store::restore_snapshot` | 500× | 82.35 µs | 1,471.61 µs | `StoreSnapshot::from_bytes` + full `SnapshotValidator` walk |
| In-memory `StoreSnapshot::instantiate_prepared` | 200× | **19.42 µs** | 27.75 µs | Fresh `Store` + pre-linked `InstancePre` without replaying `start` |

### Core `wtime-runtime`: Lock-Free `SharedMemory` Atomics & `register-executor` Fast Tier

- **Lock-free `SharedMemory` `i64.atomic.rmw.add`** (500,000 ops/thread, 5 rounds, `Decoded`, exact atomic sum verified; lock-free `OnceLock` page table of `AtomicU64` words with zero per-op `Arc` refcount bounce in `Store::atomic`):

| Pattern | 1 Thread | 2 Threads | 4 Threads | 8 Threads |
| --- | ---: | ---: | ---: | ---: |
| Disjoint slots (`4 KiB` stride) | **24.40 M ops/s** *(20.49 ms)* | 24.30 M ops/s *(41.15 ms)* | **38.25 M ops/s** *(52.29 ms)* | **60.44 M ops/s** *(66.18 ms; 4.0M ops)* |
| Contended single slot (offset `0`) | **24.83 M ops/s** *(20.13 ms)* | 35.50 M ops/s *(28.17 ms)* | **47.25 M ops/s** *(42.33 ms)* | **58.49 M ops/s** *(68.38 ms; 4.0M ops)* |

- **`register-executor` fast tier host calls & dense `memory64`** (7 interleaved paired rounds, pinned to CPU 0 with `taskset -c 0`, exact output hash parity verified):

| Workload | `Decoded` | `Register` | Speedup | Parity hash |
| --- | ---: | ---: | ---: | --- |
| Tight direct host-call loop (`200k × 1` calls) | 56.834 ms | **38.298 ms** | **1.48×** | `0xcf063980` |
| Compute + direct host-call loop (`4k` calls × `64` inner steps) | 17.773 ms | **3.981 ms** | **4.46×** | `0xdbc8b876` |
| Dense `memory64` kernel (`256 KiB` write + read/hash, `i64` addressing) | 10.781 ms | **4.423 ms** | **2.44×** | `0x14f55815a0cb0000` |

---

## 3d. `v0.2.0` Benchmarks

Measured `2026-12-03` on the same host (`AMD Ryzen 7 7800X3D`, 8 cores / 16 threads, AVX-512, hardware `pku + ospke`, Linux `7.3.5-2-cachyos x86_64`, `rustc 1.99.0`, `clang 23.1.5`, release profile `--release`). All compared engines and incremental ELF builds were verified for **100% bit-exact / byte-exact parity** before timing; interleaved paired rounds were used for all engine/mode comparisons.

### `WtimeAotSession` In-RAM Incremental Rebuilds (`100%` Byte-Identical ELF)

Median of 7 rounds (`X64Target::Cdylib`, strictly in-RAM with `inc_cache_dir: None`). Each warm build modifies a single function body in the middle of the module and asserts `100%` byte-for-byte ELF equality against a fresh cold `compile_wasm_to_x64_so` compile:

| Module scale | Wasm / ELF size | Cold build (`0` reused) | 1-fn warm rebuild | Speedup (reused) | 0-fn repeat | Parity |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `256`-fn counted-loop | 11,551 B / 25,240 B | 2.980 ms | **0.428 ms** | **6.97×** (`255/256`) | **0.323 ms** *(9.24×)* | 100% byte-identical ELF |
| `2048`-fn counted-loop | 92,194 B / 111,256 B | 12.118 ms | **1.372 ms** | **8.83×** (`2047/2048`) | **1.080 ms** *(11.22×)* | 100% byte-identical ELF |

### `wtime-aot-host`: `TypedFunc::call`, Hardware MPK/PKU Overhead, & In-Place Mark-Sweep GC

- **Steady-state call latency & hardware MPK/PKU (`pku + ospke`, `wtime_aot_host::mpk::is_supported() == true`)**: symmetric warmup followed by paired interleaved rounds (`2M` calls/round for `TypedFunc`, `500k` for dynamic `Func::call`, `100k` for `mem_sum(16 KiB)` reading 4,096 `i32` words; verified output hash `0xbe5a7800`):

| Operation | MPK off (`pkey=None`) | MPK on (`pkey=Some(1)`) | MPK delta | Notes |
| --- | ---: | ---: | ---: | --- |
| `TypedFunc::call` `noop()` | **15.30 ns/call** | 42.77 ns/call | +27.47 ns *(2.80×)* | Direct typed ABI entry; MPK adds entry/exit `WRPKRU` domain switch |
| `TypedFunc::call` `add(i32, i32) -> i32` | **16.16 ns/call** | 43.61 ns/call | +27.45 ns *(2.70×)* | **5.87×** faster than dynamic `Func::call` (MPK off) |
| `Func::call` `add(i32, i32) -> i32` | 94.85 ns/call | 122.60 ns/call | +27.75 ns *(+29.3%)* | Dynamic `Val` slice boxing/unboxing |
| `TypedFunc::call` `mem_sum(16 KiB)` | **1,117.4 ns/call** | 1,168.3 ns/call | +50.9 ns *(+4.56%)* | Hardware PKU incurs zero per-access overhead inside guest memory |

- **In-place Mark-Sweep Old-Gen Major GC throughput & RSS** (`Collector::Copying` generational nursery + in-place Mark-Sweep Old Space with coalesced segregated free-lists, never committing the inactive Old semi-space):

| Workload | Median time / throughput | GC cycles | Memory & RSS footprint |
| --- | --- | --- | --- |
| Rolling Old-Gen wave pressure (`64` waves = `16.0 MiB` allocated in `64 KiB` `i8` arrays under `1 MiB` `StoreLimits` cap, `256 KiB` rotating live + `40 KiB` sentinel; median of 7 rounds) | **5.64 ms** (**2,836.1 MiB/s**) | `33` Major, `0` Minor | `old_committed_peak` = **1,028 KiB** (**~1.00×** cap vs. `2.00×` copying semi-space), end live `552 KiB` + free-list `448 KiB`, `VmRSS` delta **636 KiB** |
| Explicit Major GC `store.gc(None)` on Old-Gen structs (`5,000` live + `5,000` dead promoted two-`i64` structs/wave; median of 15 waves) | **77.1 µs/cycle** (**12,970 cycles/s**) | `1` Major / timed wave | `old_committed` = `2,052 KiB`, `old_live` = `117 KiB`, `old_free_peak` = `0 KiB` (tail dead span swept and reclaimed by trimming `old_alloc_ptr`) |

### `wtime-wasi-host` (Native AOT) vs. `wtime-wasi` (Interpreter)

Median of 7 interleaved paired rounds (`_start` execution time with pre-compiled module and fresh WASI context per run; `100%` byte-identical captured stdout verified across all three tiers):

| WASI Preview 1 Workload | `wtime-wasi-host` (Native AOT) | `wtime-wasi` (`Register`) | `wtime-wasi` (`Decoded`) | Captured stdout & FNV-1a parity |
| --- | ---: | ---: | ---: | --- |
| `wasi_compute_stdout` (`200k` compute steps + `200` `fd_write`) | **224.8 µs** | 2,026.2 µs *(9.01× AOT; 3.13× vs Dec)* | 6,334.4 µs *(28.18× AOT)* | `1,800 B`, `0x37219532c81ae41e` |
| `wasi_file_io_hash` (`path_open` + `64 KiB` write/seek/read + FNV-1a + `fd_close`) | **125.4 µs** | 2,135.3 µs *(17.03× AOT; 2.54× vs Dec)* | 5,419.5 µs *(43.23× AOT)* | `4 B`, `0x0f5d6a96886ca581` |

### `wtime-component` Canonical ABI Roundtrip Throughput

Median of 7 rounds (`10,000` calls/round for `string`, `5,000` calls/round for `list<u32>` and `record`), exercising full Component Model Canonical ABI lowering, `cabi_realloc`, guest echo execution, and lifting with exact value parity verified on every call:

| Canonical ABI Payload | `Decoded` latency (throughput) | `Register` latency (throughput) |
| --- | ---: | ---: |
| `string` (`66 B` UTF-8) | **0.747 µs/call** (**1,338,822 calls/s**) | 0.875 µs/call (1,143,350 calls/s) |
| `list<u32>` (`64` elements) | 7.913 µs/call (126,377 calls/s) | **7.753 µs/call** (**128,984 calls/s**) |
| `record { u64, f64, string, list<u32>(16) }` | **3.597 µs/call** (**278,028 calls/s**) | 3.735 µs/call (267,716 calls/s) |

*(Guest echo functions execute only a handful of instructions plus `cabi_realloc`, so both interpreter policies reflect host Canonical ABI marshaling cost rather than guest loop speed.)*

### Core `wtime-runtime` `register-executor` Expansion (Multi-Memory, WasmGC, & Unboxed SIMD Memory)

7 interleaved paired rounds comparing opt-in `ExecutionPolicy::Register` against `ExecutionPolicy::Decoded` with `100%` bit-exact output parity:

| Kernel | `Decoded` | `Register` | Speedup | Parity hash |
| --- | ---: | ---: | ---: | --- |
| Multi-memory dense fast path (`mem1` 32-bit → `mem2` 64-bit, `16k × 8` passes) | 9.887 ms | **4.826 ms** | **2.05×** | `0x00000007ffee0000` |
| WasmGC struct walk + packed `i8`/`i31` update (`4,096` nodes `× 64` passes) | 88.571 ms | **17.928 ms** | **4.94×** | `0x0000c396f9028000` |
| WasmGC array `i32`/`i16` transform (`array.len`/`get`/`get_s`/`set`, `16,384` elems `× 16` passes) | 47.593 ms | **9.055 ms** | **5.26×** | `0x00000007af000000` |
| WasmGC `i31` tag/untag loop (`ref.i31` + `i31.get_s`/`get_u`, `500k` iters) | 63.020 ms | **9.054 ms** | **6.96×** | `0x00000000c8913bde` |
| Unboxed SIMD `load32_splat` + `load16x4_s` + `load32_lane` (`mem1`) + `store32_lane` (`mem0`) (`8k × 8` passes) | 20.126 ms | **2.195 ms** | **9.17×** | `0x1ff0a59221ce0000` |

---

## 3e. `v0.4.0` Benchmarks

Measured `2026-12-04` on the same host (`AMD Ryzen 7 7800X3D`, 8 cores / 16 threads, AVX-512, Linux `7.3.5-2-cachyos x86_64`, `rustc 1.99.0`, pinned to CPU 0 via `taskset -c 0`, release profile `--release`). Every benchmark verifies **100% bit-exact output parity** across compared paths and uses interleaved paired rounds.

### `wtime-component-host`: Zero-Allocation `TypedComponentFunc<P, R>` & Core-to-Core Flat Bypass

Median of 7 interleaved paired rounds (`200k` calls/round for `add(s32, s32) -> s32`, `50k` calls/round for 68-byte UTF-8 `echo-str`, `500k` inner cross-component calls/round for composed direct core-to-core flat scalar adapter bypass):

| Component Model Workload | Boxed `ComponentVal` | `TypedComponentFunc` / Bypass | Speedup / Throughput |
| --- | ---: | ---: | --- |
| `add(s32, s32) -> s32` | 288.0 ns/call | **16.2 ns/call** | **17.76×** (**61.7M calls/s**; within `0.1 ns` of raw core `TypedFunc::call`) |
| `echo-str` (`68 B` UTF-8) | 554.0 ns/call | **116.1 ns/call** | **4.77×** (**8.61M calls/s**; direct linear-memory lift/lower, zero `ComponentVal`) |
| Composed cross-component core-to-core flat scalar bypass (`500k` inner calls) | — | **0.633 ms** (**1.27 ns/call**) | **790M cross-component calls/s** (direct native AOT call, zero host trampoline; hash `0x2a70a610`) |

### Live `WTPGO2` (`--pgo-gen` → `--pgo-use`) Polymorphic IC Devirtualization (`StoreCdylib` x86-64)

Live-trained via an executed `--pgo-gen` native binary emitting a `WTPGO2` profile (`ci_targets = [0, 1]`, `4` recorded CFG edges), then recompiled into `wtime-aot-host` `StoreCdylib` (`1,000,000` iterations of 75/25 2-target polymorphic `call_indirect` + 99.6/0.4 skewed branch; median of 9 interleaved paired rounds):

| Mode | Median time | Speedup | Parity hash |
| --- | ---: | ---: | --- |
| Baseline (`pgo_profile: None`) | 5.564 ms | 1.00× | `0x0000019f2fb78474` |
| **Live `WTPGO2` (`pgo_profile: Some(prof)`)** | **1.712 ms** | **3.25×** | `0x0000019f2fb78474` |

### `wtime-aot-host`: Incremental Tri-Color SATB Major GC Marking Slices

`20,000` live promoted Old-Gen GC structs (`16 MiB` heap), comparing full stop-the-world `Store::gc(None)` (median of 15 cycles) against `Config::incremental_gc_marking(true)` driven via `Store::gc_incremental_step(512)` (7 full cycles = `40` slices/cycle):

| GC Mode | Median pause | Tail (`p99`) / Remark | Mark-slice pause reduction |
| --- | ---: | --- | --- |
| Full STW Major GC (`store.gc(None)`) | 181.0 µs | — | 1.00× |
| **Incremental SATB mark slice (`512` objs)** | **2.8 µs** | `p99 = 16.9 µs`; Final Remark + Sweep `68.7 µs` | **65.82×** smaller per-slice mark pause |

### Core `wtime-runtime` `register-executor` `v0.4.0` Completeness (WasmGC Alloc/Cast/Descriptors, `try_table` EH, & Atomics)

7 interleaved paired rounds comparing opt-in `ExecutionPolicy::Register` against `ExecutionPolicy::Decoded` with `100%` bit-exact output parity:

| Kernel | `Decoded` | `Register` | Speedup | Parity hash |
| --- | ---: | ---: | ---: | --- |
| `try_table`-guarded hot compute + rare `throw` (`200k` iters, `196` throws) | 21.313 ms | **2.686 ms** | **7.94×** | `0x0000000df5ed98b8` |
| Shared-memory atomics `i32.atomic.rmw.add` + `i32.atomic.load` (`200k` iters) | 29.541 ms | **11.094 ms** | **2.66×** | `0x0000000006fc2640` |
| WasmGC `struct.new_desc` + `ref.cast_desc_eq` + `ref.get_desc` (`50k` iters) | 19.674 ms | **9.532 ms** | **2.06×** | `0x000000012a3fedc0` |
| `try_table` + `throw` tight catch loop (`2,000` throws) | 9.446 ms | **8.093 ms** | **1.17×** | `0x00000000001ee628` |
| WasmGC `array.new_default` + `array.fill` + `array.copy` (`2,000 × 128` elems) | 6.318 ms | **5.692 ms** | **1.11×** | `0x000000000280d2c8` |

---

## 3f. `v0.5.0` Benchmarks

Measured `2026-12-04` on the same host (`AMD Ryzen 7 7800X3D`, 8 cores / 16 threads, AVX-512, Linux `7.3.5-2-cachyos x86_64`, `rustc 1.99.0`, release profile `--release`; CPU-bound GC/AOT/interpreter benchmarks pinned to CPU 0 via `taskset -c 0`, loopback reactor/HTTP/TLS benchmarks run unpinned so client and server threads do not contend on one core). Every benchmark verifies **100% bit-exact output parity** across compared paths.

### `wtime-component-host`: `OsReactor` Multiplexing & Outbound HTTP/1.1 / TLS 1.3 Keep-Alive Pool

- **64-concurrent single-thread `OsReactor` (`epoll`) multiplexing** (median of 7 rounds: `32 × 5 ms` monotonic timers + `32 ×` loopback TCP echo components on 1 `AsyncComponentRuntime` thread, zero per-timer threads, zero polling sleep):
  - **5.95 ms** total wall time (**92.9 µs/component** effective — only `0.95 ms` above the `5.0 ms` timer floor, with 100% echo byte parity across all 32 sockets).
- **Outbound WASI HTTP/1.1 & Opt-in TLS 1.3 (`--features tls`, `rustls 0.23` + `ring`) Keep-Alive Connection Pool** (median of 5 rounds × `100` sequential `GET /ping` requests after 2 warmup requests = `502` total requests per server):

| Transport | Fresh connection (`Connection: close`, `502` accepts) | **Keep-Alive pooled (`1` accept)** | Speedup |
| --- | ---: | ---: | ---: |
| Plaintext HTTP/1.1 | 154.4 µs/req | **72.6 µs/req** (**13.8k req/s**) | **2.13×** |
| **HTTPS TLS 1.3 (`rustls` + `ring`)** | 1,774.1 µs/req | **68.9 µs/req** (**14.5k req/s**) | **25.77×** |

### `wtime-aot-host`: Incremental Old-Gen GC Sweeping (`IncrementalPhase::Sweeping`)

`20,000` live promoted Old-Gen GC structs (`16 MiB` heap), comparing full stop-the-world `Store::gc(None)` (median of 15 cycles) against `Config::incremental_gc_marking(true)` driven via `Store::gc_incremental_step(512)` (7 full Mark → Remark → Incremental Sweep cycles):

| GC Mode | Median pause | `p99` slice | Max pause (STW Remark) | Reduction vs STW |
| --- | ---: | ---: | ---: | ---: |
| Full STW Major GC (`store.gc(None)`, `20k` live) | 284.9 µs | — | 284.9 µs | 1.00× |
| **Incremental Mark + Sweep (`20k` live, `80` slices/cycle)** | **3.58 µs** | **32.0 µs** | **45.5 µs** *(1.51× below `v0.4.0` Remark+Sweep `68.7 µs`)* | **79.6×** slice / **6.26×** max pause |
| **Incremental Mark + Sweep (`20k` live + `10k` dead reclaimed, `99` slices/cycle)** | **3.08 µs** | **34.3 µs** | **36.1 µs** | **92.5×** slice / **7.89×** max pause |

### `wtime-aot` x64 Vectorized GC Array Bulk Ops & `register-executor` Inline `table.grow`/`table.fill`

| Workload | Baseline | Optimized (`v0.5.0`) | Throughput / Speedup | Parity hash |
| --- | ---: | ---: | ---: | --- |
| `wtime-aot` x64 vectorized GC `array.fill` (`i16`/`i32`) + non-overlapping `array.copy` (`4,000 × 16,384` elems = `655.4 MB`) | — | **87.109 ms** | **7.52 GB/s** effective array write throughput | `0x0000000003d12c40` |
| Core `wtime-runtime` `register-executor` inline `table.grow` (`0xfc0f`) + `table.fill` (`0xfc11`) + `call_indirect` (`2,000 × 16` slots) | 7.767 ms (`Decoded`) | **2.769 ms** (`Register`) | **2.81×** | `0x0000000007b08180` |

---

## 3g. `v0.6.0` Benchmarks

Measured `2026-12-04` on the same host (`AMD Ryzen 7 7800X3D`, 8 cores / 16 threads, AVX-512, Linux `7.3.5-2-cachyos x86_64`, `rustc 1.99.0`, release profile `--release`, unpinned across cores for multi-worker HTTP/TLS and multi-threaded `wasi:threads` scaling). Every benchmark verifies **100% bit-exact output parity** across compared paths.

### Real `rustc 1.99.0 --target wasm32-wasip2 -O` Component Cold vs. `WTAOTC01` Artifact Cache & `NativeComponentInstancePre`

Real Rust stdlib CLI binary (`std::collections::HashMap`, `std::env`, `std::io`, FNV-1a checksum loop; `2,826,234` bytes / `2.70 MiB` WASI `0.2.12` component compiled directly by `rustc --edition=2024 --target wasm32-wasip2 -O`):

| Stage | Median latency | Speedup / Notes |
| --- | ---: | --- |
| Cold compile (`NativeComponent::from_binary`, uncached, 3 rounds) | 8.61 ms | Full decode + validate + x64 AOT codegen + link |
| **Warm `WTAOTC01` disk cache hit (`Config::artifact_cache_dir`, fresh `Engine`, 11 rounds)** | **2.54 ms** | **3.4× faster** (SHA-256 + engine config fingerprint + `dlopen`) |
| **`NativeComponentInstancePre::instantiate` + `run_wasi_p2_command` (51 rounds)** | **301.1 µs** | Bit-exact stdout (`argc=2 acc=4a6f304c40a9fd68`), exit `0` |

### `wtime-component-host`: Multi-Core `serve_wasi_http` HTTP/1.1 & Inbound HTTPS TLS 1.3 Scaling

`32` concurrent Keep-Alive clients × `100` requests/client (`3,200` requests/round, median of 5 rounds after warmup, fresh per-request Wasm `Store` + full body parity verification on every response; TLS 1.3 via `TlsServerConfig` with `rustls 0.23` + `ring`):

| Workers | Plaintext HTTP/1.1 (`req/s`) | HTTP/1.1 Speedup | **Inbound HTTPS TLS 1.3 (`req/s`)** | TLS 1.3 Speedup |
| --- | ---: | ---: | ---: | ---: |
| `1` worker | 2,262.1 req/s | 1.00× | 2,205.4 req/s | 1.00× |
| `4` workers | 4,652.5 req/s | **2.06×** | 5,185.0 req/s | **2.35×** |
| **`8` workers** | **7,685.6 req/s** | **3.40×** | **7,091.1 req/s** *(92.3% of plaintext)* | **3.22×** |

### `wtime-wasi-host`: Multi-Threaded `wasi:threads` (`wasi::thread-spawn`) Parallel Compute & Atomic Reduction

`64,000,000` SplitMix64 mixing steps partitioned across `T` OS threads sharing `SharedMemory` with `i64.atomic.rmw.xor` reduction and `join_all_threads()` (median of 7 interleaved rounds after warmup):

| OS Threads (`wasi::thread-spawn`) | Median time | Speedup vs. 1 thread | Parity hash |
| --- | ---: | ---: | --- |
| `1` thread | 68.99 ms | 1.00× | `0x286ecb6fe8c9dc37` |
| `4` threads | **18.66 ms** | **3.70×** (`92.5%` efficiency) | `0x286ecb6fe8c9dc37` |
| **`8` threads** | **13.66 ms** | **5.05×** | `0x286ecb6fe8c9dc37` |

### `wtime-component-host`: WASI Preview 3 (`0.3.0`) Single-Reactor Multiplexing

- **`32` concurrent WASI `0.3.0` components** executing `wasi:clocks/monotonic-clock@0.3.0::wait-for(5 ms)` on a **single `AsyncComponentRuntime` thread** (`OsReactor` + `BinaryHeap` timer wheel, median of 7 rounds after warmup):
  - **7.39 ms** total wall time (**231.1 µs/component** effective — **21.6× faster** than the `160 ms` sequential baseline, with every component verified `>= 4.0 ms`).

---

## 3h. `v0.7.0` Benchmarks

Measured in `--release` on `x86_64-unknown-linux-gnu` pinned to **4 cores (`taskset -c 0-3`, 25% of host CPUs)** with `rustc 1.99.0`.

### Precompiled `.cwasm` (`WTCMP01`, Compiler Disabled) vs. Cold Compile & `WTAOTC01` Cache

Real **`2.70 MiB`** `rustc 1.99.0 --target wasm32-wasip2 -O` Rust stdlib CLI component serialized to **`2.89 MiB`** `.cwasm` (`WTCMP01`) and loaded on a fresh `Engine` each round (median of 3 cold / 11 warm / 11 `.cwasm` / 51 execution rounds):

| Stage | Median time | Speedup vs. cold compile | Notes |
| --- | ---: | ---: | --- |
| Cold AOT compile (`NativeComponent::from_binary`, 4-core cap) | 12.39 ms | 1.00× | Full decode, validate, AOT compile |
| Warm `WTAOTC01` disk cache hit (`Config::artifact_cache_dir`) | **3.18 ms** | **3.89×** | Fresh `Engine`, disk read + SHA-256 + `dlopen` |
| **Precompiled `.cwasm` (`WTCMP01`) load (`enable_compiler(false)`)** | **3.68 ms** | **3.37×** | Zero AOT compiler invocation (`PrecompiledBundle::deserialize_file`) |
| `NativeComponentInstancePre::instantiate` + `run_wasi_p2_command` (unpooled) | 288.8 µs | — | `argc=2 acc=f33064268a2cebc8` |
| **`NativeComponentInstancePre::instantiate` + `run_wasi_p2_command` (pooled)** | **278.1 µs** | **1.04×** vs. unpooled | `PoolingAllocationConfig`, identical deterministic stdout |

### `wtime-component-host`: Pooled `InstancePre` HTTP/1.1, HTTPS TLS 1.3, & Multiplexed HTTP/2 (`h2c` / TLS 1.3 `h2`)

WASI Preview 2 (`wasi:http/incoming-handler@0.2.0`) served with per-worker pre-linked `NativeComponentInstancePre` + `PoolingAllocationConfig` (`16` Keep-Alive clients × `100` reqs = `1,600` reqs/round for HTTP/1.1; `16` multiplexed connections × `8` concurrent streams × `12` waves = `1,536` reqs/round for HTTP/2; median of 3 rounds, server + clients sharing 4 pinned cores):

| Server Workers | HTTP/1.1 Keep-Alive (pooled) | HTTPS TLS 1.3 HTTP/1.1 (pooled) | Multiplexed `h2c` (pooled) | Multiplexed TLS 1.3 `h2` (pooled) |
| --- | ---: | ---: | ---: | ---: |
| `1` worker | **4,618.0 req/s** *(2.04× vs. v0.6.0)* | **4,532.6 req/s** *(2.06× vs. v0.6.0)* | **4,814.5 req/s** | **4,825.9 req/s** |
| **`4` workers** | **8,619.1 req/s** | **8,437.2 req/s** (`97.9%` of H1) | **8,942.9 req/s** | **8,607.9 req/s** (`96.3%` of `h2c`) |

### `wtime-component-host`: WASI Preview 3 (`wasi:http/handler@0.3.0`) Pooled HTTP/1.1 & HTTP/2 Server

Official WASI `0.3.0` async `wasi:http/handler@0.3.0` (`serve_wasi_p3_http` with `NativeComponentInstancePre` + `PoolingAllocationConfig`, same 4-core workload):

| Server Workers | WASI `0.3.0` HTTP/1.1 (pooled) | WASI `0.3.0` `h2c` (pooled) | WASI `0.3.0` TLS 1.3 `h2` (pooled) |
| --- | ---: | ---: | ---: |
| `1` worker | 2,775.9 req/s | 2,835.8 req/s | 2,892.6 req/s |
| **`4` workers** | **5,532.2 req/s** (`1.99×`) | **5,607.8 req/s** (`1.98×`) | **5,740.6 req/s** (`1.98×`) |

### `wtime-c-api`: C99 Embedding Direct-Call Latency

`cc -std=c99 -O3` harness linked against `--release` `libwtime_c_api.so` calling an AOT-compiled `add(i32, i32) -> i32` export `1,000,000` times × `7` rounds (including export lookup, `catch_unwind` FFI boundary, and native AOT dispatch):

| C99 Call Entrypoint | Median latency | Effective throughput |
| --- | ---: | ---: |
| `wtime_instance_call_i32_i32_to_i32` | **190.0 ns/call** | **5.26M calls/s** |
| Generic `wtime_instance_call` (`wtime_val_t`) | **187.6 ns/call** | **5.33M calls/s** |

---

## 3i. `v0.8.0` Benchmarks (Sub-100 ns Continuation Switches & WASI Preview 3 HTTP Throughput)

Measured `2026-12-07` in `--release` on `x86_64-unknown-linux-gnu` (`rustc 1.99.0`), pinned to **4 cores (`taskset -c 0-3`)**.

### `wtime-aot-host`: Stack-Switching Continuation Round-Trips & Pooled Fiber Fan-Out

`bench_cont_switch_and_pooled_fanout` (`200,000` `resume`/`suspend` yields across 5 rounds; `N = 5,000` concurrent pooled continuations with `keep_resident = 64 KiB`). Adding compare-and-skip `ldmxcsr` (masking volatile status bits `0..5`) and `fldcw` on x86-64 `wtime_fiber_switch` eliminates serializing FP control-word reloads on the common unchanged-state switch path:

| Workload | Before (`v0.7.1`) | After (`v0.8.0`) | Speedup |
| --- | ---: | ---: | ---: |
| Continuation `resume`/`suspend` round-trip (`200,000` yields) | 199.1 ns/rt *(39.82 ms)* | **88.3 ns/rt** *(17.66 ms)* | **2.25×** |
| `N = 5,000` pooled continuation fan-out (`keep_resident = 64 KiB`) | 45.9 ms | **42.63 ms** | **1.08×** |

### `wtime-component-host`: WASI Preview 2 vs. WASI Preview 3 Pooled HTTP/1.1 Server Throughput

`bench_p2_vs_p3_http_server_throughput` (pooled `NativeComponentInstancePre` + `PoolingAllocationConfig`, `8` Keep-Alive clients × `400` GET requests/round and `8` clients × `100` 4 KiB streaming `POST /echo` requests/round, median of 3 rounds, server + clients sharing 4 pinned cores). Eliminating the global `resource_async_registry` mutex, introducing zero-boxing `VecDeque<u8>` `StreamStorage::Bytes`, `Arc`-sharing `NativeComponentInstanceBag` / `NativeComponentFunc` / `ResolvedType` + `PreRootPlan` with `std::ptr::eq` type-check short-circuiting, lazily allocating bodyless trailers futures, and caching per-worker handler metadata lifted **both** P2 and P3 throughput sharply:

| Benchmark | Before (`v0.7.1`) | After (`v0.8.0`) | Speedup |
| --- | ---: | ---: | ---: |
| Direct no-TCP phases: P2 (`instantiate` + `call`) | `85.3 + 45.9 = 131.3 µs` | **`29.1 + 45.5 = 74.7 µs`** | **1.76×** *(inst 2.93×)* |
| Direct no-TCP phases: P3 (`instantiate` + `call`) | `154.2 + 71.7 = 225.9 µs` | **`52.5 + 52.7 = 105.3 µs`** | **2.15×** *(inst 2.94×)* |
| `workers=1` P2 `GET /fast` | 5,403.1 req/s | **9,651.5 req/s** | **1.79×** |
| `workers=1` P3 `GET /hello` | 2,667.2 req/s *(49.4% of P2)* | **7,228.3 req/s** *(74.9% of new P2)* | **2.71×** |
| `workers=1` P3 `POST /echo` (4 KiB streaming + trailers) | 1,226.4 req/s | **5,641.3 req/s** | **4.60×** |
| `workers=4` P2 `GET /fast` | 12,035.8 req/s | **12,889.3 req/s** | **1.07×** |
| `workers=4` P3 `GET /hello` | 2,979.1 req/s *(24.8% of P2)* | **8,735.6 req/s** *(67.8% of P2)* | **2.93×** |
| `workers=4` P3 `POST /echo` (4 KiB streaming + trailers) | 1,959.1 req/s | **9,375.6 req/s** | **4.79×** |

---

## 3j. `v0.9.0` Benchmarks (Fiber Stack Slabs & WASI P2/P3 HTTP Fast Paths)

Measured `2026-12-07` in `--release` on `x86_64-unknown-linux-gnu` (`rustc 1.99.0`), pinned to **4 cores (`taskset -c 0-3`)**.

### `wtime-aot-host`: Contiguous `FiberStackSlab` Pooled Fan-Out

`bench_cont_switch_and_pooled_fanout` (`200,000` `resume`/`suspend` yields across 5 rounds; `N = 5,000` concurrent pooled continuations with `64 KiB` continuation stacks, `keep_resident = 64 KiB`, `warm = 100`). Replacing per-fiber `mmap`/`munmap` churn with chunked guard-paged contiguous `FiberStackSlab` arenas (up to 256 slots / 64 MiB per slab, 1-syscall whole-slab `madvise(MADV_DONTNEED)` reset, Virgin/Warm/Cold lifecycle) plus lazy `GcHeap` arena initialization:

| Workload | `v0.8.0` | `v0.9.0` | Speedup vs. `v0.8.0` |
| --- | ---: | ---: | ---: |
| Continuation `resume`/`suspend` round-trip (`200,000` yields) | 88.3 ns/rt *(17.66 ms)* | **90.5 ns/rt** *(18.11 ms)* | ~1.0× *(sub-100 ns preserved)* |
| `N = 5,000` pooled fan-out — Wave 1 (cold slab commit) | 42.63 ms | **24.39 ms** | **1.75×** |
| **`N = 5,000` pooled fan-out — Wave 2 (slab reuse)** | 42.63 ms | **9.98 ms** | **4.27×** *(4.60× vs. v0.7.1)* |

### `wtime-component-host`: WASI Preview 2 vs. WASI Preview 3 Pooled HTTP/1.1 Server Throughput

`bench_p2_vs_p3_http_server_throughput` (exact same workload as Section 3i: pooled `NativeComponentInstancePre` + `PoolingAllocationConfig`, `8` Keep-Alive clients × `400` GET requests/round and `8` clients × `100` 4 KiB streaming `POST /echo` requests/round, median of 3 rounds, server + clients sharing 4 pinned cores). Lazy `GcHeap` arena initialization, lock-free common `FuncType` caching, `ModuleInner` trampoline caching, 2-tier `FastHandleMap` slabs, CoW `NativeResourcesTemplate`, zero-alloc flat-type skipping, cached `Arc<ValType>` + fused immediate body draining in `wasi_p3.rs`, and direct positional core instantiation lift both P2 and P3 throughput by another **1.61×–2.46×** over `v0.8.0`:

| Benchmark | `v0.8.0` | `v0.9.0` | Speedup vs. `v0.8.0` |
| --- | ---: | ---: | ---: |
| Direct no-TCP phases: P2 (`instantiate` + `call`) | `29.1 + 45.5 = 74.7 µs` | **`13.0 + 26.4 = 39.4 µs`** | **1.90×** *(inst 2.24×, call 1.72×)* |
| Direct no-TCP phases: P3 (`instantiate` + `call`) | `52.5 + 52.7 = 105.3 µs` | **`30.7 + 22.0 = 52.7 µs`** | **2.00×** *(P3 call < P2 call)* |
| `workers=1` P2 `GET /fast` | 9,651.5 req/s | **17,285.9 req/s** | **1.79×** |
| `workers=1` P3 `GET /hello` | 7,228.3 req/s | **13,252.9 req/s** *(76.7% of new P2)* | **1.83×** *(1.37× vs. v0.8.0 P2)* |
| `workers=1` P3 `POST /echo` (4 KiB streaming + trailers) | 5,641.3 req/s | **9,635.3 req/s** | **1.71×** |
| `workers=4` P2 `GET /fast` | 12,889.3 req/s | **31,662.6 req/s** | **2.46×** |
| `workers=4` P3 `GET /hello` | 8,735.6 req/s | **17,259.7 req/s** | **1.98×** *(1.34× vs. v0.8.0 P2)* |
| `workers=4` P3 `POST /echo` (4 KiB streaming + trailers) | 9,375.6 req/s | **15,132.6 req/s** | **1.61×** |

---

## 3k. `v0.9.1` Benchmarks (Direct 1-Hop `switch` & Stack-Switching Fast Paths)

Measured `2026-12-07` in `--release` on `x86_64-unknown-linux-gnu` (`rustc 1.99.0`), **9 interleaved alternating rounds** (`v0.9.0` vs. `v0.9.1` compiled with the identical 3-part `bench_cont_switch_and_pooled_fanout` suite) pinned to an idle core (`taskset -c 14`).

Adding a module-local `#[unsafe(naked)]` GPR-only `cont_fiber_switch` stub (skipping `stmxcsr`/`fnstcw`, branches, and GOT indirection), 1-hop direct peer-to-peer `switch` (`direct_switch_to_peer` via `ActivePrompt::active_child_slot`), slab-embedded `ContFiberBox` (zero `Box<ContFiber>` allocation), slim `ContSlot` (`152 B -> 32 B`), `RwLock` + atomic free-hint `StackSlabPool`, lock-free `pop_warm_stack` empty check, inline 0–4 word transfer copies, 16-byte `Copy` `FiberExitTag`, and hot/cold handler splitting:

| Workload | `v0.9.0` median *(min)* | `v0.9.1` median *(min)* | Speedup median *(min)* |
| --- | ---: | ---: | ---: |
| **Peer-to-peer `switch` ping-pong (`200,000` hops)** | 101.3 ns/hop *(99.8 ns)* | **31.3 ns/hop** *(28.9 ns)* | **3.24×** *(3.45×)* |
| **Continuation `resume`/`suspend` round-trip (`200,000` yields)** | 89.7 ns/rt *(88.6 ns)* | **67.9 ns/rt** *(66.1 ns)* | **1.32×** *(1.34×)* |
| `N = 5,000` pooled fan-out — Wave 1 (cold slab commit) | 27.60 ms *(26.70 ms)* | **25.26 ms** *(23.68 ms)* | **1.09×** *(1.13×)* |
| `N = 5,000` pooled fan-out — Wave 2 (slab reuse, `warm=100`) | 13.26 ms *(11.83 ms)* | **11.53 ms** *(9.41 ms)* | **1.15×** *(1.26×)* |

*Note on Wave 2*: 4,900 of the 5,000 stacks exceed `max_unused_warm_slots = 100` and are reset via `madvise(MADV_DONTNEED)` between waves, imposing a ~7.5 ms Linux kernel zero-page-fault floor (~1.5 µs/fault); userspace runtime overhead per full continuation spawn/park/resume/exit/recycle drops roughly in half above that floor.

---

## X64 cold builds

<a id="fastcompile-for-x64-store-modules"></a>

### Default Speed for x64 Store modules

These measurements cover the Rust v0.15.0 [Store optimizer](https://github.com/mewhhaha/wtime/blob/2fe6f48/tools/wtime-aot/README.md#store-optimization-levels).
Its default `OptLevel::Speed` uses per-function compilation on eligible uncached x64 Store builds.
See [automatic optimization](development.md#automatic-optimization) for the Goose implementation.
The reference is the whole-module Speed build immediately before the
switch. Both builds include the same allocator and loop rotation fixes.

| Local x64 measurement | Previous Speed | New Speed |
| --- | ---: | ---: |
| Goose Memory64, compile and load (ms) | 329 | 241 |
| Goose Memory64, compile and setup instructions (billions) | 21.027 | 16.508 |
| Goose Memory64, guest wall time (ms) | 1,235 | 1,238 |
| Goose Memory64, guest instructions (billions) | 20.0475 | 20.0615 |
| Goose Memory64, serialized bytes | 20,579,061 | 19,804,917 |
| Gdev routes, compile and load (ms) | 211 | 144 |
| Gdev routes, compilation instructions (billions) | 13.622 | 9.094 |
| Gdev routes, peak compilation RSS (MiB) | 349 | 368 |
| Gdev routes, 2,400 batches (ms of thread CPU) | 153.5 | 152.3 |
| Gdev routes, 2,400 batches (billions of guest instructions) | 3.476 | 3.379 |
| Gdev routes, serialized bytes | 12,321,525 | 11,051,765 |

These are local release builds with Rust 1.99.0 on a shared Linux Ryzen 7
7800X3D. Cold figures are medians of four interleaved runs after one warmup.
Goose used two jobs and produced byte-identical Wasm. All 16 example and
address-width combinations matched their expected output. Gdev execution
used 20 timed pairs after a warmup on a pinned CPU and six separate
hardware-counter rounds. All route hashes matched. CPU contention caused
large timing swings. The small guest time differences do not establish a
speedup. Guest instruction counts changed by +0.07% on Goose and −2.77%
on Gdev.

Following one direct call from each entry point missed a hot loop in Gdev,
raising guest instructions to 4.60 billion. Five calls recovered the
3.38 billion result. Speed follows up to eight, measuring distance from
the nearest entry point independently of export order. Optimizing every
loop instead cost 13.32 billion compiler instructions on Gdev.

In the 64-copy heapsort workload below, adding 200 Wasm `nop` instructions
before each sift-down helper's first assignment pushed the helpers past
the compact-loop cutoff. Before the switch, FastCompile used 15.0 million
guest instructions for the first export and 26.0 million for the last.
The new default used 13.9 million for both, matching whole-module Speed.
Compiling that module cost about 178 million instructions, close to the
179 million whole-module reference.

#### Before consolidating the Store modes

The next table uses the historical mode names. Its final column is the
per-function implementation just before the export-order change.

| Local x64 measurement | Speed | Previous FastCompile | FastCompile |
| --- | ---: | ---: | ---: |
| Goose Memory64, compile and load (ms) | 804 | 351 | 373 |
| Goose Memory64, compile and setup instructions (billions) | 21.026 | 14.769 | 16.462 |
| Goose Memory64, guest instructions (billions) | 20.048 | 20.830 | 20.062 |
| Goose Memory64, cached guest wall time (ms) | 1,462 | 1,615 | 1,446 |
| Goose Memory64, serialized bytes | 20,579,061 | 20,775,669 | 19,804,917 |
| Gdev routes, compile and load (ms) | 1356 | 752 | 853 |
| Gdev routes, compilation instructions (billions) | 13.621 | 8.422 | 9.054 |
| Gdev routes, peak compilation RSS (MiB) | 340 | 321 | 367 |
| Gdev routes, 2,400 batches (billions of guest instructions) | 3.476 | 3.391 | 3.379 |
| Gdev routes, 2,400 batches (ms of thread CPU) | 163.42 | 158.38 | 159.84 |
| Gdev routes, serialized bytes | 12,321,525 | 11,600,629 | 11,047,669 |

The middle column uses the same local build series immediately before
the per-function optimizer and loop selection changes. All three builds
include the new allocator and shared compiler improvements. The first and
last columns also include a correction to loop rotation when one loop
produces the next loop's bound.

These are interleaved release-build medians on a shared Linux Ryzen 7
7800X3D with Rust 1.99.0. Each series discarded one warmup. We measured
five fresh processes per mode for cold compilation, seven cached Goose
self-builds on four logical CPUs and nine Gdev execution rounds on a
pinned CPU. Goose used two jobs and produced byte-identical Wasm. All
Gdev route hashes matched. CPU contention caused substantial timing
variation, so small timing differences do not establish a speedup.
Hardware counters measured user-space instructions across workers.

The additional optimization cost 11% more compiler instructions on Goose
and 8% more on Gdev than the previous FastCompile. On the 64-copy
[heapsort](../tools/wtime-aot/fixtures/heapsort_i32.wat) workload described
below, FastCompile and Speed both used 13.9 million guest instructions
for either the first or the last export. Optimizing all those small loops
raised FastCompile's compilation work from about 90 million to 170 million
instructions, close to Speed's 172 million. Larger functions still depend
on the bounded search for full loop optimization.

#### Earlier measurements at 4017e61

| Local x64 measurement | Speed v0.14.0 | Updated Speed | Updated FastCompile |
| --- | ---: | ---: | ---: |
| Gdev routes, compile and load (ms) | 419.81 | 411.34 | 206.38 |
| Gdev routes, 2,400 batches (ms of thread CPU) | 175.28 | 173.57 | 172.49 |
| Gdev routes, serialized bytes | 12,374,773 | 12,321,525 | 11,600,629 |
| Goose Memory64, compile and load (ms) | 692 | 682 | 410 |
| Goose Memory64, guest wall time (ms) | 1,383 | 1,378 | 1,387 |
| Goose Memory64, compile and setup instructions (billions) | 34.059 | 32.728 | 21.297 |
| Goose Memory64, guest instructions (billions) | 20.470 | 20.048 | 20.829 |
| Goose Memory64, entire process (ms) | 2,130 | 2,108 | 1,804 |
| Goose Memory64, serialized bytes | 20,865,781 | 20,673,269 | 20,873,973 |

These are medians from interleaved release builds on a shared Linux
Ryzen 7 7800X3D using Rust 1.99.0 and the inputs described below. Each
series discarded a warmup. Gdev used five fresh processes per mode for
compilation and twelve measured rounds on a pinned CPU for execution.
All route hashes matched. Six two-job Goose self-builds per mode produced
byte-identical Wasm. Hardware counters measured user-space instructions
across the process and its workers. Updated Speed used 3.9% fewer compile
and setup instructions and 2.1% fewer guest instructions than v0.14.0 on
Goose. The small differences in elapsed time between the two Speed builds
were within run-to-run variation.

With serialized modules cached, a separate eight-round Goose run on four
logical CPUs spent a median 18–19 ms loading each image. Updated Speed
executed 2.1% fewer guest instructions than the release on every run.
Paired guest CPU time fell by a median 1.7%, but varied in both directions.
All outputs matched, including five runs of each of the 16 Goose example
and address-width combinations. The sum of median guest times across these
examples was 199.6 ms, 204.9 ms and 207.6 ms in table order. Both Speed
versions executed about 3.91 billion guest instructions in total.

Both modes can fold a Memory64 address addition into a displacement when
a prior check and the memory limit rule out wrapping. The allocator skips
expired live ranges and checks which calls affect a loop only when needed.
FastCompile also considers single loops and small wrappers, reuses pure
expressions, and skips saving the Store context for local callees that
cannot switch instances.

In that earlier build, export order affected which functions received
full optimization. A synthetic module repeated the
[heapsort fixture](../tools/wtime-aot/fixtures/heapsort_i32.wat) 64 times
with separate exported sort functions and helpers sharing one initializer.
For 25 sorts of 2,048 keys, the first export used 13.9 million instructions
in both modes. The last export fell outside the budget and used 26.2 million
with FastCompile versus 13.9 million with Speed. Median thread CPU time for
that export rose from 1.05 to 1.63 ms over 13 runs.

#### Earlier measurements through v0.14.0

These local measurements compare the default `OptLevel::Speed`, the
[initial FastCompile implementation](https://github.com/mewhhaha/wtime/pull/4)
at `0251abd`, and [FastCompile with selective optimization](../tools/wtime-aot/README.md#short-lived-x64-store-modules).
The last version also reuses memory checks across dominated blocks.
All builds used Rust 1.99.0 in release mode on a shared Linux x64 Ryzen 7
7800X3D. No compiler cache, profile or runtime promotion was used.

| Workload and metric | Speed | Initial FastCompile | Revised FastCompile |
| --- | ---: | ---: | ---: |
| Gdev routes, compile and load (ms) | 316.72 | 153.92 | 159.36 |
| Gdev routes, 2,400 batches (ms of thread CPU) | 156.50 | 207.74 | 156.42 |
| Gdev routes, serialized bytes | 12,374,773 | 13,247,221 | 13,136,629 |
| Goose Memory64, compile and load (ms) | 598.67 | 326.41 | 323.56 |
| Goose Memory64, guest execution (ms) | 1,376 | 1,478 | 1,434 |
| Goose Memory64, serialized bytes | 20,865,781 | 27,652,853 | 25,985,781 |

Compile and load times are median `Module::new` wall times over nine
interleaved fresh processes after warmup, with parallel compilation enabled.
Serialization took place after the timer stopped. Execution used a
separate series. The [route workload](../tools/wtime-aot/host/examples/auto_tier/routes.rs)
ran on one pinned logical CPU for nine measured rounds after warmup. Every
round produced `fd144fdb3d3718e0`. Differences below a millisecond on this
workload are within run-to-run variation.

The [Goose self-build](https://github.com/mewhhaha/goose-to-wasm/tree/b73d56f13b59cc43b89b72ad4aadf0acf4e1346e/bench/results/2026-12-12/cold-tiers)
used two compiler jobs and the frozen tree at `aeb051c`. Six runs per mode
produced identical 9,892,635-byte Wasm files. The large entry functions
exceeded the search budget. Guest execution remained about 4% slower
than Speed, while median elapsed process time fell from 2.06 s to 1.78 s.

Across the same benchmark's eight examples at both address widths, the
sums of per-example medians over seven runs were 88.8 / 49.1 / 62.4 ms
for compilation and 143.9 / 250.7 / 147.5 ms for execution, in table order.
Sorting accounts for most of the execution time. All outputs matched the
reference. On Memory64 Life alone, selective optimization raised compilation
from 3.66 to 6.62 ms and reduced execution from 7.64 to 2.30 ms.

### Compact SSA input, baseline edits and cached promotion

Measured on 2026-12-12 against the v0.13.0 Linux x64 release on a shared
Ryzen 7 7800X3D with Rust 1.99.0. The [CLI comparison](#earlier-compiler-comparison)
used fresh cache directories, native ISA and `--jobs 0`. These are medians
of nine shuffled rounds after warmup. CPU sums all compiler threads.
Load on this machine varied substantially, even within a round.

| Input and compiler | Wall ms, v0.13.0 → new | CPU ms, v0.13.0 → new | Library bytes, v0.13.0 → new |
| --- | ---: | ---: | ---: |
| Gdev routes, optimized | 539 → 548 | 2,773 → 2,689 | 11,485,848 unchanged |
| Gdev tutorial, optimized | 457 → 400 | 2,708 → 2,660 | 11,416,216 unchanged |
| Citadel, optimized | 80.8 → 84.6 | 281 → 279 | 1,196,696 unchanged |
| Gdev routes, baseline | 59.7 → 66.7 | 288 → 301 | 14,131,864 → 13,623,960 |
| Gdev tutorial, baseline | 87.8 → 80.3 | 291 → 300 | 14,082,712 → 13,578,904 |
| Citadel, baseline | 12.3 → 12.2 | 39.7 → 40.7 | 1,630,872 → 1,581,720 |

Optimized libraries matched v0.13.0 byte for byte. Compact validation cut
the optimizer's median validation time from 57.3 to 26.1 ms on routes and
33.0 to 20.3 ms on the tutorial. Most optimizer time still goes to later
passes. Smaller baseline code cost about 3–4% more compiler CPU. A separate
15-round comparison on tmpfs also showed a 4–5% CPU increase.

Against the original pre-v0.10 optimizer measured in the same nine rounds
(615, 641 and 76.7 ms), baseline cold builds were **9.2×, 8.0× and 6.3×**
faster respectively. With explicit checks the baseline libraries remain
19%, 19% and 32% larger than optimized. With optional
[`--guard-pages`](../tools/wtime-aot/README.md#fast-x64-cold-builds) they were
11,997,928, 11,952,872 and 1,430,248 bytes, about 4%, 5% and 20% larger.
This option changes address space, signal handling and unloading requirements.

#### One-function edits

For each trial, seed the cache with the routes module. Insert one additional
`nop` before the first function's final `end` on each of 13 builds. Run
`build --backend x64 --cdylib --target-cpu native --jobs 0 --baseline`
with `--incremental` in the same directory and compare each library to a
fresh baseline build of that edit. All 65 edits reused 3,706 of 3,707
functions and produced byte-identical libraries.

| Trial | Wall ms, clean → incremental | CPU ms, clean → incremental |
| --- | ---: | ---: |
| Local disk, first | 65.2 → 222.0 | 291 → 49 |
| Local disk, second | 110.2 → 35.6 | 302 → 50 |
| Local disk, third | 200.9 → 60.6 | 312 → 52 |
| Local disk, fourth | 183.3 → 80.6 | 311 → 52 |
| tmpfs | 131.8 → 37.3 | 305 → 55 |

The CPU saving was consistent. Wall time was sensitive to scheduling
and I/O. A separate cache check hit the 250 ms background save wait limit.
The first trial's delay remains unexplained. Seeding added about 6–8% CPU
and 23–25 MiB peak RSS over a clean baseline build. A separate one-function
edit produced a 15 MiB code cache, a 353 KiB validation index and a
567-byte delta.

#### Execution and promotion

The [route harness](../tools/wtime-aot/host/examples/auto_tier/README.md)
ran nine shuffled rounds after warmup, with eight compiler jobs and 2,400
batches of eight queries per process. Every run returned `fd144fdb3d3718e0`.
All promotions finished before the final 1,200 batches used for guest CPU.

| Mode | Median guest CPU per batch | First promotion after batches | Worker time for successful batches |
| --- | ---: | ---: | ---: |
| Fully optimized | 97.49 µs | — | — |
| Baseline | 237.84 µs | — | — |
| Automatic, cache disabled | 94.65 µs | 52 | 14.90 ms |
| Automatic, warm cache | 88.48 µs | 36 | 9.59 ms |

Both automatic runs installed 46 functions in one 60 KiB mapping above
the 13,812,376-byte counting baseline. Hashing the input with up to four
workers reduced median warm restore time from 11.36 to 9.59 ms. The two
automatic modes run the same hot functions. Treat differences in their
steady-state times as noise. Seven additional pairs sharing a logical
CPU with one compiler job gave a median 2.7% baseline guest CPU reduction
against v0.13.0 and a 0.8% increase for automatic tiering.

The [Pen tutorial check](../tools/wtime-aot/host/examples/auto_tier/README.md#reproduce-a-gameplay-check)
matched all 1,200 input and frame packets against full optimization on
both cold and warm runs. The cold run first installed 236 functions on
tick 60. The warm run restored 827 on tick 8 in a 3,805,184-byte mapping.
These ticks depend on scheduling. The trace checks gameplay parity and
does not measure frame rate.

### Scalar decoding and promotion of memory helpers

From `ef563b9` to `0f53d4a`, the shared decoder began passing common scalar
operands directly through type checking and x64 lowering. On the Gdev
tutorial, eight-worker builds used **10% less compiler CPU** in both
baseline and automatic modes. The initial libraries were byte-identical
to the checkpoint. Wall times varied with load on the shared Linux x64
Ryzen 7 7800X3D, so compare versions within each row.

These are median in-memory builds in fresh processes with Rust 1.99.0 and
the native ISA. There were nine alternating pairs after warmup for one
worker and 24 for eight workers. CPU covers the whole process.

| Mode | Wall (ms) | CPU (ms) | Initial ELF (bytes) |
| --- | ---: | ---: | ---: |
| Baseline, one worker | 344.03 → 303.25 | 299.33 → 271.76 | 14,082,712 |
| Baseline, eight workers | 76.19 → 66.98 | 326.09 → 293.48 | 14,082,712 |
| Automatic, eight workers | 103.79 → 98.02 | 333.84 → 300.46 | 14,267,032 |

The [fresh-cache CLI command](#earlier-compiler-comparison) used `--baseline`
and `--jobs 0` for 13 alternating pairs after warmup. File sizes held steady.

| Input | Wall (ms) | CPU (ms) | Library (bytes) |
| --- | ---: | ---: | ---: |
| Gdev routes | 106.95 → 101.73 | 323.45 → 296.38 | 14,131,864 |
| Gdev routes with `--guard-pages` | 66.91 → 65.80 | 302.82 → 280.23 | 12,460,776 |
| Citadel | 14.86 → 13.45 | 43.31 → 41.42 | 1,630,872 |
| Gdev tutorial | 67.80 → 65.00 | 313.46 → 290.22 | 14,082,712 |

Two experiments explain why final machine-code emission still follows
module admission. Keeping local lifetime plans during validation raised
peak RSS from 82 to 116 MiB and compiler CPU by 9% in a 12-pair trial.
Emitting independent bodies early left baseline time flat at 64.9 → 65.3 ms
over 13 pairs. Most of the tutorial's instructions belong to functions
that need the final global register assignment or indirect-call tables.
Both experiments were discarded.

On Gdev routes, a single 44-instruction helper accounted for 88,649 of
107,665 function entries in a 16-batch sample including setup. The helper
loads from linear memory. The optimizer now inlines such small helpers
within a promotion batch and preserves their bounds checks. Cross-module
inlining still excludes memory operations.

The [route harness](../tools/wtime-aot/host/examples/auto_tier/README.md)
ran 11 interleaved pairs with eight compiler jobs and 2,400 batches per
process. Median guest-thread CPU over the last 1,200 batches fell from
109.3 to 99.3 µs per batch in automatic mode. The promoted mapping grew
from 56 to 60 KiB. Median wall time for the whole run, including startup
and promotion, rose from 487 to 514 ms under varying load. All runs
returned `fd144fdb3d3718e0`.

In seven additional pairs the two versions shared one logical CPU and
used one compiler worker, rotating CPUs between pairs. Automatic mode
used 6.4–8.5% less guest CPU in every pair, with a median reduction of
7.9%. The median change for baseline execution was +0.3%.

All 20 diagnostic [Pen tutorial](../tools/wtime-aot/host/examples/auto_tier/README.md#reproduce-a-gameplay-check)
replays matched the reference trace over 1,200 frames. Across five
alternating pairs, median guest CPU was 314 → 311 ms, but the new build
was slower in four pairs. In five more pairs running concurrently on the
same four logical CPUs, guest CPU changed by −1.6% to +6.0% per pair
(median +1.0%). A small gameplay regression remains possible. The separate
plugin smoke run promoted 827 functions and mapped 3,870,720 bytes, up
16 KiB from the previous run. Batch boundaries can change with scheduling.

### Streaming validation and x64 calls

This comparison covers the changes from `7576887` to `ffd4f97` on a shared
Ryzen 7 7800X3D running Linux x64, with Rust 1.99.0 release builds and the
native ISA. Both builds include the [earlier baseline changes](#x64-baseline-changes-since-v0120).
The new compiler streams validation into compact operations, keeps a busy
local in a free callee-saved register across calls, and avoids stack copies
when passing arguments or assigning results.

On the Gdev tutorial, **single-worker peak memory fell 60%**. The baseline
library shrank by 348,160 bytes (2.4%). The new compiler produced identical
library bytes with one worker, eight workers and the sparse validation path
triggered by adding a 5 MiB custom section. Streaming alone also produced the
same library as the checkpoint.

These are median in-memory builds in fresh processes after warmup, with
nine alternating pairs for one worker and 24 for eight workers. CPU and
peak RSS cover the whole process. Parallel wall times varied substantially
under load. The middle half of eight-worker baseline times spanned 76–100 ms
before and 80–102 ms after. A lighter-load trial of the same emission changes
before reorganizing the call code measured 51.0 → 50.7 ms over ten rounds.

| Mode | Wall (ms) | CPU (ms) | Peak RSS (MiB) | Initial ELF (bytes) |
| --- | ---: | ---: | ---: | ---: |
| Baseline, one worker | 374.84 → 323.66 | 368.19 → 293.83 | 190.8 → 76.7 | 14,430,872 → 14,082,712 |
| Baseline, eight workers | 86.62 → 88.00 | 330.84 → 326.59 | 82.5 → 81.6 | 14,430,872 → 14,082,712 |
| Automatic, eight workers | 111.10 → 116.95 | 332.72 → 328.76 | 91.8 → 90.6 | 14,611,096 → 14,267,032 |

The [fresh-cache CLI command](#earlier-compiler-comparison) used `--baseline`
and `--jobs 0` for 13 alternating pairs after warmup. CPU fell on every input.
Guard pages remain [opt-in](../tools/wtime-aot/README.md#fast-x64-cold-builds)
because each instance reserves just over 8 GiB of virtual address space and
the host must accommodate a SIGSEGV handler.

| Input | Wall (ms) | CPU (ms) | Library (bytes) |
| --- | ---: | ---: | ---: |
| Gdev routes | 123.91 → 134.89 | 347.14 → 325.10 | 14,475,928 → 14,131,864 |
| Gdev routes with `--guard-pages` | 122.30 → 112.42 | 333.12 → 310.54 | 12,804,840 → 12,460,776 |
| Citadel | 32.60 → 30.56 | 50.61 → 47.05 | 1,692,312 → 1,630,872 |
| Gdev tutorial | 141.37 → 132.39 | 349.68 → 327.59 | 14,430,872 → 14,082,712 |

The Gdev route benchmark ran 11 interleaved pairs with eight compiler jobs
and 2,400 batches per process. Median guest-thread CPU per batch over the
last 1,200 batches rose from 257.9 to 265.0 µs in baseline mode and from
103.2 to 103.7 µs in automatic mode. All runs returned `fd144fdb3d3718e0`.
The smaller library and lower compiler CPU did not translate into a
measurable route speedup.

To reduce the effect of changing machine load, seven more pairs ran both
versions concurrently on the same logical CPU, rotating CPUs between pairs
and using one compiler worker. The median change in guest CPU per pair was
−0.19% for baseline and +0.19% for automatic mode.

The [Pen tutorial](../tools/wtime-aot/host/examples/auto_tier/README.md#reproduce-a-gameplay-check)
matched the full compiler's trace on all 1,200 frames. Across three
interleaved pairs the diagnostic adapter measured median guest CPU of
529 → 610 ms for baseline and 317 → 322 ms for automatic mode. Baseline
times ranged from 471–665 ms before and 470–650 ms after. The direction of
the change varied between pairs in both modes.

### X64 baseline changes since v0.12.0

The baseline emitter groups adjacent, disjoint local copies, reuses short
branches to the same trap, and keeps frequently accessed locals in registers
across loops that make no calls. It can also use comparison flags directly
for `select` and encode constant stores without an intermediate register.
This comparison excludes the default optimizing compiler and the Store
short-run mode available at the time.

On a shared Ryzen 7 7800X3D running Linux x64, the Gdev tutorial library
shrank by 1,126,400 bytes (7.2%). Builds with one worker, eight workers,
and the sparse validation path produced identical libraries. The table
compares v0.12.0 with the updated emitter, using Rust 1.99.0 release builds
and the native ISA. The in-memory figures are medians of 24 interleaved
pairs after warmup, with eight jobs and a fresh process for each build.
CPU and peak RSS cover the whole process.

| Mode | Wall (ms) | CPU (ms) | Peak RSS (MiB) | Initial ELF (bytes) |
| --- | ---: | ---: | ---: | ---: |
| Baseline | 50.58 → 50.64 | 307.84 → 307.92 | 84.0 → 82.4 | 15,557,272 → 14,430,872 |
| Automatic | 57.23 → 55.87 | 313.10 → 309.21 | 92.6 → 91.1 | 15,737,496 → 14,611,096 |

The fresh-cache CLI test used the published v0.12.0 Linux binary and the
same [baseline command](#earlier-compiler-comparison) with `--jobs 0`.
Each row shows medians of 13 alternating pairs after warmup. File sizes
fell on every input. Compilation time varied with load and showed no
consistent improvement. On the tutorial, validation and initial lowering
still accounted for about half of the in-memory baseline build.

| Input | Wall (ms) | CPU (ms) | Library (bytes) |
| --- | ---: | ---: | ---: |
| Gdev routes | 60.50 → 62.22 | 326.37 → 331.35 | 15,602,328 → 14,475,928 |
| Gdev routes with `--guard-pages` | 56.33 → 55.81 | 313.20 → 313.14 | 13,583,080 → 12,804,840 |
| Citadel | 11.29 → 12.07 | 44.25 → 45.26 | 1,827,480 → 1,692,312 |
| Gdev tutorial | 58.44 → 60.37 | 328.18 → 331.40 | 15,557,272 → 14,430,872 |

The Gdev route benchmark ran 2,400 batches per process with eight compiler
jobs. The median guest-thread CPU time per batch over the last 1,200 batches
fell from 239.1 to 221.4 µs for baseline execution and from 100.6 to 96.6 µs
for automatic tiering across nine interleaved pairs. All runs returned
`fd144fdb3d3718e0`. Shorter trials varied in both directions.

The [Pen tutorial](../tools/wtime-aot/host/examples/auto_tier/README.md#reproduce-a-gameplay-check)
matched the full compiler's trace on all 1,200 frames. The diagnostic adapter
measured guest-thread CPU across three interleaved pairs. Median baseline CPU
rose from 477 to 487 ms and automatic CPU fell from 246 to 235 ms. The ranges
overlapped in both modes. These results leave the gameplay speedup uncertain.

For comparison, 11 interleaved pairs of single-core baseline runs gave the
following medians over the second half of each run. Each pair returned the
same result hash.

| Kernel | v0.12.0 (µs/call) | Updated (µs/call) |
| --- | ---: | ---: |
| Image filter | 12.41 | 8.94 |
| Heapsort i32 | 75.22 | 63.98 |
| Parser hash | 4.16 | 3.69 |
| ECS | 69.74 | 63.42 |
| Matrix multiply f64 | 449.08 | 443.29 |

### Register reuse and projected lowering

This comparison starts from the updated emitter in the v0.11.0 comparison
below. It measures the additional effect of forwarding single-use locals,
reading register and stack operands directly, and lowering instructions on
the validation workers. Both builds used Rust 1.99.0 release mode, the native
ISA and the same Ryzen 7 7800X3D.

On the [Gdev tutorial](../tools/wtime-aot/host/examples/auto_tier/README.md#comparison-with-v0110),
3,594 of 3,597 functions used direct emission. The other three went through
SSA. The baseline image matched byte for byte with one worker, eight workers,
and eight workers with a 5 MiB custom section added to trigger the sparse
path above 12 MiB.

The in-memory timings cover compilation through ELF generation in a fresh
process with eight jobs. The table gives medians of 32 interleaved pairs
after a warmup pair. CPU and peak RSS cover the whole process.

| Mode | Wall (ms) | CPU (ms) | Peak RSS (MiB) | Initial ELF (bytes) |
| --- | ---: | ---: | ---: | ---: |
| Baseline | 68.26 → 59.19 | 358.45 → 315.28 | 84.8 → 84.3 | 15,868,568 → 15,557,272 |
| Automatic | 61.43 → 58.30 | 352.83 → 313.87 | 93.3 → 92.5 | 16,052,888 → 15,737,496 |

Baseline validation now includes initial lowering and rose from 25.30 to
30.38 ms. Median function compilation fell from 36.14 to 24.53 ms. Worker
scheduling affected wall times on this shared machine. In a separate,
busier 15-pair trial, baseline wall time fell from 118 to 112 ms and automatic
wall time rose from 106 to 118 ms. CPU time fell in both modes.

The CLI measurements below include process startup, cache lookup, hashing
and writing the library. Each cell compares medians over 13 fresh-cache pairs
using the command below with `--jobs 0`. These ran separately from the
eight-worker in-memory tests.

| Input | Wall (ms) | CPU (ms) | Library (bytes) |
| --- | ---: | ---: | ---: |
| Gdev routes | 63.46 → 59.00 | 370.37 → 328.07 | 15,913,624 → 15,602,328 |
| Gdev routes with `--guard-pages` | 56.89 → 52.11 | 355.31 → 312.50 | 13,898,472 → 13,583,080 |
| Citadel | 13.21 → 13.15 | 51.83 → 46.17 | 1,876,632 → 1,827,480 |
| Gdev tutorial | 58.78 → 55.77 | 363.93 → 325.40 | 15,868,568 → 15,557,272 |

### Baseline comparison with v0.11.0

The table compares the published v0.11.0 Linux x64 CLI with the updated
release-mode emitter on a shared Ryzen 7 7800X3D. Each pair shows the
reference followed by the updated compiler. The measurements use the
fresh-cache baseline command below with 13 interleaved rounds per build,
alternating the order each round. Each value is a median. CPU time sums
user and system time across compiler threads. Wall time includes file I/O
and scheduling. Machine load varied substantially, so compare only within
each pair. Library sizes are decimal MB.

| Input | Wall time (ms) | CPU time (ms) | Library (MB) |
| --- | ---: | ---: | ---: |
| Gdev routes | 86.64 → 80.26 | 384.29 → 378.47 | 17.94 → 15.91 |
| Gdev routes with `--guard-pages` | 119.23 → 110.91 | 369.38 → 372.42 | 14.88 → 13.90 |
| Citadel | 21.57 → 20.35 | 56.80 → 55.04 | 2.09 → 1.88 |
| Gdev tutorial | 118.15 → 105.95 | 386.55 → 379.38 | 17.89 → 15.87 |

The emitter avoids unnecessary operand spills and shares bounds checks
across adjacent scalar field reads. Guarded builds already omit those
checks, so their size reduction is smaller. See the [tutorial and route
measurements](../tools/wtime-aot/host/examples/auto_tier/README.md#comparison-with-v0110)
for runtime costs, image sizes after promotion and input identification.

### Earlier compiler comparison

Measured on 2026-12-12 with Rust 1.99.0 release builds on Linux x86-64
(Ryzen 7 7800X3D, 16 logical CPUs). Each cell is the median of 13 fresh-cache
builds, reversing compiler order each round. Wall time includes process
startup, input, validation, compilation, linking and file output. Peak RSS
is the compiler process high-water mark from `wait4`. File sizes are in
decimal MB. Load and worker scheduling can materially affect these times.

| Compiler | Gdev time | Peak RSS | Library | Citadel time | Peak RSS | Library |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Optimizer before this work | 372.40 ms | 416 MiB | 11.49 MB | 61.29 ms | 87 MiB | 1.20 MB |
| v0.10.0 default | 250.16 ms | 418 MiB | 11.49 MB | 59.31 ms | 89 MiB | 1.20 MB |
| Development baseline with full validation buffers | 60.89 ms | 203 MiB | 18.61 MB | 12.03 ms | 31 MiB | 2.17 MB |
| v0.10.0 `--baseline` | 46.54 ms | 99 MiB | 18.61 MB | 11.58 ms | 25 MiB | 2.17 MB |
| v0.10.0 `--baseline --guard-pages` | 41.85 ms | 90 MiB | 15.55 MB | 10.95 ms | 24 MiB | 1.88 MB |

Gdev contains 3,707 functions in 8,541,042 bytes. Citadel contains 578 in
991,402 bytes. The two game inputs and intermediate compiler builds are
external to this repository. For a comparable measurement on your own module,
use a new cache directory for each invocation and alternate the options.

```sh
aot=tools/wtime-aot/target/release/wtime-aot
"$aot" build game.wasm --backend x64 --cdylib --target-cpu native --jobs 0 --cache "$(mktemp -d)"
"$aot" build game.wasm --backend x64 --cdylib --target-cpu native --jobs 0 --cache "$(mktemp -d)" --baseline
```

Projected validation reduced peak Gdev compiler memory by 51% relative to
the development baseline. The baseline libraries were byte-identical with
full and projected validation, including a separate comparison with guard
pages enabled. Guest reset and allocation calls agreed with the optimizer.
Full gameplay requires the game hosts and was outside this measurement.
Six standalone kernels returned matching results under the default, baseline
and profile-guided tiers. Baseline execution could be substantially slower,
especially for vector and loop kernels. Choose the default optimizer for
runtime throughput or use [a matching profile](../tools/wtime-aot/README.md#fast-x64-cold-builds).

---

## 4. Standalone Programs & Self-Hosting Compiler (`--backend rust`)

18 real programs — 10 standalone algorithms (`sorting`, `life`, `sudoku`, `sieve`, `maze`, `vm`, etc.) plus 8 self-hosting Goose compiler workloads across both `memory32` and `memory64` — measured on single-CPU paired rounds (`AMD Ryzen 7 3800X`, Linux `7.3.4`, Wasmtime `50.0.1`, Deno `2.9.8` / V8 `15.0`). Full per-program tables and methodology live in [`tools/wtime-goose/README.md`](../tools/wtime-goose/README.md#ahead-of-time-wtime-aot).

- **Execution (`_start`)**: `wtime-aot --backend rust` beats Wasmtime by **1.3–13×** and V8 by **2.8–148×** across all non-trivial workloads.
- **Whole process (start, load, run, exit)**: beats **cached Wasmtime** by **1.01–2.94×** and **V8** by **3.2–94×**.

![wtime-aot execution speedup vs Wasmtime and V8](../tools/wtime-goose/charts/run.svg)

![wtime-aot whole-process speedup vs cached Wasmtime and V8](../tools/wtime-goose/charts/process.svg)

---

## 5. Core Interpreter (`wtime-runtime`) Performance Profile

The core interpreter (`crates/*`) intentionally excludes JIT compilation and native stack execution to keep `#![forbid(unsafe_code)]`, zero dependencies, deterministic source-level fuel, and full Core 3.0 + Phase 3–5 semantics:

- **Fast cold startup & small inputs**: on short programs and uncached cold loads, `wtime-runtime` finishes in **0.06–0.15×** of V8's process time and avoids multi-second uncached JIT compilation (preparing a `7.3 MiB` compiler module in `0.20–0.29 s` vs. `5.4–7.5 s` for uncached Wasmtime).
- **Compute-heavy steady state**: long-running CPU loops run roughly **10–120×** slower than native JIT/AOT code in the default decoded interpreter. Enabling the opt-in experimental `--features register-executor` lazy register tier (12-byte packed `RegOp`, variable 1-or-2 `u64` slots for full native 236-opcode `simd` + 20-opcode `relaxed_simd` parity including unboxed `load*_splat`/`load*_zero`/`load*x*`/`load*_lane`/`store*_lane`, contiguous dense-memory fast path across all active non-shared memories `mem >= 0` `<= 64 MiB` with fallible promotion and clean sparse demotion past `64 MiB`, inline WasmGC `ref.i31`/`i31.get_{s,u}`/`array.len`/`struct.{get,get_s,get_u,set}`/`array.{get,get_s,get_u,set}` fast paths, zero-`Arc` intra-instance calls, O(1)-frame `tail_call` `return_call`/`return_call_indirect`, `wide-arithmetic` `0xfc13..=0xfc16`, fused integer/float/branch superinstructions, and native `call_indirect`/`memory.copy`/`memory.fill`/`memory.grow` lowering) speeds up the 4 kernel workloads by **4.09–4.67×** (`ecs_f64` `4.67×`, `parser_hash` `4.23×`, `image_filter` `4.14×`, `graph_bfs` `4.09×`), 8-page (`512 KiB`) multi-page scatter/gather by **3.32×** (`137.7 µs` vs. `457.0 µs`), and the `v0.2.0` multi-memory, WasmGC `struct`/`array`/`i31`, and SIMD splat/extend/lane kernels by **2.05–9.17×** while preserving bit-exact Wasm semantics, GC rooting, source-level fuel, trap backtraces, and cancellation — and lazily admitting **99.8%** (`4,443 / 4,454`) of functions in the 5.72 MiB SIMD app in `27.9 ms`. When native throughput matters, compile hot modules ahead of time with `tools/wtime-aot`.

See [`tools/wtime-goose/README.md`](../tools/wtime-goose/README.md#results-2026-11-20) for the full interpreter benchmark tables.

---

## 6. Reproducing Locally

Anyone with Rust `1.99.0`, Clang, and Node.js can reproduce the self-contained kernel benchmarks and charts:

```sh
cargo build --locked --release --manifest-path tools/wtime-aot/Cargo.toml
python3 -B tools/wtime-aot/bench.py --kernels-only --cold-rounds 5 -o target/aot-kernels.json
python3 -B tools/wtime-aot/chart.py target/aot-kernels.json -o target/aot-charts
```

Optional flags:
- `--wasmtime-driver PATH`: include Wasmtime in kernel runtime, cold compile, and large-module benchmarks.
- `--large-wasm PATH`: include a multi-thousand-function `.wasm` module for cold compile, 1-function incremental edit, and warm artifact load comparisons.
