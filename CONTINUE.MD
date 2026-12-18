# Continue performance work after v0.18.4

**Start with the two reads of the time step in the x64 ECS loop.** Load it once per iteration, use both lanes for the position update and the low lane for the weighted sum. Then test moving that load outside the loop. Measure each change separately before spending a register on it for the entire loop.

The longer-term opportunity is to schedule independent integer and floating-point work together. The archived backend places three reciprocal multiplies between the field loads and the first packed multiply. The current backend emits the field updates and copy before the hash. This is a more promising direction than adding another pattern specific to one Wasm file.

## What we measured

The reference is [the archived backend at 6946bfe6](https://github.com/mewhhaha/wtime/tree/6946bfe6b63949d66119a1a79d64292728c56496/tools/wtime-aot/src/x64). The current baseline is [v0.18.4](https://github.com/mewhhaha/wtime/releases/tag/v0.18.4), commit `fcbf0e5e`. Use the archive for comparison and design ideas. Keep compiler changes in Goose and the archived toolchain out of CI.

Linux x64, Ryzen 7 7800X3D, native CPU target, execution pinned to CPU 0. Each sample prepared 2,048 entities, warmed up for 20 calls, prepared again and timed 500 calls. Times are microseconds per call. Parentheses show the middle 50% of samples.

| 400 interleaved rounds, thread CPU time | Archived | v0.18.3 | v0.18.4 |
|---|---:|---:|---:|
| Original ECS | 5.29 (5.10–5.40) | 6.81 (6.53–6.87) | 6.08 (5.92–6.18) |
| Parallel compilation fixture | Unmeasured | 6.90 (6.63–6.99) | 6.11 (5.91–6.18) |

The original loop still costs **0.79 µs more per call** than the archive. v0.18.4 closed 47.8% of the previous gap. It takes 14.9% longer than the archive, so a further 13.0% reduction from v0.18.4 would reach parity on this run.

| Separate 120-round repository run, wall time | v0.18.3 | v0.18.4 | Reduction |
|---|---:|---:|---:|
| Original ECS | 6.68 (6.44–7.21) | 6.34 (6.01–7.87) | 5.1% |
| Parallel compilation fixture | 6.82 (6.50–7.12) | 6.27 (5.96–6.56) | 8.0% |

Both fixtures execute single-threaded. The parallel fixture adds unused functions and padding to trigger two compiler workers. Compare like clocks within the same run. In particular, do not combine the older v0.18.2 timing with this table to calculate a speedup.

The two published Linux x64 compilers reproduced the respective timed libraries byte for byte. The original Wasm SHA-256 is `76677ea3ff4f35ff7f19cc08111c972bc3f7ac896d3591de43f18bd4b9d131bc`. The timed return hash is `9f9dd941bb465bbb`. If retained locally, `build/issue25-ecs-v0.18.4.json` contains the samples, disassembly, comparison drivers, hashes and logs. It is an ignored build artifact. The commands below work without it.

## Where the time could still go

| Hot loop, original input | v0.18.3 | v0.18.4 | Archive |
|---|---:|---:|---:|
| Static instructions through the backedge | 86 | 76 | 64 |
| Register copies using `movdqa` | 7 | 1 | 0 |
| In-loop stack floor checks | 3 | 2 | 0 |
| Integer multiply instructions | 6 | 4 | 4 |

These are disassembly counts. A memory operand can still cost a load, a move can disappear in register renaming, and an out-of-order core can overlap work. Confirm a bottleneck by changing one thing and measuring it. Preserve all observable traps even where the archive emitted fewer checks.

### Already implemented in v0.18.3 and v0.18.4

- Keep scalar sums in XMM registers across iterations. Pair adjacent f64 fields, reuse the squared length, and use packed min/max for eligible clamps.
- Forward packed values through stores and small overlapping copies. Use the fixed memory limit for eligible field groups. Consume AVX operands directly and reuse stack checks across consecutive expressions.
- Keep the integer accumulator in a register across eligible inlined helpers. Lower unsigned constant division and remainder using exact reciprocals. Use shift and subtraction for eligible multiplications by `2^k - 1`.

**Regression to avoid.** Applying constant bounds checks to all fixed private memories slowed heapsort by about 1% in a focused retest. Restricting the change to paired fields preserved the ECS win. The other five benchmark libraries then matched v0.18.3 byte for byte. Keep those five in the comparison whenever changing general code generation.

## Experiments in priority order

The effort and potential gains below are estimates for one developer. Percentages refer to v0.18.4 execution time. They overlap, may be zero and should not be added together. A 2% reduction would save about 0.12 µs, or 15% of the measured gap.

### 1. Reuse loop-invariant operands

**Small experiment, half a day to two days, estimated 1–3%.** In [x64_float_expr.goose](src/aot/x64_float_expr.goose), trace `float_sums_enter`, `x64_float_fields`, `x64_float_expr` and `float_sums_exit`. The current loop reads the same f64 global with `movddup` and later `movsd`. First retain the broadcast across the intervening expressions. Verify the low lane survives both the clamp and the sum of squares. Compare against loading the broadcast once before the loop label in [x64_codegen.goose](src/aot/x64_codegen.goose).

- Global 0 is **mutable**. Prove there is no intervening write or call that can change it. For hoisting, prove this for the entire loop, including every backedge. Reject unknown calls, reentry and unsupported control flow. A fresh invocation must see a changed value.
- Reserve the register explicitly. XMM0–3 are helper scratch, XMM4–7 can hold expression inputs, XMM8–9 hold fields and XMM10–15 can carry six sums. A paired sum may free a high-lane register only after proving how it is initialized, read and written back. Fall back if there is no safe register.
- Test hoisting the two clamp constants separately. They currently use RIP-relative memory operands. Two extra live XMM registers could erase the gain. Compare load counts, spills and code size. Start with the one-register time step.
- If register pressure dominates, try a short-lived reuse of the reciprocal constant `0xcccccccd` shared by unsigned division by 5 and remainder by 10. Preserve their different shifts. Check whether extending the integer live range adds a spill or interferes with helper arguments.

### 2. Shorten address and loop-control chains

**One to three days, estimated 1–3%.** Inspect `vs_init` and `vs_step` in [x64_vreg.goose](src/aot/x64_vreg.goose). The loop computes `i << 5`, moves the address to RBX, copies it back to EAX for the loads and again for the store. Track which writes already zero-extend a memory32 address. Try using the pinned base directly, then measure whether keeping the loop limit in a register beats the current comparison against a frame slot.

- Try moving the unsigned continuation test to the bottom with an explicit zero-trip guard. The archive has a conditional backedge. The current loop tests at the top and jumps unconditionally at the bottom. Preserve exit writeback, loop parameters, fuel and cancellation.
- Compare an incrementing byte offset against scaling the index every iteration. Keep the index for the hash. Check i32 wraparound, alignment, memory64 and non-unit strides. An extra induction variable costs a register.
- For provably bounded loops, try one range guard before an unchecked fast path. On guard failure, run the ordinary checked loop from the beginning. An early trap would lose earlier stores. Prove non-overlap across iterations before reordering a copy or starting the next entity's loads. Keep dynamic, imported, shared and host-bound memory on the safe path until separately proven.

### 3. Schedule the hash alongside field arithmetic

**Focused prototype, two to five days, estimated 2–5%.** Start with [x64_numeric.goose](src/aot/x64_numeric.goose) and the fast-call path in `vs_step`. The hash uses `a = i + 7` and `b = (i * 3) / 5` with wrapping i32 arithmetic and unsigned division. The helper computes `((a / 3) * 31 + b % 7) ^ (a % 10)`. Only the final combination with `hash * 31` needs the previous hash.

1. Make a prototype that starts independent reciprocal products for `a / 3`, `a % 10` and `b` earlier. Delay consuming the products while the packed floating-point operations run. Keep the original division correction and operand widths.
2. Move only pure, non-trapping arithmetic across checks. Preserve flags used by pending branches, argument registers, the order of guest stores and every stack or memory trap. In particular the position stores must remain visible if the following copy traps.
3. Compare scheduling alone, register allocation alone and both together. Track cycles, spills, code bytes and compile time. If the CPU already hides these latencies, stop before building a general scheduler.

**Longer-term design, one to three weeks for a bounded prototype.** Represent a short straight-line region as typed operations before emitting bytes. Record definitions, uses, register constraints, flag dependencies, memory effects and trapping operations. Schedule ready operations by longest remaining dependency path, then allocate registers with live intervals and coalesce redundant moves. Compare the resulting schedule with the original and retain the original when pressure or cost rises. Keep compilation deterministic across worker counts and cap the region size.

The archived [loop optimizer and scheduler](https://github.com/mewhhaha/wtime/blob/6946bfe6b63949d66119a1a79d64292728c56496/tools/wtime-aot/src/x64/opt/loop_scalar.rs#L2230-L2241) checked estimated completion time and limited growth in live values. Also inspect [register coalescing](https://github.com/mewhhaha/wtime/blob/6946bfe6b63949d66119a1a79d64292728c56496/tools/wtime-aot/src/x64/regalloc/coalesce.rs). Reuse the principles in Goose. A shared representation could also serve ARM64, with separate register and instruction costs. Its payoff depends on the prototype and its main risks are compilation latency and complexity.

### 4. Investigate remaining checks and wider execution

- **Stack proofs, one to three days, likely a small gain.** The clamp and integer helper still check different reserves. Reuse a dominating successful check only if the effective stack pointer, floor and required depth prove the later check. Account for eliminated pushes, spills and outgoing arguments. Invalidate on calls or control-flow joins without a proof. Never move a potentially failing check ahead of observable guest operations.
- **Remove the last packed copy, hours, likely below 1%.** Try writing the clamp result directly to its destination if the previous value is dead. Ensure the source survives a second read. Only pursue this alongside register allocation work.
- **Two-entity unrolling, several days, uncertain gain.** First interleave two independent field updates with the existing vector width. Only then try wider AVX2 or AVX-512 lanes. Keep the hash recurrence and floating-point sums in their original order. Include odd tails, overlap, short loops, register pressure and CPU frequency effects. Avoid fused multiply-add or reassociation that changes rounding, signed zero or NaN behavior.
- **Improve measurement, about a day.** Add optional thread CPU time and complete memory comparison to the benchmark driver without changing its default output contract. Record all samples and distinguish compiler workers from guest execution threads. This would make the archived comparison easier to repeat on a clean checkout.

## Reproduce and decide

Run from the repository root on Linux x64 with the [pinned toolchain](docs/development.md), GitHub CLI, WABT, a C compiler and an available CPU. The example uses CPU 0 and a fresh directory. Set `GOOSEW` and `WTIME_AOT_BIN` to executable paths. The [CI toolchain](.github/workflows/ci.yml) at v0.18.4 used goosew v2026.6-7 and wtime-aot v0.17.1. Keep the released comparison binary separate from both.

```sh
set -eu
work=$(mktemp -d)
cpu=0
archive=wtime-aot-v0.18.4-x86_64-unknown-linux-gnu.tar.gz
gh release download v0.18.4 --repo mewhhaha/wtime --dir "$work" \
  --pattern "$archive" --pattern SHA256SUMS.txt
(cd "$work" && grep -F "$archive" SHA256SUMS.txt | sha256sum --strict -c -)
tar -xzf "$work/$archive" -C "$work"
python3 -B scripts/build.py --goosew "$GOOSEW" --wtime-aot "$WTIME_AOT_BIN" --target wtime-aot
python3 -B scripts/package_aot.py --compiler build/wtime-aot.host.elf "$work/candidate"
python3 -B scripts/check_main_kernels.py --compiler "$work/candidate" \
  --before "$work/wtime-aot" --backend x64 --target-cpu native --cpu "$cpu" \
  --jobs 2 --rounds 120 --only ecs_kernel ecs_parallel --report "$work/ecs.json"
printf 'Results in %s\n' "$work"
```

For quick iteration use 15–25 rounds. For the final comparison repeat with `--jobs 1`, save a separate report and omit `--only` for the six original kernels. Use `--only ecs_parallel` explicitly when testing worker metadata. The [repository harness](scripts/check_main_kernels.py) measures wall time and checks cold builds, cache reuse and return hashes. It does not produce the thread CPU table above.

```sh
wasm=tests/fixtures/aot/ecs_kernel.wasm
wasm2wat "$wasm" -o "$work/ecs.wat"
for tool in wtime-aot candidate; do
  "$work/$tool" "$wasm" --backend x64 --cdylib --target-cpu native \
    --jobs 1 -o "$work/$tool.so"
  objdump -d -Mintel --no-show-raw-insn "$work/$tool.so" > "$work/$tool.asm"
done
cc -O2 tests/fixtures/aot/benchmark.c -ldl -o "$work/driver"
taskset -c "$cpu" "$work/driver" "$work/candidate.so" 2048 500
```

For counters, run the same pinned driver under `perf stat` with cycles, instructions, branches and branch misses where available. Normalize per entity and account for warmups and startup. Alternate compiler order, record CPU model, target features, revisions, tool hashes, sample counts, median and spread. Keep raw results outside the tracked sources. If comparing with an existing archive library, verify its input, ABI and checksum first. Record missing measurements explicitly.

### Correctness and regression checks

- Compare all 262,144 guest bytes and return values after 1, 37 and 500 calls at 0, 1, 17, 2,048 and 4,096 entities. The normal checksum alone can miss incorrect stores. Include one-past-end traps and recovery separately.
- Extend [check_x64_loops.py](scripts/check_x64_loops.py) for the new proof and its failure cases. Include changed globals, aliases, helper clobbers, unsigned extremes, overlapping copies, the last legal address, partial updates before a trap, NaNs, signed zeros and CPU fallback paths as applicable.
- Compare native and generic builds. Check serial, parallel and incremental compilation. Preserve [ABI 8](docs/wtime-aot/x64-abi.md), public and indirect call paths, fuel, cancellation, trap order and safe fallback behavior. Keep the metadata used by [parallel workers](src/aot/x64_parallel.goose) consistent with locally compiled bodies.

```sh
python3 -B scripts/check_x64_loops.py --compiler "$work/candidate" --bootstrap "$WTIME_AOT_BIN"
python3 -B scripts/check_aot_matrix.py --aot "$work/candidate" --backend x64
python3 -B scripts/check_x64_incremental.py --aot "$work/candidate" --bootstrap "$WTIME_AOT_BIN"
python3 -B scripts/check_x64_sparse.py --aot "$work/candidate" --bootstrap "$WTIME_AOT_BIN"
python3 -B scripts/build.py --goosew "$GOOSEW" --wtime-aot "$WTIME_AOT_BIN" --check-only
python3 -B scripts/test.py --goosew "$GOOSEW" --wtime-aot "$WTIME_AOT_BIN"
```

Keep a change when it preserves results and shows a repeatable gain on the original workload. Investigate regressions in the other kernels. Revert an experiment if the gain disappears under comparable load or comes from changed semantics. When gains flatten, profile again before adding more special cases.

## Beyond ECS

[Issue #25](https://github.com/mewhhaha/wtime/issues/25) covers the entire correctness-checked suite. ECS parity alone cannot close it. These follow-up investigations need fresh measurements on v0.18.4.

| Area | First experiment | Larger opportunity and tradeoff |
|---|---|---|
| Pen | Reprofile the same adapted input and verify frame packet trees with [profile_pen.py](scripts/profile_pen.py). Separate guest time from host work. | Share proofs across calls using explicit summaries of writes, growth and reentry. A stale proof can suppress a required trap. |
| Compiler and caches | Split cold, hit and single-edit times into startup, decoding, validation, hashing, emission and linking. Count reused functions and objects. | Reuse immutable metadata and function-local results across workers. Keep cache identities sensitive to semantic inputs and target flags. |
| Interpreter and startup | Measure short commands separately from steady execution. Profile remaining sparse page lookups, dispatch and allocation. | Batch repeated work only where fuel, cancellation, memory growth and recovery stay exact. Measure peak memory and installed size too. |
| ARM64 | Run the same verified fixtures on native hardware. Compare spills, calls and redundant checks against x64. | Share profitable loop analysis while keeping NEON lowering, calling conventions and scheduling target-specific. |
| CI | Compare the longest dependency chain with total runner time. Separate tool bootstrap, builds, conformance, artifact transfer and native tests. | Reuse verified artifacts only for matching inputs. Keep every check blocking and preserve native Docker smoke tests on both architectures. |

Before claiming a suite-wide win, use [the benchmark guide](docs/benchmarks.md) and [the comparison workflow](docs/development.md#comparing-performance). Record both revisions, commands, identical inputs, verified outputs, cold and incremental builds, execution, memory, artifact sizes, caches, variability, regressions and exclusions in the issue when authorized.
