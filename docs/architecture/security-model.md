# Security & Multi-Tenant Worker Isolation Model

## Scope of the Goose rewrite

The model below describes Rust wtime. Treat it as a reference for the rewrite. The Goose CLI
[`untrusted-worker` profile](../../src/types/features.goose) sets interpreter limits including
10 million fuel, 64 MiB of linear memory per Store and a 32 MiB GC budget. Selecting this profile
does not configure an embedding application or create a process. For mutually hostile tenants,
run each trust domain in a separate, restricted process or container with its own resource limits.
Keep native artifacts and caches under the control of the trusted host.

The Goose compiler accepts `--spectre-mitigations` on x64, ARM64 and C.
The default is off. Rust output and combinations with guard pages or incremental
builds reject the option. The [native comparison](../development.md#native-mitigation-checks)
covers Linux libraries and standalone memory32 and memory64 guests.
For private memory32 scalar operations on x64, the compiler masks the
effective address after a bounds check when a full page is guaranteed.
The ARM64 emitter uses conditional selection and CSDB
for checked indices, with DSB NSH and ISB after range checks and before indirect
dispatch targets. Native library teardown discards private anonymous pages before
unmapping, with explicit clearing if the kernel declines the discard. Generated C
libraries clear the live bytes of memory zero and the context using volatile writes.
Workers release only their own allocations. These changes invalidate prior mitigation
cache entries. Rebuild any previously generated standalone files or copied libraries.
The separate x64 Store profile uses `wtime-run --spectre`. Both standalone
launchers rely on process exit. The tests do not establish hardware-level
isolation, identical instruction selection or support for the ARM64 Store.

On Linux x64 the [Goose protection-key pool](../../src/runtime/protection_keys.goose)
covers private interpreter views and native Store linear memories, including growth.
Required mode rejects unavailable keys. Automatic mode can use the default key.
`with_keyed_worker` requires an exclusive key and joins each native worker before
the Store owner services its callbacks. Host masks are restored around explicit traps
and cooperative suspension, including [fuel polling](../development.md#native-gc-stack-maps-on-linux-x64).

For a linked, idle native Store, `with_native_owner` transfers execution
and callbacks to one joined worker while the main thread waits. Both
threads share the same process, memory and open files. The pool keeps
the lease until the main thread regains control and releases the Store.
A suspended async call must stay on the worker where it began.

On Linux x64, setting `s.native_signal_recovery = true` runs each native Store
segment in a joined Linux task with private signal handlers and an alternate
signal stack. The owner retains its signal dispositions. The
[hardware tests](../../src/test_protection_keys.goose) exercise a protection-key
fault both directly and after a suspended host call. They check the faulting
instruction, host permissions and reuse of the Store. This option is off by default.

The task shares the host address space. The key does not isolate shared memory,
the GC heap, executable code or host resources. The [dd integration check](../../scripts/check_dd_workers.py)
uses a Rust host with Goose-compiled guests and separately replays the pure Wasm
worker on the Goose Store. An additional [snapshot exchange](../../scripts/check_dd_snapshot.py)
passes the pure Wasm worker between dd and the Goose C API. These tests do
not establish isolation of a deployed Goose
host in `dd` or migration of a live Store across arbitrary host threads.

In the Linux x64 Goose embedding, a [native pool](../development.md#native-pool-limits-and-epochs)
can limit Stores, core instances, memories, tables and continuation stacks
on one host thread. Warm heaps and continuation stacks are scrubbed before
reuse. Among linear memories, only private unkeyed reservations can be reused.
Returning one removes access to the entire reservation and discards its
pages. The pool releases the mapping if either operation fails. A separate
[epoch clock](../../src/wasi/store_epoch.goose) lets a host ticker interrupt
registered Stores at different deadlines. Neither facility creates an OS
process boundary or resets an existing guest instance.

Standalone x64 and ARM64 programs consume the launcher's `--time-limit S` and
`--stack-limit-mib N` options so subsequent options such as `--no-clock` take effect.
The launcher must enforce those two limits. Put host options before `--`.
The [comparison](../../scripts/check_aot_profiles.py) tests WASI clock access on both sides
of that argument boundary. Host timing reports on x64 still require a clock.

## 1. Isolation Boundaries

| Boundary | What It Guarantees | What It Does **Not** Guarantee |
| --- | --- | --- |
| **`wtime-runtime::Store`** | Architectural Wasm memory/table/GC/type safety in `#![forbid(unsafe_code)]` Rust, zero external production deps, source-level fuel, cancellation, and explicit `ResourceLimits`. No ambient filesystem, network, or clock access unless linked by the host. | Separate OS virtual address space or CPU transient-execution (Spectre) isolation between mutually hostile tenants in the same process. |
| **`wtime-aot` `WtimeHandle` (`--cdylib`)** | Separate `mmap`'d linear memories, guarded guest stack, tables, globals, and exception slab per handle. | Cross-tenant transient-execution isolation inside one process (unless compiled with `--spectre-mitigations` and paired with strict host policy), or state scrubbing on `wtime_aot_call_reset`. |
| **`wtime-aot-host` (`StoreCdylib`)** | The Engine enforces its Wasm features (including `wasm_custom_page_sizes`) at validation and compilation. Native artifacts require a trusted producer and a compatible Engine (compatibility hash covers ABI, feature policy, fuel, debug info, and Spectre mode). Stores own private memories and GC heaps (Young Nursery + in-place Mark-Sweep Old-Gen + direct-to-old large objects `>= 32 KiB`) and can explicitly share memory. Signal recovery installs `SA_ONSTACK` handlers on a per-thread altstack so guest stack overflow (both OS thread stacks and guarded guest fibers) and fault traps unwind safely with pinned code ranges. Preemption supports fault/poll-based `InterruptHandle`, Engine-wide epoch interruption (`Config::epoch_interruption(true)`, `Engine::increment_epoch()`, `Store::set_epoch_deadline(u64)`), native backedge fuel metering (`Config::consume_fuel(true)`), and cooperative async fuel slicing (`Store::fuel_async_yield_interval` on managed guest fibers via `TypedFunc::call_async`). Opt-in Spectre v1 hardening (`Config::spectre_mitigations(true)`) applies explicit bounds-index clamping and hardware speculation barriers across `StoreCdylib` linear memory, tables, `call_indirect`/`call_ref`, `br_table`, GC arrays, and bulk memory/table helpers. `EnginePool` pooling enforces cross-Store concurrency caps (`total_gc_heaps`, `total_core_instances`, `total_memories`, `total_tables`, `total_stacks`) and reuses zero-scrubbed `PROT_NONE` linear-memory reservations and guard-page-protected fiber stacks. Opt-in x86-64 Linux hardware MPK/PKU (`Enabled::Yes` fail-closed or `Enabled::Auto`) tags private linear memories with per-Store protection keys and restricts `PKRU` during guest execution. | Instruction-level deterministic fuel (available in `wtime-runtime`), a separate OS address space, or cross-tenant CPU microarchitectural/SMT isolation across mutually hostile tenants. |
| **OS process per worker** | Separate virtual address spaces, distinct Linux UIDs, namespaces, Landlock, `seccomp-bpf`, and cgroups v2 limits. | Hardware cache/SMT partitioning across sibling cores on the same physical CPU. |
| **MicroVM per trust domain** (Firecracker / Cloud Hypervisor) | Separate guest kernel + address space + reduced host attack surface. | Physical LLC or SMT partitioning unless SMT is disabled or core scheduling (`PR_SCHED_CORE`) is configured on the host. |

> **Critical lifecycle rule — never pool handles across tenants via `wtime_aot_call_reset`:**
> `wtime_aot_call_reset` invokes the guest module's own `wtime:reset` export. It is **not** a host-enforced tenant memory scrub and does not zero linear memories, extra memories, tables, globals, the exception slab, or the guest stack. Between tenants, always destroy the process or call `wtime_aot_drop` and instantiate a fresh handle.

---

## 2. Opt-In Hardening Controls (Zero Overhead When Off)

### Core Interpreter (`wtime-runtime` / `wtime-cli`)
- **`Config::untrusted_worker()`** (`FeatureSet::untrusted_worker()` + `ResourceLimits::untrusted_worker()`):
  - Disables Wasm `threads` / `SharedMemory` so untrusted modules cannot create concurrent atomic counter-thread timers.
  - Enforces tight per-worker budgets: 16 MiB module cap, 64 MiB linear memory, 32 MiB GC heap, 16 MiB continuations, 65,536 table elements, 1,024 call depth, 16,384 stack height, 10,000,000 default fuel, and `compile_threads = 1`.
  - Leaves all host capabilities (clocks, files, env, network) unlinked by default.
- **CLI**: `wtime-cli --profile untrusted-worker [--fuel N] run module.wasm export`

### Standalone & Goose Host Clock Policy (`wtime-aot` & `wtime-aot-rt`)
Default behavior is unchanged (full nanosecond monotonic and wall clocks for local runs and benchmarking). For untrusted or side-channel-sensitive workers, pass one of:
- **`--no-clock`**:
  - `wasi_snapshot_preview1::clock_time_get` returns WASI `EACCES` (`2`) without writing the output pointer.
  - `env::bench_clock`, `env::gs_os_clock_ns`, and `env::gs_os_time_ns` return `0` without issuing `clock_gettime`.
  - When `--timing-json` is also omitted, standalone `x64`/`aarch64` ELFs emit **zero `clock_gettime` syscalls**, allowing `seccomp-bpf` to deny `clock_gettime` completely; the Goose (`wtime-aot-rt`) runner likewise skips internal `Instant::now()` / `SystemTime::now()` calls when `--timing-json` and `--time-limit` are omitted.
- **`--clock-coarsen-ns N`** (positive integer `N >= 1`, e.g. `1000000` for 1 ms):
  - Truncates all guest-visible timestamps down to multiples of `N` nanoseconds (`t - (t % N)`).
- In Rust embedders using `wtime-aot-rt`, set `goose::Policy::clock` to `ClockPolicy::Deny` or `ClockPolicy::CoarsenNs(n)`.

### Opt-In Spectre v1 Hardening (`wtime-aot --spectre-mitigations` & `wtime-aot-host`)
Default is off (zero performance cost for normal local builds). Passing `--spectre-mitigations` to `wtime-aot` / `wtime-aot build`, or setting `Config::spectre_mitigations(true)` on a `wtime-aot-host::Engine`:
- Binds the flag into all build keys, `x64-inc`/`a64-inc` incremental cache keys, and `Engine::precompile_compatibility_hash()` so hardened and unhardened artifacts never collide and cross-mode deserialization is rejected.
- **`--backend x64`** (`StandaloneExec`, `Cdylib`, and `StoreCdylib`): Disables unchecked guard-page bounds elision (`use_guard_pages = false`) and Stage 2 loop BCE/vectorization, applies branchless Speculative Load Hardening (`cmp + jae + sbb + and`) or `lfence` (`0x0f 0xae 0xe8`) on the in-bounds path after linear memory (`memory32`, `memory64`, extra memories, shared memories), table (`table.get`/`set`), indirect call (`call_indirect`/`call_ref`), `br_table`, GC `array.get`/`set`, and all shared bulk memory/table runtime helper bounds checks (`memory.copy`/`fill`/`init`, extra-memory `copy`/`fill`, `table.init`/`copy`/`grow`/`fill`). On `StandaloneExec` and `Cdylib`, teardown (`wtime_aot_drop` and failing `wtime_aot_new`) also zeroes the private guest stack, committed linear memory, extra memories, active dynamic tables, used exception-slab bytes, mapped GC allocations, and `Ctx` before `munmap`.
- **`--backend aarch64`** (`StandaloneExec`, `Cdylib`, and `StoreCdylib`): Disables unchecked guard-page bounds elision and Stage 2 loop BCE/vectorization, emits branchless `csel + csdb` clamping or `dsb nsh; isb` (`0xd503379f; 0xd5033fdf`) after linear memory, table, indirect call, `br_table`, GC `array.get`/`set`, and all shared bulk memory/table runtime helper checks, and performs full teardown scrubbing on `StandaloneExec` / `Cdylib`.
- **`--backend c`**: Defines `WT_SPECTRE_MITIGATIONS`, inserts `WT_SPEC_BARRIER()` (`lfence` on x86-64, `dsb nsh; isb` on AArch64; fails compilation with `#error` on unsupported architectures) after memory, table, `call_indirect`, and `br_table` checks, and volatile-scrubs committed `mem` and `ctx` before freeing in `wtime_aot_drop` and failing `wtime_aot_new` cleanup.
- **`--backend rust`**: Fails closed (safe `#![forbid(unsafe_code)]` Rust cannot emit hardware speculation barriers; use `--backend x64`, `aarch64`, or `c` when `--spectre-mitigations` is required).

### `wtime-aot-host` Runtime Preemption, Fibers, Signal Stack, Pooling & MPK
- **Altstack signal recovery (`SA_ONSTACK`)**: `wtime-aot-host` registers process-wide signal handlers with `SA_ONSTACK` and provisions a dedicated per-thread signal altstack (`sigaltstack`), allowing host-stack overflow and fiber guard-page `SIGSEGV`/`SIGBUS`, linear-memory guard traps, and fault-based interrupts to unwind cleanly without colliding with an exhausted guest stack (capturing a 1-frame fault-PC-only backtrace on stack-guard overflows).
- **Native backedge fuel & cooperative async slicing**: Enabling `Config::consume_fuel(true)` meters fuel natively on function entry and loop backedges against the single Store-wide `StoreState::fuel` counter (`[store_ptr + STORE_OFF_FUEL]`), sharing budgets and yield slices 1:1 across all module instances in a Store and trapping with `Trap::OutOfFuel` while leaving remaining fuel intact. On managed guest fibers (`TypedFunc::call_async` / `Linker::func_wrap_async`), `Store::fuel_async_yield_interval(Option<u64>)` routes fuel exhaustion through a GC-safe resumable yield hook so even host-call-free native loops cooperatively yield `Poll::Pending` back to the Rust async executor while keeping pre-poll arguments and live WasmGC roots safe across suspension. `CallAsync` is thread-bound (`!Send`), synchronous host callbacks forbid suspension while active, and every fiber clamps its prologue stack floor strictly above its bottom `PROT_NONE` guard page with helper/host-call headroom.
- **Epoch interruption (`Config::epoch_interruption(true)`)**: Active `Store`s register their polled interrupt word and deadline with their `Engine` (and unregister automatically on `Store::drop`). Calling `Engine::increment_epoch()` atomically advances the Engine epoch and immediately arms the interrupt word of every `Store` whose deadline (`Store::set_epoch_deadline(u64)`) has been reached or passed — preempting live native loops with `Trap::Interrupt` and rejecting subsequent entries until a higher deadline is set, with **zero extra instructions** inside native loops.
- **Cross-Store resource pooling (`EnginePool`) & managed guest fibers**: Configuring `InstanceAllocationStrategy::Pooling(PoolingAllocationConfig)` enforces cross-Store concurrency caps (`total_gc_heaps`, `total_core_instances`, `total_memories`, `total_tables`, `total_stacks`) across all Stores sharing an `Engine`, recycles zero-scrubbed `PROT_NONE` linear-memory virtual reservations (up to `max_unused_warm_slots`), and pools guard-page-protected (`PROT_NONE` bottom page) guest fiber stacks (`Config::async_stack_size` / `Config::cont_stack_size`) inside contiguous `FiberStackSlab` arenas scrubbed via `MADV_DONTNEED` / zeroing on return.
- **In-place Mark-Sweep Old-Gen GC, Direct-to-Old Large Objects, & CoW `memfd` Snapshots**: Large host allocations (`>= 32 KiB`) allocate directly into Old Space without inflating the Young Nursery, while Major GC sweeps dead Old objects in place with segregated free-list coalescing and page reclamation (cutting Major GC peak RSS from `2x` toward `~1x`). For `StoreSnapshot` capture, relocation-free leaf objects (primitive arrays, UTF-16 string buffers, pointer-free structs) are partitioned into a dense zero-hole prefix (`StoreSnapshot::cow_prefix_bytes()`) while keeping the `WTSN0001` wire format unchanged; on Linux, eligible prefixes (`>= 64 KiB`, capped at 64 live fds) are backed by a sealed `memfd` mapped `MAP_PRIVATE | MAP_FIXED` into `OLD_A` on restore to share physical pages across isolates with zero relocation faults, and Old Space reclamation/shrink replaces CoW-backed pages via anonymous `MAP_FIXED` mappings (`discard_old_pages` / `shrink_old_space`) so `MADV_DONTNEED` never resurrects stale snapshot bytes.
- **Hardened profiler artifact emission (`perf-<pid>.map` & `jit-<pid>.dump`)**: Both `Config::profiler_perf_map(true)` and Linux `Config::profiler_jitdump(true)` open `/tmp` output files with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, mode `0o600`, strict `is_file && uid == geteuid() && nlink == 1` validation, PID verification across `fork()`, and control-byte sanitization of guest export names.
- **Opt-in x86-64 Linux hardware MPK / PKU isolation**: Enabling `memory_protection_keys(Enabled::Yes)` (fail-closed on unsupported hosts or hardware pkey exhaustion) or `Enabled::Auto` (opportunistic, falling back cleanly to pkey `0` without aliasing another Store's private key on exhaustion) on `Config` or `PoolingAllocationConfig` allocates strictly exclusive kernel protection keys (`SYS_pkey_alloc`, keys `1..=15`) per live Store, tags each Store's private linear memories via `SYS_pkey_mprotect`, restricts the hardware `PKRU` register via `wrpkru` on guest entry to deny all other active Stores' protection keys, and deterministically saves and restores the current host thread's `PKRU` across normal returns, Rust host callbacks, every `CallAsync::poll` / `Drop` context switch, and `siglongjmp` trap unwinds. Warm pooled linear-memory slots reset their key back to `0` before reuse. Note that MPK is intra-process defense-in-depth and does not replace OS-process or microVM isolation for hostile multi-tenancy.

#### Measured `--spectre-mitigations` Overhead (`x86_64`)
Measured on AMD Ryzen 7 7800X3D (Linux `x86_64`, pinned CPU 0, median of 7 alternating rounds, `--cdylib --target-cpu native`, bit-exact checksum parity verified between default and hardened builds):

| Kernel | `x64` Default (ms) | `x64` Spectre (ms) | `x64` Ratio | `c -O2` Default (ms) | `c -O2` Spectre (ms) | `c` Ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `graph_bfs` | `0.0000` | `0.0112` | `703.06x` | `0.0097` | `0.0118` | `1.21x` |
| `parser_hash` | `0.0066` | `0.0604` | `9.17x` | `0.0058` | `0.0594` | `10.17x` |
| `image_filter` | `0.0003` | `0.1586` | `576.81x` | `0.0093` | `0.1585` | `16.96x` |
| `ecs_kernel` | `0.0077` | `0.0792` | `10.32x` | `0.0185` | `0.1222` | `6.59x` |
| `matmul_f64` | `0.0746` | `6.4198` | `86.00x` | `0.1988` | `6.1909` | `31.14x` |
| `heapsort_i32` | `0.0721` | `1.0891` | `15.11x` | `0.1191` | `0.8813` | `7.40x` |
| `dispatch_table` | `0.1782` | `2.0241` | `11.36x` | `0.2442` | `2.0394` | `8.35x` |

**Takeaway:** Pipeline-draining `lfence` on every linear-memory access puts both `x64` and `c` Spectre builds at nearly identical absolute speeds (`~7x–15x` on mixed/dispatch kernels; `~31x–86x` on tight FP memory loops like `matmul_f64`; `graph_bfs` and `image_filter` show higher `x64` ratios because default `x64` applies Stage 2 inlining and AVX2 blur/sum vectorization that Spectre mode disables). For multi-tenant worker platforms, isolating tenants in separate OS processes or microVMs lets workers run fast unmitigated builds without sharing a host address space; reserve `--spectre-mitigations` for defense-in-depth when untrusted handles share an address space with sensitive host or peer state.

---

## 3. Exact Linux `seccomp-bpf` Syscall Allowlists for `wtime-aot`

Because standalone `--backend x64` and `--backend aarch64` ELFs have zero `libc` / `DT_NEEDED` dependencies, a worker platform can apply a minimal `seccomp-bpf` allowlist for the worker process. If you install the filter **before** `execve` (the normal launcher pattern), also allow `execve` (`59` on `x86_64`, `221` on `aarch64`) — or `execveat` (`322` / `281`) — for the initial launch:

### Minimal Compute-Only Standalone Worker (`--no-clock`, no `--allow-files`, no `--timing-json`)
| Architecture | Post-exec Runtime Syscalls (Name / Number) |
| --- | --- |
| **`x86_64`** | `read` (0), `write` (1), `mmap` (9), `mprotect` (10), `munmap` (11), `rt_sigaction` (13), `rt_sigreturn` (15), `exit_group` (231) — **8 syscalls** *(+ `execve` 59 if filter is installed before exec)* |
| **`aarch64`** | `read` (63), `write` (64), `exit_group` (94), `rt_sigaction` (134), `munmap` (215), `mmap` (222), `mprotect` (226) — **7 syscalls** *(plus `rt_sigreturn` 139 if a guard-page signal returns, and `execve` 221 if filter is installed before exec)* |

*(Add `clock_gettime` (`228` on x86-64 / `113` on AArch64) if clocks or `--timing-json` are enabled. Add `openat`, `openat2`, `close`, `fstat`, `getcwd`, `readlinkat` only when `--allow-files` or `--timing-json` is granted.)*

### In-Process `Cdylib` (`.so`) Runtime Syscalls
| Architecture | Required Syscalls |
| --- | --- |
| **`x86_64`** | `mmap` (9), `mprotect` (10), `munmap` (11) — **3 syscalls** |
| **`aarch64`** | `munmap` (215), `mmap` (222), `mprotect` (226) — **3 syscalls** |

---

## 4. Recommended Multi-Tenant Platform Deployment

1. **Process-per-worker Linux baseline**:
   - Run one OS process and distinct UID per tenant; never share writable AOT cache directories or tenant-specific `.so` mappings across tenants.
   - Isolate AOT compilation (`wtime-aot build`, including any PGO `--train` runs) in a separate sandboxed compiler service with per-tenant cache directories.
   - Enforce Linux namespaces (mount/pid/net/user + `hidepid` `/proc`), Landlock, `seccomp-bpf` (using the tables above), and cgroups v2 (CPU/RAM/PIDs/I/O) alongside `wtime` fuel/memory limits.
   - Pass `--no-clock` or `--clock-coarsen-ns` (or withhold clock imports in `wtime-runtime`) unless high-precision timing is required.
2. **Hostile multi-tenancy / high-value secrets**:
   - Run each tenant or trust domain inside a **microVM** (Firecracker or Cloud Hypervisor).
   - **Disable SMT** on multi-tenant worker hosts (strongest defense against sibling-core L1/BTB/MDS leakage), or configure Linux core scheduling (`PR_SCHED_CORE`) with per-tenant cookies where partial SMT isolation fits the threat model.
   - Enable `PR_SET_SPECULATION_CTRL` and keep host CPU microcode and kernel mitigations current.
