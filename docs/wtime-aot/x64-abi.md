# `wtime-aot --backend x64` Architecture & wtime-aot cdylib ABI 8 Contract

This document specifies the target envelope, admission rules, internal ABI,
runtime stack/memory model, and security/CET guarantees of `wtime-aot`'s
direct Linux x86-64 backend (`--backend x64`, emitting both `--cdylib`
shared libraries and standalone static Linux x86-64 `ET_EXEC` executables).

## 1. Target Platform & ISA Policy

- **Supported target**: **Linux x86-64 SysV LP64 only**
  (`target_os = "linux"`, `target_arch = "x86_64"`, `target_pointer_width = "64"`;
  Linux x32 ILP32 is explicitly excluded).
- **Direct code generation**
  - The [Goose compiler](../../src/wtime_aot.goose) uses the in-tree decoder
    and validator. The x64 backend emits ELF directly without invoking a
    separate assembler or linker.
  - Emitted ELF64 `.so` shared libraries and standalone static ELF64 `ET_EXEC`
    executables have zero `DT_NEEDED`, zero `PT_INTERP`, zero dynamic
    relocations, and zero `libc` dependency (direct Linux x86-64 syscalls).
- **Required baseline ISA**: x86-64-v2 — SSE2 + SSSE3 (`pshufb`, `pabs*`,
  `pmaddubsw`, `pmulhrsw`) + SSE4.1 (`round*`, `pextr*`/`pinsr*`, `pmovsx*`/
  `pmovzx*`, `pmulld`, `pmin*`/`pmax*`, `ptest`, `pcmpeqq`) + SSE4.2 (`pcmpgtq`)
  + POPCNT.
- **Optional ISA profiles** are selected once for each compilation.
  - `generic` and `x86-64-v2` use the baseline. Leading and trailing zero
    counts use `bsr` or `bsf` with a conditional move for zero input.
  - `x86-64-v3` adds LZCNT, BMI1, BMI2 and AVX2. The Goose register emitter
    uses `lzcnt`, `tzcnt`, variable `shlx`, `shrx`, `sarx`, immediate
    `rorx` and VEX-encoded 128-bit bit selection.
  - `x86-64-v4` also requires AVX512F, DQ, BW and VL. The register emitter
    uses `vpternlogd` for vector bit selection.
  - The [resolver](../../src/aot/cache.goose) maps Intel aliases and
    `znver<N>` to these profiles. The launcher supplies Linux feature flags
    for `native`. Aliases of the same profile share a build cache key.
- **Runtime checks** apply to standalone executables and Library Protocol
  constructors. Both check CPUID and require OSXSAVE, AVX and enabled
  vector state in XCR0 for v3 and v4. The v3 mask is `0x06` and the v4
  mask is `0xe6`. Incompatible libraries return a null handle with trap 22.
  Before a top-level guest stack switch the library also checks the
  calling thread with `rdsspq` and reports the same trap when a hardware
  shadow stack is active.

## 2. Admission Contract & Compiler Caps

The CLI bounds x64 input files at 64 MiB and checks the deadline while
reading in 1 MiB chunks. The compiler validates Wasm before applying the
[native module and entry checks](../../src/aot/options.goose).
The [Store compiler](../../src/aot/store_compile.goose) checks its own limits.
The validator accepts a broader set of modules than a given target can compile.

For `memory.copy`, [the generated code](../../src/aot/x64_codegen.goose)
checks both ranges even for zero-length copies. The [copy helper](../../src/aot/x64_asm.goose)
copies backward only when the destination starts strictly inside the source
range. Disjoint copies use forward byte moves in either address order.

Admitted constructs:
- Plain final function types (no GC subtypes or descriptors), including typed
  non-nullable `(ref $t)` and nullable `(ref null $t)` function references.
- `0..=65` non-shared Wasm32 or `memory64` linear memories with standard 64 KiB
  pages (memory 0 pinned in `R14`/`R13`, up to 64 extra memories backed by
  per-memory descriptors in `Ctx` with zero overhead when unused; Wasm32
  `max <= 65_536`; `memory64` validated up to `2^48` pages and bounded at
  runtime by `mem_limit_pages` / 8 GiB default reservation ceiling in
  `--cdylib` and 256 GiB `MAP_NORESERVE` default ceiling in standalone
  `ET_EXEC` executables).
- 32-bit and 64-bit (`table64`) tables with optional explicit table initializers
  (`0x40 0x00`): static nullable/typed `funcref` tables (`min <= 1_048_576`,
  aggregate `<= 2_097_152` slots, zero-overhead `.rodata` `ci_tables` when
  unmodified), fixed inline mutable nullable `externref`/`exnref` tables
  (`min == max <= 65_536`), AND dynamic growable/mutable `funcref`/`(ref $t)`/
  `externref`/`exnref` tables (`<= 131_072` slots per table, demand-paged `mmap`
  backing with dynamic `call_indirect` / `return_call_indirect` / `call_indirect`
  inside `try_table`, `table.get`/`set`, `table.size`/`grow`/`fill`/`copy`/
  `init`, `elem.drop`, `ref.func`, `ref.null`).
- Active, passive, and declarative data & element segments (`memory.init`,
  `data.drop`, `table.init`, `elem.drop`, `DataCountSection`) targeting memory
  `0` or extra memories `1..=64` (and 32-bit or 64-bit tables) with constant
  `i32` or `i64` (`memory64`/`table64`) offsets.
- Plain function imports with wtime-aot cdylib ABI-compatible signatures (for
  `--cdylib`) or direct-syscall WASI Preview 1 / Goose (`goose::*`
  including pure-assembly Ryū shortest round-trip `print_f64`/`print_f32`/
  `format_f64`/`format_f32`) / standalone Goose compiler OS & search imports
  (`env::gs_os_{arg_count,arg,getenv,file_exists,is_dir,read_file,write_file,
  append_file,resource_dir,realpath}`, `env::gs_find_{any,pair}`, `goose.reserve`
  callbacks, and sandbox CLI flags `--allow-files`, `--allow-env`,
  `--allow-fork`, `--output-limit`, `--memory-limit-pages`, `--timing-json`, `--time-limit`,
  `--stack-limit-mib`, `--` enforced via `openat2` + `RESOLVE_BENEATH` +
  `O_NOFOLLOW`) / benchmark `env::{bench_input, bench_input_f64}` imports (for
  standalone static `ET_EXEC` executables), and globals of `i32`, `i64`, `f32`,
  `f64`, `v128`, or nullable/non-nullable `funcref`/`(ref $t)`/`externref`/`exnref`.

`env::gs_os_realpath` takes a Goose input path slice and writable output
slice. It returns the byte length of the absolute path without a terminator.
It returns `-1` for inaccessible paths or insufficient capacity. The
standalone runtime opens the path beneath a filesystem grant before obtaining
its canonical name.
- MVP opcodes, saturating float-to-int truncations, full bulk memory & table
  ops (`memory.init`, `data.drop`, `memory.copy` including cross-memory,
  `memory.fill`, `table.init`, `elem.drop`, `table.copy` including 64↔32 mixed
  table copies, `table.grow`, `table.size`, `table.fill`, `ref.func`, `ref.null`,
  `ref.is_null`), `function-references` (`call_ref`, `return_call_ref`,
  `call_ref` inside `try_table`, `ref.as_non_null`, `br_on_null`,
  `br_on_non_null`, with null traps mapping to `TRAP_INDIRECT_CALL (4)`),
  `memory64` 64-bit addressing (with 1-branch wrap-proof bounds checks when
  `end_off <= mem_min_bytes`) and `table64` 64-bit table indexing/bounds checks,
  `wide-arithmetic` (`i64.add128`, `i64.sub128`, `i64.mul_wide_s`,
  `i64.mul_wide_u`), `exception_handling` (`TagSection`, `try_table` with
  `catch`/`catch_ref`/`catch_all`/`catch_all_ref`, `throw`, `throw_ref`, `exnref`
  backed by a demand-paged 4 MiB RW exception slab; guest-only
  `INTERNAL_EXN_SIGNAL (0xff)` maps to `TRAP_UNREACHABLE (1)` at outer cdylib
  ABI 8 boundaries so external trap codes `1..=22` remain unchanged, and
  `throw_ref(null)` traps with `TRAP_INDIRECT_CALL (4)` matching
  `TrapCode::NullReference`), `tail_call` (`return_call` / `return_call_indirect`
  / `return_call_ref` with overflow return-buffer forwarding). Standalone
  targets reuse the caller frame when `callee_arg_stack <= caller_param_stack`.
  On x86-64 and AArch64, Store ABI 3 also reuses it across instances and
  growing signatures. The caller places overflow tail arguments in a
  Store-owned buffer. The callee consumes them before its first call or GC
  safepoint. Suspended ordinary callers recover their instance context when
  control returns. Regenerate ABI 2 Store native images from their Wasm.
  On x86-64, GC-enabled Store images set descriptor version bit 31 to require
  compact safepoint support and bit 29 to require callee-saved GC register
  safepoint unwinding (`STORE_COMPACT_SAFEPOINTS_V2` / `STORE_WIDE_SAFEPOINTS_V2`,
  packing 5-bit live and prologue-pushed masks for `[Rbx, Rbp, R12, R13, R14]`,
  with `HELPER_GC_COLLECT` and host trampolines pushing those 5 registers in
  canonical order immediately below the return address). On x86-64 and AArch64,
  GC-enabled Store images also set descriptor version bit 30 to require the
  extended `OFF_STORE_CANON_MAP` table (`[global_cid..., (global_cid << 3) | kind_bits...]`),
  allowing direct pre-shifted GC object header writes and final-type checks. A
  supporting host also loads ordinary ABI 3 images. Older hosts reject unknown
  capability bits before registering native code. The collector binary-searches
  the mapped return PCs and visits the root stream and live callee-saved slots
  for each live frame. Large frames and root counts use the full-width format.
  The backends also support all 236 fixed-width 128-bit Wasm SIMD opcodes (`0xfd00..=0xfdff`),
  and all 20 `relaxed_simd` opcodes (`0xfd 0x100..=0xfd 0x113`, bit-exact with
  `wtime-runtime`) — mirrored with multi-core parallel compilation (`--jobs`),
  constant rematerialization, 2-pass hot-fallthrough trace layout, vote-counted
  coalescing, and full NEON + bulk memory/table + `table64` +
  `function-references` + `tail_call` + `wide-arithmetic` + `multi-memory` +
  `exception_handling` parity on `--backend aarch64` (verified on native
  `ubuntu-24.04-arm` hardware in CI).

Unsupported modules are rejected cleanly before codegen with CLI exit code `4`
(`X64_ADMISSION_REJECTED_EXIT_CODE`), distinct from exit code `1` for I/O,
budget/deadline, or internal errors. Compiler bounds enforce `MAX_EXPORTS = 65_536`,
`MAX_GLOBALS = 65_536`, `MAX_CTX_BYTES = 16 MiB`, `MAX_BLOCKS_PER_FN = 262_144`,
`MAX_IR_VALS_PER_FN = 1_000_000`, `MAX_LIVENESS_BYTES = 16 MiB` per function /
`256 MiB` concurrent across workers, `MAX_TOTAL_CODE_BYTES = 512 MiB`,
`MAX_TOTAL_RODATA_BYTES = 128 MiB`, and full IR + register-allocation
verification (`verify: true` by default in `X64CompileOptions::default()`,
direct single-shot `wtime-aot --backend x64 --cdylib module.wasm -o out.so`,
and debug builds; deliberately disabled by default in release cached
`wtime-aot build --cache` invocations unless `WTIME_AOT_VERIFY=1` or `true` is
set, which binds its own cache key so unverified hits never bypass verification;
individual tests use `X64CompileOptions::default()` unless explicitly exercising
the cached CLI default or setting `verify: false`). - Cached `build --cache` invocations also maintain a Merkle-verified
  per-function incremental cache (`<cache>/x64-inc/`, with compact `.delta`
  sidecars that avoid rewriting the full base `.bin` on small edits) and
  companion `.vidx` incremental validation index (plus `<cache>/a64-inc/` for
  `--backend aarch64`) that preserves bit-for-bit ELF parity with cold builds,
  plus parallel 256 KiB Merkle payload digests for artifact sidecars.

### Baseline compilation

The [Goose compiler](../development.md#automatic-optimization) uses one automatic policy and accepts `--baseline` as a compatibility spelling.

- `module::needs_admission` controls both the projection and the admission
  scan. Keep operations that contribute target checks, resource charges,
  memory effects, global access counts, or indirect call metadata.
- Workers can record compact operations as each instruction passes validation.
  Emission waits for successful validation and admission of the entire module.
  If direct emission cannot handle a function, discard its private assembly
  and lower the complete body through SSA.
- A baseline function can save one frequently used scalar local across calls
  in `Rbx` when it is free, or in `R12` when no global occupies it. Restore the
  incoming register on both normal and trap exits. Spill pending arguments
  before earlier argument moves can overwrite them. Consume consecutive
  result assignments in Wasm stack order, including repeated destinations.
- A load or store can reuse a previous bounds check on the same local for a
  smaller or equal end offset. A local write invalidates that proof. Loop
  headers, else arms and block ends invalidate all such proofs. Guarded
  memory32 accesses follow the same trap contract as optimized code.

## 3. Runtime Stack, Memory & wtime-aot cdylib ABI 8 Contract

### Register Convention
- Pinned: `Rsp` (16-byte aligned guest stack), `R15` (`Ctx*`), `R14` (`mem_base`,
  `NULL` for 0-capacity memories), `R13` (`mem_len`), `R12` (optional hottest
  mutable `i32`/`i64` global, synced at every C/host boundary). Optimized leaf
  functions in modules without linear memory may save and reuse `R14`.
- Scratch: `R11` / `Xmm15` (trap code `R11d = 0 | 1..22`, cycle break),
  `R10` / `Xmm14` (secondary scratch).
- Allocatable: GP `Rax, Rcx, Rdx, Rsi, Rdi, R8, R9` (caller-saved) + `Rbx, Rbp`
  (callee-saved); XMM `Xmm0..Xmm7` (caller-saved) + `Xmm8..Xmm13` (callee-saved).

### Internal calls in optimized x64 libraries

With `--guard-pages`, the optimizing compiler can give a function a register
entry for up to 64 parameters and 64 results. This is an internal convention.
The exported ABI stays the same.

- The first five scalar arguments use RDI, RDX, RCX, RAX and R11. Up to eight
  vector arguments use XMM0 through XMM7 independently of the scalar count.
  The remaining scalar arguments occupy eight-byte words in reverse order,
  with the last one nearest the return address.
- Scalar results use RAX, RDX, RCX, RDI, R11, RSI and R10 in order. Additional
  results occupy eight-byte words in forward order immediately above the
  stack arguments. Vector results use XMM0 and up in their order, and a scalar
  result after them keeps the register of its place among all results. A
  function with a vector result has at most seven results.
- The caller reserves space for both groups of words. At callee entry, with
  `A` stack arguments, result eight goes at `RSP + 8 * (1 + A)`. For 64 scalar
  arguments and 64 scalar results, the caller reserves 59 + 57 words (928 bytes).
  Local spills begin above this area in the caller's frame.

Stack entry adapters count each vector argument as two words on the Wasm
stack. When returning more than seven results, the adapter saves the return
address and copies the overflow results from temporary space below the final
result area. The reverse adapter saves R8 and R9 across the stack call and
pops results in reverse order into the caller's slots and registers.

### Dedicated Guest Stack & Signals
- `wtime_aot_new` reserves a dedicated `64 KiB PROT_NONE guard + 8 MiB RW` guest
  stack via `mmap`/`mprotect` with `stack_floor = guard_end + 128 KiB`.
  `--native-stack-mib N` changes the 8 MiB, up to 1024 MiB with `--cdylib`.
  Only used pages take memory.
- Every non-elided function executes a wrap-proof prospective stack check before
  frame allocation; elided acyclic subtrees (`<= 8 KiB`) have their worst-case
  stack usage reserved in retaining callers.
- The 128 KiB headroom covers runtime helpers + up to 2 nested async signals
  (`<= 16 KiB` kernel xstate + `<= 32 KiB` handler frame each). Embedders with
  deeper/larger async signal handlers or CPUs where `AT_MINSIGSTKSZ > 16 KiB`
  must configure `SA_ONSTACK` + `sigaltstack`.
- **Zero signal handlers in `--cdylib` by default; opt-in `--guard-pages` (`--backend x64` / `--backend aarch64`)**:
  - Default `--cdylib` `.so` shared libraries NEVER install process-wide
    signal handlers and always enforce explicit software memory bounds checks.
  - Passing `--guard-pages` with `--cdylib` on `--backend x64` or
    `--backend aarch64` (mutually exclusive with `--spectre-mitigations`,
    rejected with exit code `2` on `--backend c`, and bound
    into build and incremental cache keys) enables `8 GiB + 64 KiB` `PROT_NONE`
    virtual guard reservations around `memory32` linear memory 0 (even when
    `max_pages == 0`), emits `DT_FLAGS_1 = DF_1_NODELETE` in `.dynamic` so
    `dlclose` never unmaps `.text`, and installs a thread-safe one-time chained
    `rt_sigaction(SIGSEGV, SA_SIGINFO | SA_ONSTACK | SA_NODEFER)` handler on
    first `wtime_aot_new`. The handler checks that the faulting PC lies strictly
    within compiled guest Wasm code, `Ctx` has an active per-invocation
    recovery target (cleared around `host_fn` callbacks), and `si_addr` lies
    within `[mem_base, mem_base + 8 GiB + 64 KiB)`, unwinding cleanly to
    `TRAP_OOB (2)` while preserving all host callee-saved registers and MXCSR;
    non-guest faults tail-chain directly to the previously installed handler
    (or restore `SIG_DFL` and re-fault).
  - On x64 the implicit checks apply to private, standard-page memory32
    memory 0. Byte-page memories, memory64, host views and bulk operations
    retain software checks. Legacy direct exports also retain explicit
    checks because they lack a recoverable host frame. The embedding host
    must keep the chained handler installed while using guarded instances.
    For optimized single-memory modules, with or without host callbacks,
    generated functions can use R13 and R14 for locals, addressing the byte
    length and globals at offsets 40 and 128 from R15. A callback keeps both
    registers, as the C ABI asks, and the length field stays right when it
    allocates. The constructor stores CPU capability
    bits alongside the initialization flag at offset 48.
  - Standalone static `ET_EXEC` binaries targeting `memory32` (on both
    `--backend x64` and `--backend aarch64`) enable `8 GiB + 64 KiB` `PROT_NONE`
    guard-page BCE by default (unless `--spectre-mitigations` is set), backed
    by a scoped `rt_sigaction(SIGSEGV, SA_SIGINFO)` handler that redirects
    faults inside `[mem_base, mem_base + 8 GiB + 64 KiB)` to the standard
    out-of-bounds exit-1 landing pad and re-raises any fault outside that window
    with `SIG_DFL`.

### wtime-aot cdylib ABI 8 Exports (23 Symbols)
All three cdylib backends (`x64`, `aarch64`, `c`) expose the 18 core Library Protocol v1 C-ABI symbols plus 5 additive symbols (RO and RW host view bind/unbind and parallel worker dispatch):
- Metadata: `wtime_aot_abi_version` (returns `1`), `wtime_aot_trap_message`,
  `wtime_aot_import_count`, `wtime_aot_import_name` (exact byte lengths, preserving
  embedded NULs).
- Lifecycle: `wtime_aot_new`, `wtime_aot_drop` (no-op on `NULL` or while `in_call != 0`).
- Calls: `wtime_aot_call_export`, `wtime_aot_call_allocate`, `wtime_aot_call_reset`,
  `wtime_aot_call_finish_invocation` (return `0` ok, `1` Wasm trap, `2` host error /
  invalid reentry with `*trap_out = 19`, `3` missing/incompatible export or `NULL`
  handle on `call_export`).
- Memory & globals: `wtime_aot_mem_data` (zeroes outputs on `NULL` handle or
  while `in_call != 0`), `wtime_aot_mem_grow` (returns `-1` on `NULL` handle,
  `in_call != 0`, or limit failure), `wtime_aot_get_global` (returns `1` on
  `NULL` handle or while `in_call != 0`), `wtime_aot_set_global` (returns `1` on
  `NULL` handle or while `in_call != 0`).
- **Host memories.** C, AArch64 and x64 support non-shared 32-bit extra memories with 64 KiB
  pages, minimum zero and an explicit maximum. A memory export named
  `squid:host_ro` or prefixed `squid:host_ro_` declares a read-only host view;
  `squid:host_rw` or `squid:host_rw_` declares exclusive writable destination memory.
  Each index has one role. Host memories reject active data, `memory.init`
  and `memory.grow`. Writes to RO are rejected during compilation.
  Store rejects RW modules.
  ```c
  int32_t wtime_aot_bind_ro_memory(WtimeHandle *, uint32_t mem_index, const uint8_t *ptr, size_t byte_len);
  int32_t wtime_aot_bind_rw_memory(WtimeHandle *, uint32_t mem_index, uint8_t *ptr, size_t byte_len);
  int32_t wtime_aot_unbind_ro_memory(WtimeHandle *, uint32_t mem_index);
  int32_t wtime_aot_unbind_rw_memory(WtimeHandle *, uint32_t mem_index);
  ```
  Bind and unbind require an idle handle and a matching role. Binding checks
  the declared maximum, permits a null pointer only for an empty slice, and
  rejects native address wrap. Host spans must be outside the
  guest memory reservations. RO slices may overlap each other. Each nonempty
  RW slice must be disjoint from all other bindings. Adjacent spans are valid.
  Success returns zero. Failure returns one and preserves the previous binding.
  The caller keeps each span valid and grants exclusive access to RW bytes
  until unbind, including during callbacks. Unbind after return or trap
  before releasing the storage. The guest never frees or scrubs a host span.
  `memory.size` returns the live byte length divided by 65536, rounded down.
  All accesses use the live byte length. Bulk operations check the complete
  range of each operand before writing. A zero-byte access permits the end offset.
- **Parallel pure worker dispatch**: `wtime_aot_call_pure_worker(ac, table_slot, args4, res_out, trap_out)`
  invokes a static `table 0` defined function matching `(i32×4) -> i32` or `(i64×4) -> i64`
  on any host worker thread while the parent thread is synchronously inside a `host_fn`
  callback (`ac->ctx->in_call != 0`). On C, AArch64 and x64 any bound RW slot, including
  an empty binding, blocks this entry point and the `squid:par.dispatch` import
  with host failure 2 and `TRAP_HOST` (19). Each allowed call takes a private snapshot of `ac->ctx`,
  clamps `stack_floor` to the worker stack, disables `host_fn` (`TRAP_HOST`) and
  `memory.grow` (`-1`), and shares read/write `ac->mem` and bound `squid:host_ro*` views
  zero-copy across concurrent threads. Guard-page backends recover traps independently on each thread.
- **Handle lifetime & serialization**: a `WtimeHandle` is single-threaded and
  must not be called concurrently from multiple host threads. During a
  synchronous `host_fn` callback, the handle is marked `in_call != 0`; all
  handle-taking APIs fail closed before borrowing guest state, and callbacks
  must access guest memory, globals, or re-entrant exports exclusively through
  the `ActiveCall*` pointer supplied to `host_fn` (valid only until `host_fn`
  returns). Any pointer returned by `wtime_aot_mem_data` or
  `wtime_aot_active_mem_data` is valid only until the next `wtime_aot_mem_grow`,
  guest call, or `wtime_aot_drop`.
- The allocator of a module is its export `wtime:allocate`, or `squid:allocate`
  if it has none. The same goes for `wtime:reset` and `wtime:finish_invocation`.
- Active callback APIs (valid only inside `host_fn`): `wtime_aot_active_mem_data`,
  `wtime_aot_active_allocate`, `wtime_aot_active_reset`,
  `wtime_aot_active_get_global`. Synchronous callback reentry is capped at
  `MAX_ACTIVE_REENTRY_DEPTH = 16` on `--backend x64` (`TRAP_CALL_STACK = 8`).
- **MXCSR isolation**: both x86-64 cdylib backends (`x64`, `c`) save host MXCSR on entry, execute Wasm
  under canonical `0x1f80` (subnormals preserved, round-to-nearest-even), restore
  host MXCSR around `host_fn` callbacks, and restore host MXCSR on normal or
  trapping return. A host in that mode with exception flags set stays in it, since
  Wasm can't observe the flags and clearing them stalls the processor. For fully
  decoded x64 libraries without function imports, the compiler can omit the save and
  restore when all bodies use only integer operations that leave the host
  floating-point environment untouched.
- **No cross-frame unwinding**: panics, C++ exceptions, and `longjmp` must never
  unwind across generated frames.

### Typed host callbacks on Linux x64

Use `wtime-aot engine.wasm --backend x64 --cdylib --typed-callbacks -o engine.so`
for a trusted guest with numeric imports. The flag selects a distinct cache
entry and replaces `wtime_aot_new` with a versioned constructor. Existing
libraries, including Pen's reference-token callbacks, keep the 23 symbols
above. Standalone import rules are unchanged. Incremental builds and
`WTIME_AOT_DIRECT_EXPORTS=1` are incompatible with this option.

```c
typedef int32_t (*TypedCallbackV1)(void *user, ActiveCall *active,
    uint32_t import_index, const uint64_t *args, size_t count, uint64_t *result);

size_t wtime_aot_import_manifest_v1(const uint8_t **bytes);
WtimeHandle *wtime_aot_new_typed_v1(void *user, TypedCallbackV1 callback,
    uint64_t max_pages, uint8_t *trap, const uint8_t *expected, size_t length);
int32_t wtime_aot_active_reserve_v1(ActiveCall *active, uint64_t control,
    uint64_t count, uint64_t *offset, uint8_t *trap);
```

The manifest describes each function import in index order. Each record
contains the module and field names, each prefixed by its decimal byte
length and `:`, followed by the parameter codes, `>`, the optional result
code and `;`. Names can include NUL bytes. The codes are `i` (i32), `I`
(i64), `f` (f32) and `F` (f64). Each import may take 0–64 arguments
and return at most one result. For example, a write followed by a mixer
would use this host declaration.

```c
static const uint8_t expected[] = "5:goose5:writeIi>;3:env3:mixIIIIIIII>I;";
WtimeHandle *h = wtime_aot_new_typed_v1(user, dispatch, pages, &trap,
                                         expected, sizeof expected - 1);
```

The getter returns a byte count and a borrowed pointer valid until library
unload. Build the expected bytes from the host's supported bindings. Copying
the guest's manifest without checking it would authorize arbitrary imports.
Before running any guest code the constructor checks the entire byte sequence
and requires a callback for nonempty manifests. Failure returns NULL with
trap 19. Keep the dispatcher and user context alive until drop.

Dispatch by import index. Arguments are in declaration order, one raw bit
pattern per slot, with narrow values zero-extended. Write the result bits
to the initially zero slot, leaving it untouched for a void function.
Return zero on success or nonzero for a host error (status 2, trap 19).
All callback pointers expire on return.

For Goose memory64 output buffers, the active reserve helper calls the
guest-defined `goose.reserve(i64, i64) -> i64`. It returns status 3 if
the export is absent or incompatible. On success reacquire the memory
view and check both the offset and available byte count before copying.
The normal active-call depth and trap rules apply. See the
[Surf integration probe](surf.md) for a complete host example.

### Native stack of standalone executables

A standalone x64 program runs on the stack that the system gives the process,
usually 8 MiB, and ends with a segmentation fault below it.
`--native-stack-mib N` gives the guest a mapping of N MiB instead, up to
64 GiB. Only used pages take memory.

### Program images and forked workers in standalone executables

Standalone x64 executables have six more `env` imports. A Goose program
declares them with `extern fn`. Compilation fails for other backends and for
`--cdylib`. [snapshot.goose](../../src/aot/support/snapshot.goose) implements
them.

`wt_snapshot(path) -> i32` writes a new executable that starts from the
current linear memory and mutable globals. Use it to move work that every
run repeats into the build. The module must export a function `wt_resume`
without parameters and results: the new executable calls it instead of
`_start`. The result is 1, or 0 when the file could not be written or is
larger than what `--output-limit` still permits (256 MiB by default). An older
file of that name stays until the new one is complete.

- The file is a copy of the running executable followed by the memory pages
  that are not zero. At startup short runs of pages are read, and longer runs
  are mapped privately. Those pages load on first use, and a write changes
  only that process.
- `wt_snapshot_light(path) -> i32` does the same for a program that should start
  fast and does little after that, such as one that mostly checks whether its
  image still fits. With `--huge-pages` a normal image gets huge pages for its
  code and memory, and each first touch then fills 2 MiB. A light image does
  without. For a program with 300 MB of memory that took 1.5 ms instead of 19 ms.
- Stack contents, tables, open files, output that was not flushed, arguments
  and grants are not part of the image. The new executable reads its own
  arguments and flags. Flush the output before the call.
- Modules with more than one memory, `--compress`, `--pgo-gen` and `--host` are
  not supported.
- For Goose's sparse memory64 layout only the used part of each region is
  scanned. Other memories are scanned as a whole.

`wt_fork() -> i64` continues the program in a second process that has a
copy-on-write view of its memory. It returns 0 in the child and a positive
handle in the parent. It returns a negative number when the program was
started without `--allow-fork`, the system refuses or 64 children were not
waited for. The processes share
standard output and the file grants, so flush the output before the call.
Handle 0 names the parent in the child. The kernel ends a child whose parent
ends, unless the child called `wt_fork_detach`. `--output-limit` counts for each process on its own, so give
`--allow-fork` only to programs that you trust with more.

| Import | Meaning |
| --- | --- |
| `wt_fork_send(handle, bytes) -> i32` | Write all the bytes. 1 on success, 0 when the other side ended. |
| `wt_fork_receive(handle, out, size) -> i32` | Append exactly `size` bytes to a Goose array. 0 when the other side ended first. |
| `wt_fork_wait(handle) -> i64` | Wait for a child. Returns its exit code, or 256 plus the signal that ended it, and frees the handle. |
| `wt_fork_detach() -> i32` | In a child: go on when the parent ends, with `/dev/null` as standard output and error. 1 on success. The parent can still wait for it. |
| `wt_processors() -> i64` | How many processors the program may keep busy: those that it may run on, or fewer when its control group (version 2) limits the time. At least 1. It needs no permission. |
| `wt_fork_poll(milliseconds) -> i64` | The handle of a child that sent something or ended, or 0 when there was none for that long. A negative time has no end. |

A program can keep memory in common with its children. `wt_memory_share(elements,
size) -> i32` takes a Goose slice and the size of an element in bytes. Before a
fork it clears the whole 4 KiB pages in the slice and shares them: the parent and
every later child read what the others write there. It returns 1 on success, and 0
when the slice has no whole page or the system refuses. Writes appear in the
order in which a process makes them, and nothing else synchronizes the processes.
An image has the values of its time.

`wt_word_cas(elements, old: i64, next: i64) -> i64` takes a Goose slice of 32-bit
elements. In one step for all processes that share the memory, it stores the
lower half of `next` in the first element if that holds the lower half of `old`.
It returns what the element held, zero-extended.

Children can also append to the program's growable arrays where the parent reads
them in place. This needs goosew's sparse memory64 layout with regions of at
least 256 MiB and an import of `wt_snapshot`. The upper half of each region is
then shared memory, divided into lanes. Each child takes one, and the parent goes
on in the lower half or takes one too. An element has the same index in every process.

| Import | Meaning |
| --- | --- |
| `wt_lanes_open(count) -> i32` | Before the forks: prepare 1 to 32 lanes in every array that has elements. 1 on success, 0 without `--allow-fork`, for another layout, or when the program had lanes before. |
| `wt_lanes_enter(lane) -> i32` | Append to all arrays in this lane from now on. Their lengths jump. Give each process another lane. When the parent enters one before a fork, its children read what it appends after the fork as well. They must enter their own lanes before they append anything. |
| `wt_lanes_save(lane) -> i32` | Keep what this process appended to its lane so far. It costs a few microseconds. When a lane has grown by about 2 MiB, it also asks for a huge page for what comes next, which needs Linux 6.1. |
| `wt_lanes_fill(elements, size) -> i32` | Ask for huge pages for a Goose slice of elements of `size` bytes in a lane, which the processes will use in no order. The elements keep their values. 0 if the system gave none for a part of it, which changes nothing else. |
| `wt_lanes_warm(elements, lane, page) -> i32` | Make the huge page with this number, counted from 0, in a lane of the array that the slice belongs to. A process with nothing else to do saves the one in that lane the time. What is in the lane stays, and any process may write there meanwhile. 0 if there is no such page or the system gave none. |
| `wt_lanes_close() -> i32` | In the parent, when no child writes any more: make what was saved private memory. |
| `wt_lanes_settle(count) -> i32` | The same for the lanes below `count`, which must not be all. The others stay shared by this process and the children that it makes from now on. What they save goes into their own images only, so one child can write an image while others go on. |
| `wt_lanes_renew(first) -> i32` | Make the lanes from `first` on empty and shared again, for this process and the children that it makes from now on, as after `wt_lanes_settle(first)`. Lanes that were closed or settled, or that an image has, can be used once more in this way. 0 if there are no such lanes or they are still shared. |

- A child's writes to elements from before the fork, and to anything that is not
  an array in static data, stay its own.
- The lengths that the parent has do not cover the lanes, so indexing them needs
  `--unsafe-no-index-checks` in goosew.
- An image includes what the lanes had when they were closed or settled.

Where the system makes huge pages for shared memory only on request
(`shmem_enabled` is `never`), `wt_lanes_open` starts a process that makes them
ahead of what the lanes need, and ends with the lanes or the program.

A program that has forked and ends leaves its memory to a process without files
that only waits for that, so that its parent does not wait until the system has
freed the memory.

`wt_stat(path, out) -> i32` stores six `i64` values for a path below a file
grant: mode, size, modification time and change time in nanoseconds, inode
and device. It returns 0 for a path that cannot be opened.

`wt_list_kinds(path, out, size) -> i64` stores a line for each entry of a
directory below a file grant, in no order: `f` for a file, `d` for a directory
or `?` for a link and anything else, then the name and a newline. It leaves out
`.`, `..` and names with a newline. The result is the size of the lines, or -1
for a path that cannot be read and when the lines need more than `size` bytes.

`wt_stat_all(names, length, starts, count, out) -> i32` does this for many
absolute paths at once. `names` holds the paths, each with a zero byte after it,
and `length` is the size of them all. `starts` holds one `i64` per path, the
offset of its second character. `out` gets six `i64` values per path in the same
order, which are all zero for a path that cannot be opened. Up to three more
threads ask the kernel while the call runs. The result is 1, or 0 without an
answer when the program may not read the whole file system
(`--allow-files /`) or a path is not absolute.

[check_aot_snapshot.py](../../scripts/check_aot_snapshot.py) covers these
imports.

### Host modules for standalone programs

`wtime-aot program.wasm --host host.wasm -o program` links a second module, the
host, into a standalone executable for Linux on x64 or arm64, or for Apple silicon.
The program can then import the host's function exports from `env`. Write the host in Goose and compile it with
`goosew host.goose --library --target wasm-direct --wasm-memory64
--wasm-fixed-regions --wasm-max-pages 32 -O2 -o host.wasm`. No C compiler or loader is involved.
System call numbers and some structures differ between platforms, so build
one host for each.

The host is trusted. Only it can import these functions from `env`. All values
are i64, and a slice is an offset and a length.

| Import | Effect |
| --- | --- |
| `host_syscall(number, a, b, c, d, e, f)` | Linux only. Calls the kernel and returns the raw result, a negative errno on failure |
| `host_symbol(name)` | macOS only. Address of a C function or variable, given the native address of its zero-terminated name. Zero if there is none |
| `host_call(function, a, b, c, d, e, f)` | macOS only. Calls a C function and returns the whole result register |
| `guest_check(offset, size)` | Ends the program unless the span lies in its memory 0 |
| `guest_address(offset)` | Native address of an offset in the program's memory 0 |
| `host_address(slice)` | Native address of a slice in the host's own memory |
| `host_copy(to, from, size)` | Copies between native addresses |
| `host_load32`, `host_load64`, `host_store32`, `host_store64` | Access a native address. Loads acquire and stores release |
| `host_swap32`, `host_add32`, `host_cas32` | Sequentially consistent atomics that return the old value, zero-extended |

Call `guest_check` on every span before using `guest_address`. Native addresses
from the program, such as a mapping it kept, are not checked. The host has
one memory of its own, which can grow and keeps its contents between calls, as
do its globals. If the host exports `_start`, which goosew adds to set up
globals, it runs once before the program. A host can't have tables or a start function, and its functions take
at most nine parameters. A failed check or abort in the host
ends the program, with `Host: host failure` on x64 and status 3 on arm64. A
host can't export names that start with `gs_` or `wt_`, which wtime reserves.

Some system calls can't work from Wasm code, and wtime doesn't stop a host from
trying them: `vfork`, `clone3`, `clone` with `CLONE_VM`, `rt_sigreturn`, and
`rt_sigaction` with a handler. With `--guard-pages` a bad native address may be
reported as a Wasm memory trap.

macOS keeps its system calls private, so a host for `--backend aarch64-macos`
calls libSystem by name instead. `host_symbol` finds what `dlsym` finds in the
libraries loaded so far, and `dlopen` can load more. Arguments and results are
integers or addresses. The upper half of an `int` result is undefined, so sign-extend
it. Read `errno` through `__error`. `host_call` also passes `c` to `f` on the stack,
where variadic functions with two named parameters, such as `fcntl`, `ioctl` and
`open`, look for the rest. Other variadic functions can't be called.

Without `--host`, unknown imports are still refused. The option can't be used
with `--cdylib`, `build` or the `c` backend.

## 4. Opt-In Hardening & Multi-Tenant Controls

See [`docs/architecture/security-model.md`](../architecture/security-model.md) for the full dual-use
(local vs. multi-tenant worker platform) threat model and exact Linux `seccomp-bpf` syscall tables.

- **Tenant lifecycle (`wtime_aot_call_reset` is not a scrub)**: `wtime_aot_call_reset` invokes the
  guest module's `wtime:reset` export and does not wipe linear memories, extra memories, tables,
  globals, exception slabs, or the guest stack. Between distinct tenants, always destroy the
  process or call `wtime_aot_drop` and instantiate a fresh handle.
- **Opt-in `--spectre-mitigations`** (off by default; bound into all build and incremental cache
  keys):
  - `--backend x64`: disables unchecked guard-page bounds elision (`use_guard_pages = false`) and
    Stage 2 loop BCE/vectorization, emits `lfence` on the in-bounds path after linear memory
    (`memory32`, `memory64`, extra memories), table (`table.get`/`set`), indirect call
    (`call_indirect`/`call_ref`), `br_table`, and all shared bulk memory/table helper bounds checks
    (`memory.copy`/`fill`/`init`, extra-memory `copy`/`fill`, `table.init`/`copy`/`grow`/`fill`),
    and zeroes the usable guest stack, committed linear memory, extra memories, active dynamic
    tables, used exception-slab bytes, mapped GC allocations, and `Ctx` before `munmap` in
    `wtime_aot_drop` and failing `wtime_aot_new` cleanup.
  - `--backend aarch64`: disables guard-page bounds elision and Stage 2 loop BCE/vectorization,
    emits `dsb nsh; isb` after memory, table, indirect call, `br_table`, and all shared bulk
    memory/table helper bounds checks, and scrubs the usable guest stack, committed linear memory,
    extra memories, active dynamic tables, used exception-slab bytes, and `Ctx` before `munmap` in
    `wtime_aot_drop` and failing `wtime_aot_new` cleanup.
  - `--backend c`: defines `WT_SPECTRE_MITIGATIONS`, inserts `WT_SPEC_BARRIER()` on memory, table,
    `call_indirect`, and `br_table` checks (failing compilation with `#error` on unsupported
    architectures), and volatile-zeroes committed memory and `Ctx` in `wtime_aot_drop` and failing
    `wtime_aot_new` cleanup.
- **Standalone clock controls**: standalone `x64`, `aarch64`, and Goose (`wtime-aot-rt`) runners
  accept `--no-clock` (returns WASI `EACCES` / `0`; standalone `x64`/`aarch64` ELFs omit
  `clock_gettime` syscalls completely when `--timing-json` is absent, and Goose skips internal
  `Instant::now()` / `SystemTime::now()` calls when `--timing-json` and `--time-limit` are absent)
  and `--clock-coarsen-ns N` (truncates guest-visible timestamps to multiples of `N` nanoseconds).

### Store loop interruption

In native Store ABI v3 modules, instance header offset 216 holds a non-null pointer
to a Store-owned, aligned 32-bit interrupt word (pointing to a zero word when
polling is inactive). x64 and AArch64 loop headers read the word directly without a
null check and propagate a nonzero trap code through the ordinary trap epilogue. The
host retains the word across calls and preserves the pointer when it restores an
instance from a snapshot.

### Restoring a Store instance

Starting with v0.10.0, Store metadata uses version 5. Rebuild Store artifacts
and snapshots with the matching host. Compressed GC pointers use an 8 GiB
aligned cage and a one-bit shift. This internal change leaves the public
cdylib ABI at version 8.

Descriptor flag `STORE_FLAG_SKIP_START` means the native initializer honors the
32-bit field at instance header offset 224. Normal instantiation leaves it zero.
The host sets it when rebuilding the instance graph for an existing snapshot:
the module's start function already ran and may have called the host. Restoring a
module with a start function requires a native image advertising this flag.

### AArch64 Store GC register roots

GC-enabled AArch64 Store images set descriptor version bit 29. In a wide V2
safepoint entry, bits 0–21 of `num_slots` hold the stack slot count, bits
22–26 hold the live traced register mask, and bits 27–31 hold the pushed
register mask. Bits 0 through 4 in each mask correspond to X19 through X23.
At entry to the collector or host callback the starting return-address slot
holds LR, with FP eight bytes below. Register `i` is saved at
`start_ret_rsp - 16 - 8*i`. In a Wasm frame, `frame_caller_ret_off` points
from SP to the saved caller LR. The prologue saves the pushed subset in
ascending mask-bit order at `caller_ret_rsp - 16 - 8*pos`, where `pos`
counts set bits preceding the register. Both the callback stubs and Wasm
epilogues reload those slots so forwarded pointers reach the guest.
