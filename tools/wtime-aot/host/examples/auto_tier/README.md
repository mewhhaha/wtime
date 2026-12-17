# Automatic tiering experiment

The Linux x86-64 host compiles a counting baseline, runs it while a
worker optimizes frequently called functions, then installs the results on the guest
thread. It needs no profile file. It requires executable memfds and a mounted
`/proc`.

## Use with Pen

Use a Pen development build with tiering support (commit `6a8c5af` or later).
From the extracted Linux x86-64 wtime-aot v0.16.0 archive, run

```sh
export PEN_WTIME_AOT_BIN="$PWD/wtime-aot"
export PEN_WTIME_AOT_TIER_LIB="$PWD/libwtime_tier.so"
export PEN_WTIME_AOT_TIER_TRACE=1
```

Then run Pen from the game checkout. Keep the regular compiler available
for modules that cannot tier. To build the plugin from source instead,
run these commands at the Wtime repository root.

```sh
cargo build --locked --release --manifest-path tools/wtime-aot/host/Cargo.toml --example wtime_tier
export PEN_WTIME_AOT_TIER_LIB="$PWD/tools/wtime-aot/host/target/release/examples/libwtime_tier.so"
export PEN_WTIME_AOT_TIER_TRACE=1
# Run from the game checkout with the updated Pen executable.
```

The path selects trusted native code. Set it in the launch environment and
never take it from a game. Unset both variables for the regular cached path.
Use `PEN_WTIME_AOT_BASELINE=1` separately to cache a plain baseline image.
The tiering option conflicts with a prebuilt `PEN_WTIME_AOT_SO` or forced
baseline. Pen's engine and ABI eligibility checks still apply.

The plugin validates and compiles the adapted module in the Pen process.
It returns a sealed anonymous ELF file. Pen loads its normal ABI 8 symbols
and checks imports. Each instance gets a separate session. The plugin
retains the original plan until the module unloads. This path recompiles
the counting baseline on each load and does not populate Pen's disk cache. It uses
a cooperative initial compile deadline. Use the regular compiler process
when a hard build timeout or a persistent cache is important.

Pen enters a game's `main` once. Each synchronous import and each successful
export return contributes one tick. Every fourth tick Pen checks for work.
With tracing enabled, a baseline line reports ELF bytes and each publication
reports its tick, new function count and page-rounded mapping bytes.
Only a clean admission rejection selects the regular compiler. A failed
promotion stops further attempts for that instance and leaves the existing
code callable. The host joins remaining compilation before unloading code,
so closing a game can wait for an outstanding batch.

### Reuse previously hot functions

With the plugin or runner built from this checkout, set a private cache
directory before launching the process. This option is off by default.

```sh
export WTIME_AOT_TIER_CACHE="$HOME/.cache/wtime/tier"
export WTIME_AOT_TIMINGS=1  # optional, reports restored function counts
```

The first poll starts a worker that checks for optimized bodies from a
previous run of the same Wasm bytes, compiler build, CPU features and ABI
layout. The worker links these bodies against the new instance. The guest
thread installs them as a batch at a later poll. Counters stay active during
the lookup. New hot functions can still trigger further batches. A miss or
damaged file leaves ordinary counter-based promotion active.

The cache holds native code and relocation data. Only use a trusted directory
that other users and guests cannot write. Guest memory, addresses and globals
are never saved. A cold run pays for hashing and writing the cache. A warm
run may map functions that the current workload never calls. Concurrent
writers can replace each other's profiles. Unset `WTIME_AOT_TIER_CACHE` to
disable reuse, or remove the directory between runs to reset the profile.

### Reproduce a gameplay check

The Linux smoke test accepts an existing Wasm file, assets and a Pen input
script. It uses private data and cache directories, checks that the full and
tiered runs each completed the requested frames, requires at least one
promotion, and compares every input and frame-packet hash. Use a fixed
simulation rate and a deterministic script with no external saves.
For example, with adjacent Pen and Gdev checkouts, from Wtime run

```sh
export PEN_WTIME_AOT_BIN="$PWD/tools/wtime-aot/target/release/wtime-aot"
cargo build --release --locked --manifest-path tools/wtime-aot/Cargo.toml --bin wtime-aot
steps=$(mktemp)
sed '/^#/d; /^save=/d; /^quit/d' ../gdev/tests/tutorial.steps >"$steps"
echo 'wait=200' >>"$steps"
tools/wtime-aot/host/examples/auto_tier/check_pen.sh \
  ../pen/target/release/pen ../gdev/.pen/runtime/game.wasm \
  ../gdev/src/assets "$steps" 1200
```

The test prints the directory containing both logs, screenshots and traces.
Equality of packet hashes does not establish pixel equality or cover all
game states. The frame loop includes rendering and scheduling. Use separate
CPU measurements when comparing guest execution.

## Standalone benchmark

From the repository root, compare the same input and call count across modes.

```sh
cargo build --release --locked --manifest-path tools/wtime-aot/host/Cargo.toml --example auto_tier
runner=tools/wtime-aot/host/target/release/examples/auto_tier
for mode in baseline auto full; do
  "$runner" "$mode" tools/wtime-aot/fixtures/image_filter.wasm 4096 18000 1
done
```

The last three arguments are the guest input, number of calls, and foreground
compiler jobs. Numeric inputs call `prepare(n)` once and then repeat `run(n)`.
For a Gdev module exporting the Squid route kernel, use
`"$runner" auto game.wasm routes 4800 8`. This prepares one scene with a box
and sends eight route queries per call. The workload covers the kernel and
packet transport. It excludes rendering, frame scheduling and host callbacks.

- Compare `hash` across modes. It includes every run result or each route
  packet's contents.
- `startup_ns` measures wall time from compilation through instantiation.
  `first_ns` includes preparation and the first result. `total_ns` runs through
  the final result and excludes shutdown. All exclude input file I/O.
- `switch` and `last_switch` count completed runs before the first and last
  promotions. Zero means no switch. `ready_ns` is wall time from the start
  through the first switch. `batches` and `hot` count installed batches and
  functions. `compile_ns` and `load_ns` sum the worker's compilation and
  mapping times for those batches. With caching, `compile_ns` includes
  restoration or cache writes for successful batches. An unsuccessful
  initial lookup contributes to elapsed time only. `bytes` is the original ELF size and
  `patch_bytes` is the page-rounded length of all installed mappings.
- `tail_cpu_ns` is average foreground thread CPU time per run over the last
  half. Only interpret it as promoted throughput if the final switch happened
  by halfway. Use several interleaved runs and compare medians.

## Dispatch and lifetime

Baseline entry points read an instance-local dispatch table. Empty slots run
the original body and count entries. At four entries, a function signals the
host. Every four runs the benchmark polls for a completed batch or new work.
A signal triggers one scan for hot functions that still have empty slots.
Grouping callers with their helpers lets the optimizer inline small leaf
functions. Within a batch, a helper can read the same instance's linear
memory. Its loads and bounds checks stay on the original control paths,
so writes and memory growth remain visible. Inlining can increase the
size of a promotion batch. A threshold crossing during compilation stays
pending for the next batch.

A background worker compiles the selected functions from the validated module.
Large batches can use up to four threads within the configured job count.
It links them against the resident helpers and constants. Direct calls can
target optimized code in the same batch or in a previously installed batch
within reach. Calls through Wasm tables and calls to unpromoted or distant
functions still use stable baseline entries. Later batches can therefore
promote new callees without changing running code.

Each batch gets a fresh writable mapping within reach of x64 relative calls.
The linker checks each displacement. The worker makes data read-only and
code read-execute before handing ownership to the guest thread. That thread
publishes dispatch entries between calls or while all guest frames are
suspended in a synchronous host import. It finishes publication before invoking
host code that can reenter the guest. Existing frames return through their
original mappings. The session keeps all mappings until guest destruction.
The worker never accesses live instance memory. The original
library owns the handle, memory, globals and destruction throughout.

## Scope and costs

- This example needs a single guest thread, scalar globals, at most one
  non-shared memory32 and no dynamic tables, GC, exceptions or continuations.
  The standalone benchmark supplies no callbacks. Its imports trap if reached.
- Each function is promoted at most once. A loop inside a single long call
  without callbacks cannot trigger a switch. Promotions only affect subsequent entries.
- The host retains validation and link metadata, plus two 8-byte slots per
  definition and a pending flag. During a promotion the worker also holds
  a snapshot of installed addresses (8 bytes per definition). Optimized code
  adds to the resident baseline. The original compiler budget applies across
  batches.
- Mapping or linking errors fail the benchmark before publication. Shutdown
  joins any outstanding worker. Timing excludes that join.
- The layout and relocation metadata are private to the paired compiler and
  host. The exported ABI 8 interface stays unchanged.

Run the live-state, trap, callback reentry, shutdown and repeated promotion tests with
`cargo test --locked --manifest-path tools/wtime-aot/host/Cargo.toml --example auto_tier`.

## Register reuse and projected lowering

The [compiler comparison](../../../../../docs/benchmarks.md#register-reuse-and-projected-lowering)
uses the updated emitter from the previous v0.11.0 comparison as its starting
point. The same 1,200-frame tutorial ran with eight compiler jobs. The
diagnostic adapter measured guest-thread CPU across three interleaved pairs
for baseline and seven for automatic tiering. Image size includes patches.

| Mode | Guest CPU before, ms (range) | Guest CPU after, ms (range) | Image, MiB |
| --- | ---: | ---: | ---: |
| Baseline | 486 (368–545) | 479 (468–540) | 15.13 → 14.84 |
| Automatic | 273 (228–344) | 261 (217–349) | 19.00 → 18.70 |

All 20 traces matched. The actual plugin also matched the fully optimized
v0.11.0 compiler on every frame. Median guest CPU decreased slightly, but
variation between runs was larger than the difference. On the route workload,
nine interleaved pairs per mode produced the same checksum
(`fd144fdb3d3718e0`). Median CPU per batch over the last 1,200 of 2,400
batches went from 256.5 to 252.3 µs in baseline mode and from 104.0 to
104.2 µs in automatic mode.

## Comparison with v0.11.0

The smaller baseline and direct calls between batches were measured on
the original 1,200-frame Gdev tutorial identified below. Each row is the
median of three interleaved runs on a loaded Linux x64 host with eight
compiler jobs. The diagnostic adapter measured guest-thread CPU between
callbacks, excluding host work, rendering and background compilation. Image
size includes the initial ELF and installed page-rounded patches.

| Mode | Guest CPU, ms (range) | Image, MiB |
| --- | ---: | ---: |
| v0.11.0 baseline | 606 (580–641) | 17.06 |
| Updated baseline | 554 (508–663) | 15.13 |
| v0.11.0 automatic | 327 (324–370) | 20.92 |
| Updated automatic | 325 (294–446) | 19.00 |

All twelve traces matched. A separate run with the actual plugin also
matched the v0.11.0 fully optimized compiler on every frame. Image savings
were consistent. The CPU ranges overlap, so these runs do not establish an
improvement in tiered gameplay throughput.

On the route module identified below, seven interleaved runs per mode
used `routes 2400 8` with the native ISA. All returned checksum
`fd144fdb3d3718e0`. Median guest-thread CPU per batch over the last
1,200 batches fell from 288.6 to 260.5 µs for baseline execution.
Automatic mode stayed close to 103 µs (103.4 to 103.6 µs). Most of the
runtime savings apply before hot code takes over.

## Earlier Pen tutorial results, December 12, 2026

On Linux x64, three interleaved runs per mode replayed the same 1,200-frame
Gdev tutorial at 1920×1080 with a fixed 60 Hz simulation. All nine input
and output packet traces matched. Pen was built with Rust 1.99.0. The regular
path used the released v0.10.0 compiler with an empty cache each time.
Automatic mode used the in-process plugin with eight foreground jobs.
The earlier plugin used a single background compiler thread and separate
stack slots for short-lived locals.

| Mode | Median cold module ready (range) | Largest batch installed at median tick | Median ELF + patches |
| --- | ---: | ---: | ---: |
| Full | 2,290 ms (1,739–3,748) | n/a | 10.89 MiB |
| Earlier plugin | 184 ms (145–325) | 612 | 21.51 MiB |
| Parallel batches and reused slots | 184 ms (120–266) | 280 | 20.92 MiB |

Pen's readiness timer includes compiler invocation and library loading.
The 12.4× cold ratio varied with heavy machine load. One cached full load
took 61 ms. A separate check on a second Gdev build took 596 ms cold for
full and 75 ms for tiering. All 1,200 packets matched on that build, too.
Image sizes exclude retained compiler metadata, the compiler itself and
guest memory. Slot reuse reduced the first tiered ELF by 675,840 bytes.
Each original-game tiered run installed 832 functions.

In a separate diagnostic host adapter, three interleaved runs per mode
measured guest-thread CPU between host callbacks. The median tutorial
used 353 ms with the earlier tier compiler, 329 ms with the updated one
and 269 ms with full optimization. This excludes polling, callback bodies,
background compilation and rendering. The final 100 intervals varied
enough that they do not establish equal steady-state performance.
The cached fully optimized compiler remains the default in Pen.

The original game SHA-256 was
`1112cfcb755f908bcc7827d663cc96642286e755cabc981c9e8e35ff1b734e45`.
The second game was
`0f2fa2693482a2d18f3a9f074119640f8c46a8f187bcb56b0a0ba0916adbbd49`.
The shared tutorial trace SHA-256 was
`7f7cce7d940955388b4c63837f7e380e36b745fd5323c0b8e4d8a12b9d58601c`.

## Earlier Gdev route benchmark

Medians from nine interleaved runs per mode on a shared Ryzen 7 7800X3D,
Linux x64, CPUs 0–7, Rust 1.99.0 release build, native ISA, eight foreground
jobs and 4,800 batches. The 8,541,042-byte game module had SHA-256
`c6464f207819223700b3259e19c0d4c97071d07d9f5f95606d3bd79fccd37534`.
Every run returned checksum `0b40b0200b3141c0`. The two-library row uses
the earlier prototype, which rebuilt a complete ELF for one promotion.

| Mode | First result, wall | Last half, CPU per batch | Total wall | ELF and patches | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline | 188 ms | 291 µs | 2,259 ms | 17.75 MiB | 105 MiB |
| Previous two-library prototype | 196 ms | 101 µs | 883 ms | 35.59 MiB | 105 MiB |
| Automatic dispatch | 186 ms | 105 µs | 915 ms | 17.98 MiB | 107 MiB |
| Fully optimized | 1,440 ms | 98 µs | 2,123 ms | 10.95 MiB | 408 MiB |

The worker promoted 46 of 3,707 functions in one batch. The additional
mapping was 56 KiB. Median compilation plus loading fell from 59.5 ms to
32.5 ms, and the switch moved from 132 to 56 completed batches. The new
entry checks and counters also increased the first ELF by 116 KiB compared
with the previous prototype. Total code and data image size fell by 49%.
Peak process memory stayed similar. It includes compiler memory, and only
touched pages contribute to resident size.

The warmed route workload used about 4% more CPU time per batch than the
previous prototype. Wall times varied with host load. For example, the
first automatic result took 153–344 ms. These measurements cover a fixed
route workload. The host tests exercise a second promotion while preserving
state and pending requests.
