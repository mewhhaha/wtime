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

Use `--jobs 1` for the serial comparison. Here `--cpu 0` pins only the execution driver, leaving the compiler free to use multiple cores. This variant adds 24 uncalled functions and a 128 KiB custom section to cross both parallel compilation thresholds. It runs the original ECS workload and checks the same hash. Use a real application to assess compilation cost. The other kernels have such a variant too, for example `matmul_f64_parallel`. CI checks the two-worker variants separately from the six default kernels.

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

#### Compare two direct hosts for issue #25

Use a separate Rust checkout (`RUST_TREE`) at `6946bfe6`. The reference
host has its own Cargo workspace. Build the candidate in this checkout.
Use the same bootstrapped `GOOSE_SOURCE` as above. Pick an available CPU
and keep the same affinity for both hosts.

```sh
(cd "$RUST_TREE/tools/wtime-goose" && cargo build --locked --release)
python3 -B scripts/build.py --target wtime-goose
taskset -c 0 python3 -B scripts/check_goose_workloads.py "$GOOSE_SOURCE" \
  --before "$RUST_TREE/tools/wtime-goose/target/release/wtime-goose" --before-revision "$(git -C "$RUST_TREE" rev-parse HEAD)" \
  --host build/wtime-goose --revision "$(git rev-parse HEAD)" \
  --warmups 1 --rounds 8 --report build/paired-hosts.json
```

Each round runs both hosts on the same module. The reference goes first in
the first measured pair, then the order flips each round. Warmups also check
outputs but contribute no samples. Each call starts a new process. A failure
stops the run before the report is written. Use a fresh report path per run.

The console shows wall medians and ranges, the median of the individual
host/reference ratios (below 1 is faster), and the number of faster pairs.
The JSON keeps the candidate's existing `samples` array. The same index in
`before_samples` and `wall_ratios` identifies its paired observation.
Revision labels are supplied by the caller. Check both worktrees and record
the toolchains alongside the binary hashes. One pinned CPU measures serial
behavior. Repeat with a shared multi-CPU affinity to assess parallel startup.
These cases cover the direct host only.

See the [development guide](development.md#comparing-performance) for CLI and interpreter comparisons and [Pen profiling](development.md#profiling-a-pen-game-on-linux-x64) for application measurements.

## Measurements before the Goose rewrite

The results up to v0.16.0 cover the removed Rust implementation. They remain in the
[v0.16.0 benchmark guide](https://github.com/mewhhaha/wtime/blob/v0.16.0/docs/benchmarks.md).
