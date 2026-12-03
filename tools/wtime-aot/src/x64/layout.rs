//! Runtime ABI constants and guest context layout.

use crate::x64::module::{MAX_CTX_BYTES, X64Module, X64Target};
use crate::x64::{gc_rt, ir, module};
use std::collections::BTreeMap;
use wtime_types::ValType;

/// Dedicated CLI exit code emitted when `--backend x64` cleanly rejects a module on admission
/// (distinct from exit code `1` for usage/I/O/timeout/compiler errors).
pub const X64_ADMISSION_REJECTED_EXIT_CODE: i32 = 4;

/// Maximum Wasm input module size accepted by `--backend x64` (64 MiB).
pub const MAX_WASM_BYTES_X64: usize = 64 << 20;

/// Maximum synchronous `wtime_aot_active_*` callback reentry depth.
pub const MAX_ACTIVE_REENTRY_DEPTH: u32 = 16;

/// Dedicated guest stack geometry: 64 KiB `PROT_NONE` guard + 8 MiB usable RW stack,
/// with 128 KiB headroom above the guard page.
pub const GUEST_STACK_GUARD_BYTES: usize = 64 << 10;
pub const GUEST_STACK_USABLE_BYTES: usize = 8 << 20;
pub const GUEST_STACK_TOTAL_BYTES: usize = GUEST_STACK_GUARD_BYTES + GUEST_STACK_USABLE_BYTES;
pub const GUEST_STACK_FLOOR_HEADROOM: usize = 128 << 10;

// ---- `Ctx` (`WtimeHandle`) byte-for-byte fixed header offsets ----
pub const OFF_MEM_BASE: i32 = 0;
pub const OFF_MEM_LEN: i32 = 8;
pub const OFF_MEM_MAX_PAGES: i32 = 16;
pub const OFF_MEM_RESERVE_BYTES: i32 = 24;
pub const OFF_HANDLE_ALLOC_BYTES: i32 = 32;
pub const OFF_STACK_FLOOR: i32 = 40;
pub const OFF_HOST_USER_CTX: i32 = 48;
pub const OFF_HOST_FN: i32 = 56;
pub const OFF_SCRATCH_TMP: i32 = 64;
pub const OFF_RET_SPILL_PTR: i32 = 72;
pub const OFF_GUEST_STACK_BASE: i32 = 80;
pub const OFF_GUEST_STACK_TOP: i32 = 88;
pub const OFF_HOST_RSP: i32 = 96;
pub const OFF_ACTIVE_GUEST_RSP: i32 = 104;
pub const OFF_IN_CALL: i32 = 112;
pub const OFF_CPU_HAS_CET_SS: i32 = 113;
pub const OFF_ACTIVE_DEPTH: i32 = 116;
/// 16-byte aligned intra-instruction SIMD scratch slot inside `Ctx`.
pub const OFF_SCRATCH_V128: i32 = 128;
/// `8 GiB + 64 KiB` virtual `PROT_NONE` guard reservation for `memory32` guard-page BCE
/// (covers every `u32::MAX + u32::MAX + 16` static+dynamic address with `64 KiB` to spare).
pub const GUARD_RESERVE_BYTES: u64 = (1u64 << 33) + 65_536;

/// Standalone executable runtime fields inside `Ctx` (unused by cdylib).
pub const OFF_EXEC_ARGC: i32 = 144;
pub const OFF_EXEC_ARGV: i32 = 152;
/// Opt-in `--cdylib --guard-pages` per-invocation SIGSEGV recovery slots inside `Ctx`
/// (reusing `OFF_EXEC_ARGC` / `OFF_EXEC_ARGV`, which are unused by cdylib).
pub const OFF_GUARD_RESUME_PC: i32 = 144;
pub const OFF_GUARD_RESUME_SP: i32 = 152;
pub const OFF_EXEC_CLOCK_ORIGIN: i32 = 160;
pub const OFF_EXEC_EXIT_CODE: i32 = 168;
pub const OFF_EXEC_TIMING_PATH: i32 = 176;
pub const OFF_EXEC_MEM_LIMIT: i32 = 184;
pub const OFF_EXEC_ENVP: i32 = 192;
pub const OFF_EXEC_PROG_NAME: i32 = 200;
pub const OFF_EXEC_OUTPUT_LIMIT: i32 = 208;
pub const OFF_EXEC_WRITTEN: i32 = 216;
pub const OFF_EXEC_RESERVING: i32 = 224;
pub const OFF_EXEC_POLICY_PTR: i32 = 232;
/// Standalone clock policy quantum in nanoseconds (`0` = full resolution, `u64::MAX` = deny,
/// `1..u64::MAX` = truncate timestamps down to multiples of this quantum).
pub const OFF_EXEC_CLOCK_QUANTUM: i32 = 240;
/// Lowest guest stack pointer observed during execution under `--spectre-mitigations`
/// (initialized to `OFF_GUEST_STACK_TOP` after the usable stack is `mprotect`ed RW; `0` before).
pub const OFF_GUEST_STACK_LOW_WATER: i32 = 248;
/// Safety margin below `OFF_GUEST_STACK_LOW_WATER` scrubbed on `--spectre-mitigations` teardown
/// (covers leaf runtime helpers and red-zone spills while clamped above the guard page).
pub const GUEST_STACK_SCRUB_HEADROOM: usize = 16 << 10;
// ---- Multi-module `StoreCdylib` `Ctx` header offsets (reusing `OFF_EXEC_*`, unused by StoreCdylib) ----
/// Pointer to shared `StoreState` (`*mut StoreState`).
pub const OFF_STORE_PTR: i32 = 144;
/// Pointer to `u32` map `local_canon_id -> global_canon_id`.
pub const OFF_STORE_CANON_MAP: i32 = 152;
/// Pointer to `*const StoreFuncRef` array (`0..n_imports + n_defs`).
pub const OFF_STORE_FUNC_REFS: i32 = 160;
/// Pointer to `*mut StoreMemDesc` array (`0..total_mems`).
pub const OFF_STORE_MEM_DESCS: i32 = 168;
/// Pointer to `u32` map `local_tag -> global_tag_id`.
pub const OFF_STORE_TAG_IDS: i32 = 176;
/// Pointer to this instance's passive GC element buffer (`*mut u64`, or `0`).
pub const OFF_STORE_ELEM_BUF_PTR: i32 = 184;
/// Byte length of this instance's passive GC element buffer.
pub const OFF_STORE_ELEM_BUF_BYTES: i32 = 192;
/// Pointer to `*mut StoreTableDesc` array (`0..total_tables`).
pub const OFF_STORE_TABLE_DESCS: i32 = 200;
/// Instance index within `Store::instances`.
pub const OFF_STORE_INSTANCE_ID: i32 = 208;
/// Optional pointer to the Store's atomic interrupt trap code (zero means continue).
/// Older Store embedders zero-initialize this reserved header word.
pub const OFF_STORE_INTERRUPT_WORD: i32 = 216;
/// When set during snapshot topology reconstruction, skip the module's start function.
pub const OFF_STORE_SKIP_START: i32 = 224;
/// Reserved 8-byte header slot at offset `232` (native fuel moved to `StoreState + STORE_OFF_FUEL`
/// so all instances in a `Store` share one single fuel counter).
/// 16-byte aligned header size (`240 + 8` padded to `256` so subsequent `v128` globals stay aligned).
pub const CTX_HEADER_BYTES: usize = 256;

// ---- Shared `StoreState` (`#[repr(C)]`, 240 bytes) byte offsets ----
// `+0..+112` is identical to `gc_rt::GC_OFF_*` (`GcState`).
pub const STORE_OFF_TYPE_DESCS_PTR: i32 = 112;
pub const STORE_OFF_TYPE_DESCS_LEN: i32 = 120;
pub const STORE_OFF_EXN_ACTIVE: i32 = 128;
pub const STORE_OFF_GC_COLLECT_FN: i32 = 136;
pub const STORE_OFF_MEM_GROW_FN: i32 = 144;
pub const STORE_OFF_ATOMIC_WAIT_FN: i32 = 152;
pub const STORE_OFF_ATOMIC_NOTIFY_FN: i32 = 160;
pub const STORE_OFF_EXN_ALLOC_FN: i32 = 168;
pub const STORE_OFF_TABLE_GROW_FN: i32 = 176;
pub const STORE_OFF_HOST_CALL_FN: i32 = 184;
pub const STORE_OFF_RET_SPILL_PTR: i32 = 192;
pub const STORE_OFF_LAST_TRAP_CODE: i32 = 200;
/// Pointer to the current call's overflow argument area (native caller frame or tail_arg_buf).
pub const STORE_OFF_ARG_SPILL_PTR: i32 = 208;
/// Store-owned, 16-byte-aligned transfer buffer shared by tail calls, consumed on callee entry.
pub const STORE_OFF_TAIL_ARG_BUF: i32 = 216;
/// Optional resumable fuel-yield callback invoked when `[store_ptr + STORE_OFF_FUEL]` drops below
/// the required check cost (`Option<extern "C" fn(*mut StoreState, *mut u8, u64, u64) -> u32>`).
/// When NULL, native fuel exhaustion immediately traps with `TRAP_OUT_OF_FUEL`.
pub const STORE_OFF_FUEL_YIELD_FN: i32 = 224;
/// Shared Store-wide remaining native fuel budget (`i64`) decremented at function entry and loop
/// backedges when `consume_fuel` is enabled on `StoreCdylib`.
pub const STORE_OFF_FUEL: i32 = 232;
pub const STORE_STATE_BYTES: usize = 240;
/// Optional stack-switching continuation dispatch callback appended after `StoreState`
/// (`Option<extern "C" fn(*mut StoreState, *mut u8, u32, u64, *mut u64, u64) -> u64>`).
/// Returns `(status_or_handler_idx << 32) | trap_code`. Kept at `STORE_STATE_BYTES` so existing
/// `StoreState` layouts remain ABI-compatible until host wiring enables `STORE_CONT_SUPPORT_BIT`.
pub const STORE_OFF_CONT_OP_FN: i32 = STORE_STATE_BYTES as i32;

/// Operation discriminants passed as `op_kind: u32` to `StoreContOpFn` (`HELPER_STORE_CONT_OP`).
pub const STORE_CONT_OP_NEW: u32 = 0;
pub const STORE_CONT_OP_BIND: u32 = 1;
pub const STORE_CONT_OP_RESUME: u32 = 2;
pub const STORE_CONT_OP_RESUME_THROW: u32 = 3;
pub const STORE_CONT_OP_RESUME_THROW_REF: u32 = 4;
pub const STORE_CONT_OP_SUSPEND: u32 = 5;
pub const STORE_CONT_OP_SWITCH: u32 = 6;

// ---- Canonical trap codes `1..=22` ----
pub const TRAP_UNREACHABLE: u8 = 1;
pub const TRAP_OOB: u8 = 2;
pub const TRAP_TABLE_OOB: u8 = 3;
pub const TRAP_INDIRECT_CALL: u8 = 4;
pub const TRAP_DIV_ZERO: u8 = 5;
pub const TRAP_INT_OVERFLOW: u8 = 6;
pub const TRAP_INVALID_CONV: u8 = 7;
pub const TRAP_CALL_STACK: u8 = 8;
pub const TRAP_MEM_TOO_LARGE: u8 = 9;
#[allow(dead_code)]
pub const TRAP_MEM_ALLOC_OVERFLOW: u8 = 10;
pub const TRAP_MEM_LIMIT: u8 = 11;
pub const TRAP_ALLOC_FAILED: u8 = 12;
pub const TRAP_UNALIGNED_ATOMIC: u8 = 13;
pub const TRAP_HOST: u8 = 19;
#[allow(dead_code)]
pub const TRAP_EXIT: u8 = 20;
#[allow(dead_code)]
pub const TRAP_STOP_ITER: u8 = 21;
pub const TRAP_UNSUPPORTED_ISA: u8 = 22;
/// Store-level trap code returned in `R11d` / `W16` when native fuel metering exhausts
/// `[store_ptr + STORE_OFF_FUEL]` (leaving remaining fuel intact).
pub const TRAP_OUT_OF_FUEL: u32 = 0x7fff_0004;
/// Internal guest-only trap register sentinel (`R11d` / `W16`) signalling an in-flight Wasm
/// exception. Caught exclusively by `try_table` handlers; mapped to `TRAP_UNREACHABLE` at wtime-aot cdylib ABI 8
/// outer boundaries so the canonical cdylib trap table `1..=22` remains unchanged across all backends.
pub const INTERNAL_EXN_SIGNAL: u8 = 0xff;
/// Demand-paged RW exception arena slab size (4 MiB; zero physical pages touched until thrown).
pub const EXN_SLAB_BYTES: usize = 4 << 20;

// ---- Shared runtime helper IDs ----
pub const HELPER_TRUNC_BASE: u32 = 0; // 0..=15
pub const HELPER_MEM_GROW: u32 = 16;
pub const HELPER_MEM_COPY: u32 = 17;
pub const HELPER_MEM_FILL: u32 = 18;
pub(crate) const HELPER_HOST_CALL: u32 = 19;
pub(crate) const HELPER_GROW_CORE: u32 = 20;
pub(crate) const HELPER_INITIALIZE: u32 = 21;
pub(crate) const HELPER_READ_GLOBAL: u32 = 22;
pub(crate) const HELPER_GOOSE_FMT_FLOAT: u32 = 23;
pub const HELPER_EXTRA_MEM_GROW: u32 = 24;
pub const HELPER_EXTRA_MEM_COPY: u32 = 25;
pub const HELPER_EXTRA_MEM_FILL: u32 = 26;
pub(crate) const HELPER_STANDALONE_FS: u32 = 27;
pub(crate) const HELPER_STANDALONE_RESERVE_COPY: u32 = 28;
pub const HELPER_MEM_INIT: u32 = 29;
pub const HELPER_TABLE_INIT: u32 = 30;
pub const HELPER_TABLE_COPY: u32 = 31;
pub const HELPER_TABLE_GROW: u32 = 32;
pub const HELPER_TABLE_FILL: u32 = 33;
pub const HELPER_GC_COLLECT: u32 = 34;
pub const HELPER_GC_ARRAY_FILL_RAW: u32 = 35;
pub const HELPER_GC_ARRAY_FILL: u32 = 36;
pub const HELPER_GC_ARRAY_COPY: u32 = 37;
pub const HELPER_GC_ARRAY_INIT_DATA: u32 = 38;
pub const HELPER_GC_ARRAY_INIT_ELEM: u32 = 39;
pub const HELPER_ATOMIC_WAIT: u32 = 40;
pub const HELPER_ATOMIC_NOTIFY: u32 = 41;
pub const HELPER_STORE_EXN_ALLOC: u32 = 42;
pub const HELPER_STORE_FUEL_YIELD: u32 = 43;
pub const HELPER_STORE_CONT_OP: u32 = 44;
pub(crate) const NUM_HELPERS: usize = 45;
pub(super) const HELPER_STORE_GC_TRY_BUMP: u32 = NUM_HELPERS as u32;

/// Per-signature `call_indirect` (or typed `call_ref`) dispatch table metadata in `.rodata` (or dynamic `Ctx` table).
#[derive(Clone, Copy, Debug)]
pub struct CiTableLayout {
    pub table_len: u32,
    pub min_slot: u32,
    pub span: u32,
    pub rodata_off: u32,
    /// Optional `.rodata` offset of `[u32; span]` holding 1-based `func_idx + 1` (or `0`) for `--pgo-gen`.
    pub pgo_func_id_ro_off: u32,
    /// `Ctx` descriptor offset for dynamic `funcref` tables (`-1` for static `.rodata` tables).
    pub dyn_table_desc_off: i32,
    /// Canonical deduplicated signature ID (used when `dyn_table_desc_off >= 0`).
    pub canon_sig: u32,
    /// `true` iff this entry dispatches a typed `call_ref` / `return_call_ref`.
    pub is_call_ref: bool,
    /// `true` iff the target table uses 64-bit (`table64`) indexing.
    pub table_is64: bool,
}

/// Optional native PGO counter buffer metadata embedded in `Ctx` (`--pgo-gen` builds only).
#[derive(Clone, Debug)]
pub struct PgoGenLayout {
    /// Byte offset in `Ctx` holding the `u64` pointer to the `mmap`'d `WTPGO2` buffer.
    pub ctx_ptr_off: i32,
    /// Exact serialized `WTPGO2` byte length (`40 + n_defs*8 + n_ci_sites*64 + n_edges*20`).
    pub payload_bytes: usize,
    /// Page-aligned `mmap` allocation size (`align_up(payload_bytes, 4096)`).
    pub alloc_bytes: usize,
    pub n_defs: u32,
    pub n_ci_sites: u32,
    pub n_edges: u32,
    pub module_hash_lo: u64,
    /// `.rodata` offset of the NUL-terminated output profile file path.
    pub path_ro_off: u32,
    /// `.rodata` offset of packed `[u32; 3 * n_edges]` `(func_bi, src_bb, dst_bb)` metadata table.
    pub edge_meta_ro_off: u32,
    /// Per-defined-function, per-block `(then_edge_id, else_edge_id)` lookup table for `Term::BranchIf`/`CmpBranch`.
    pub func_cond_edges: Vec<Vec<(Option<u32>, Option<u32>)>>,
}

/// How an x86-64 Store function restores its instance registers after a potentially
/// cross-instance call. This changes native code size and call cost, preserving the Store ABI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StoreContextRestore {
    /// Emit a save and restore at each call site.
    #[default]
    Inline,
    /// Save the context once per frame and call one restore sequence per function.
    Shared,
}

/// Checked `Ctx` layout consumed by `lower.rs` and `runtime.rs`.
#[derive(Clone, Debug)]
pub struct CtxLayout {
    pub pinned_global: Option<u32>,
    /// Optional 2nd hottest mutable scalar global pinned in `R13` when `fixed_mem_bytes.is_some()`.
    pub pinned_global_2: Option<u32>,
    /// `Some(fixed_bytes)` iff memory 0 is fixed-size (`min == max`), freeing `R13` as a 4th callee-saved GP reg.
    pub fixed_mem_bytes: Option<u64>,
    /// Minimum guaranteed byte length of linear memory 0 (`min_pages << mem_page_size_log2`; never shrinks).
    pub mem_min_bytes: u64,
    /// Base-2 logarithm of linear memory 0 page size (`0` = 1-byte pages, `16` = 64 KiB pages).
    pub mem_page_size_log2: u8,
    /// `true` iff linear memory 0 uses 64-bit (`memory64`) addressing.
    pub memory64: bool,
    /// `true` iff linear memory 0 reserves an `8 GiB + 64 KiB` `PROT_NONE` guard region with
    /// a `SIGSEGV` handler for `memory32` (default on standalone `ET_EXEC`; opt-in via
    /// `--guard-pages` on `--cdylib`).
    pub use_guard_pages: bool,
    /// Emit hardware speculation barriers after guest bounds and dispatch checks.
    pub spectre_mitigations: bool,
    /// Capture DWARF `.eh_frame` unwind metadata and `.debug_line` prologue-end offsets.
    pub debug_info: bool,
    /// Emit native backedge fuel metering checks against `[store_ptr + STORE_OFF_FUEL]` (`StoreCdylib`).
    pub consume_fuel: bool,
    pub global_offs: Vec<i32>,
    pub table_lens: Vec<u32>,
    pub table_is64: Vec<bool>,
    pub extern_tables: BTreeMap<u32, (i32, u32)>,
    /// Dynamically mutable/growable tables: `table_idx -> (ctx_desc_off, min_len, eff_max_len)`.
    /// Each 24-byte `Ctx` descriptor holds `+0: ptr (u64), +8: cur_len (u32), +12: max_len (u32), +16: reserve_bytes (u64)`.
    pub dyn_tables: BTreeMap<u32, (i32, u32, u32)>,
    /// `Some(off)` when module uses `memory.init`/`data.drop`: 1 byte per data segment (`1` = dropped).
    pub data_dropped_off: Option<i32>,
    /// `Some(off)` when module uses `table.init`/`elem.drop`: 1 byte per elem segment (`1` = dropped).
    pub elem_dropped_off: Option<i32>,
    /// `.rodata` offset of `u32 func_canon_sig[n_total]` (non-zero iff `module.uses_dyn_ci`).
    pub func_sig_ro_off: u32,
    /// `.rodata` offset of `i32 func_addr_rel[n_total]` (non-zero iff `module.uses_dyn_ci`).
    pub func_addr_ro_off: u32,
    /// `.rodata` offset of passive data descriptor table (`data_seg_count` × 8B `(rel_off, byte_len)`).
    pub passive_data_table_off: u32,
    /// Byte offsets into `Ctx` for 32-byte descriptors `(base, len, max_pages, reserve_bytes)`
    /// of additional linear memories `1..N` (empty for 0/1-memory modules).
    pub extra_mem_offs: Vec<i32>,
    /// `memory64` flag for each extra linear memory `1..N`.
    pub extra_mem_is64: Vec<bool>,
    /// Minimum guaranteed byte length (`min_pages << page_size_log2`) for each extra linear memory `1..N`.
    pub extra_mem_min_bytes: Vec<u64>,
    /// Base-2 logarithm of page size (`0` or `16`) for each extra linear memory `1..N`.
    pub extra_mem_page_size_log2: Vec<u8>,
    /// `true` iff extra linear memory `1..N` is a host-bound read-only view (`squid:host_ro*`).
    pub extra_mem_host_ro: Vec<bool>,
    /// `Some(off)` when module uses Wasm `exception_handling` (`+0: active_exn, +8: slab_ptr, +16: slab_cursor, +24: slab_cap`).
    pub exn_state_off: Option<i32>,
    /// Per-tag payload field `(Ty, offset)` list and 16B-aligned total record size (empty for non-EH modules).
    pub tag_layouts: Vec<(Vec<(ir::Ty, i32)>, u32)>,
    pub ci_tables: Vec<CiTableLayout>,
    /// Present only for `--pgo-gen` instrumented builds; `None` for normal and `--pgo-use` builds.
    pub pgo_gen: Option<PgoGenLayout>,
    /// Present only when `module.uses_gc == true`; `None` for non-GC modules (zero overhead).
    pub gc: Option<gc_rt::GcCtxLayout>,
    /// `true` iff compiled for multi-module `X64Target::StoreCdylib`.
    pub is_store: bool,
    pub store_context_restore: StoreContextRestore,
    /// Number of imported globals (`0..imported_global_count` hold `*mut u8` pointers in `Ctx`).
    pub imported_global_count: u32,
    pub total_bytes: usize,
}

impl CtxLayout {
    pub(crate) fn with_spectre_mitigations(mut self, enabled: bool) -> Self {
        self.spectre_mitigations = enabled;
        self.use_guard_pages &= !enabled;
        self
    }

    pub(crate) fn with_guard_pages(mut self, enabled: bool, has_memory: bool) -> Self {
        if enabled
            && !self.memory64
            && has_memory
            && !self.spectre_mitigations
            && self.mem_page_size_log2 == 16
        {
            self.use_guard_pages = true;
        }
        self
    }

    /// Reserves an 8-byte `Ctx` slot for `--pgo-gen` and records the `PgoGenLayout`.
    pub(crate) fn with_pgo_gen(
        mut self,
        payload_bytes: usize,
        alloc_bytes: usize,
        n_defs: u32,
        n_ci_sites: u32,
        module_hash_lo: u64,
        path_ro_off: u32,
    ) -> Result<Self, String> {
        let cur = self.total_bytes;
        let ctx_ptr_off = i32::try_from(cur).map_err(|_| "x64: Ctx pgo_gen offset exceeds i32")?;
        let next = cur
            .checked_add(8)
            .and_then(|v| align_up_checked(v, 4096).ok())
            .ok_or("x64: Ctx size overflow with pgo_gen")?;
        if next > MAX_CTX_BYTES {
            return Err(format!(
                "x64: page-aligned Ctx size ({next} B) exceeds cap {MAX_CTX_BYTES} B"
            ));
        }
        self.pgo_gen = Some(PgoGenLayout {
            ctx_ptr_off,
            payload_bytes,
            alloc_bytes,
            n_defs,
            n_ci_sites,
            n_edges: 0,
            module_hash_lo,
            path_ro_off,
            edge_meta_ro_off: 0,
            func_cond_edges: Vec::new(),
        });
        self.total_bytes = next;
        Ok(self)
    }

    /// Finalizes `WTPGO2` edge counter metadata and buffer sizes after post-Stage-2 edge assignment.
    pub(crate) fn finalize_pgo_v2_edges(
        &mut self,
        n_edges: u32,
        edge_meta_ro_off: u32,
        func_cond_edges: Vec<Vec<(Option<u32>, Option<u32>)>>,
    ) -> Result<(), String> {
        let Some(ref mut pgo) = self.pgo_gen else {
            return Ok(());
        };
        let (payload_bytes, alloc_bytes) =
            crate::pgo::compute_pgo_v2_buffer_sizes(pgo.n_defs, pgo.n_ci_sites, n_edges)?;
        pgo.payload_bytes = payload_bytes;
        pgo.alloc_bytes = alloc_bytes;
        pgo.n_edges = n_edges;
        pgo.edge_meta_ro_off = edge_meta_ro_off;
        pgo.func_cond_edges = func_cond_edges;
        Ok(())
    }

    /// Returns the `Ctx` byte offset of memory `mem`'s 32-byte descriptor (`0` for memory 0).
    #[inline]
    pub fn mem_desc_off(&self, mem: u32) -> i32 {
        if mem == 0 {
            0
        } else {
            self.extra_mem_offs[(mem as usize) - 1]
        }
    }

    /// Returns `true` iff linear memory `mem` uses 64-bit (`memory64`) addressing.
    #[inline]
    pub fn mem_is64(&self, mem: u32) -> bool {
        if mem == 0 {
            self.memory64
        } else {
            self.extra_mem_is64[(mem as usize) - 1]
        }
    }

    /// Returns the minimum guaranteed byte length of linear memory `mem`.
    #[inline]
    pub fn mem_min_bytes_idx(&self, mem: u32) -> u64 {
        if mem == 0 {
            self.mem_min_bytes
        } else {
            self.extra_mem_min_bytes[(mem as usize) - 1]
        }
    }

    /// Returns `page_size_log2` (`0` or `16`) for linear memory `mem`.
    #[inline]
    pub fn mem_page_size_log2(&self, mem: u32) -> u8 {
        if mem == 0 {
            self.mem_page_size_log2
        } else {
            self.extra_mem_page_size_log2[(mem as usize) - 1]
        }
    }

    /// Returns `true` iff table `tbl` uses 64-bit (`table64`) indexing.
    #[inline]
    pub fn table_is_64(&self, tbl: u32) -> bool {
        self.table_is64.get(tbl as usize).copied().unwrap_or(false)
    }

    /// Computes checked byte offsets for all non-folded globals and mutable `externref` tables,
    /// rounding `total_bytes` up to a 4 KiB page and enforcing `total_bytes <= MAX_CTX_BYTES`.
    pub fn compute(module: &X64Module, ci_tables: Vec<CiTableLayout>) -> Result<Self, String> {
        let is_store = module.target == X64Target::StoreCdylib;
        let imported_global_count = module.imported_globals.len() as u32;
        let mut cur = CTX_HEADER_BYTES;
        let mut global_offs = Vec::with_capacity(module.globals.len());
        for (k, &(vt, _)) in module.globals.iter().enumerate() {
            if module.global_consts[k].is_some() {
                global_offs.push(-1);
                continue;
            }
            let (align, size) = if is_store && k < module.imported_globals.len() {
                // Imported global slot in `StoreCdylib` holds an 8-byte `*mut u8` pointer to the owning cell.
                (8usize, 8usize)
            } else if vt == ValType::V128 {
                (16usize, 16usize)
            } else {
                (8usize, 8usize)
            };
            cur = align_up_checked(cur, align)?;
            let off = i32::try_from(cur).map_err(|_| "x64: Ctx global offset exceeds i32")?;
            cur = cur.checked_add(size).ok_or("x64: Ctx size overflow")?;
            if cur > MAX_CTX_BYTES {
                return Err(format!(
                    "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                ));
            }
            global_offs.push(off);
        }
        let mut extern_tables = BTreeMap::new();
        if !is_store {
            for (&tbl, &len) in &module.mut_extern_tables {
                cur = align_up_checked(cur, 8)?;
                let off =
                    i32::try_from(cur).map_err(|_| "x64: Ctx extern table offset exceeds i32")?;
                let bytes = (len as usize)
                    .checked_mul(8)
                    .ok_or("x64: Ctx extern table size overflow")?;
                cur = cur.checked_add(bytes).ok_or("x64: Ctx size overflow")?;
                if cur > MAX_CTX_BYTES {
                    return Err(format!(
                        "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                    ));
                }
                extern_tables.insert(tbl, (off, len));
            }
        }
        let mut dyn_tables = BTreeMap::new();
        for (&tbl, meta) in &module.dyn_tables {
            if is_store {
                // In `StoreCdylib`, `StoreTableDesc*` lives in `OFF_STORE_TABLE_DESCS[tbl]`.
                dyn_tables.insert(tbl, (tbl as i32, meta.min_len, meta.eff_max_len));
            } else {
                cur = align_up_checked(cur, 8)?;
                let off =
                    i32::try_from(cur).map_err(|_| "x64: Ctx dyn table offset exceeds i32")?;
                cur = cur.checked_add(24).ok_or("x64: Ctx size overflow")?;
                if cur > MAX_CTX_BYTES {
                    return Err(format!(
                        "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                    ));
                }
                dyn_tables.insert(tbl, (off, meta.min_len, meta.eff_max_len));
            }
        }
        let mut extra_mem_offs = Vec::with_capacity(module.extra_memories.len());
        let mut extra_mem_is64 = Vec::with_capacity(module.extra_memories.len());
        let mut extra_mem_min_bytes = Vec::with_capacity(module.extra_memories.len());
        let mut extra_mem_page_size_log2 = Vec::with_capacity(module.extra_memories.len());
        let mut extra_mem_host_ro = Vec::with_capacity(module.extra_memories.len());
        for (emi, em) in module.extra_memories.iter().enumerate() {
            if is_store {
                // In `StoreCdylib`, `StoreMemDesc*` lives in `OFF_STORE_MEM_DESCS[mem_idx]`.
                extra_mem_offs.push((emi + 1) as i32);
            } else {
                cur = align_up_checked(cur, 8)?;
                let off =
                    i32::try_from(cur).map_err(|_| "x64: Ctx extra-memory offset exceeds i32")?;
                cur = cur.checked_add(32).ok_or("x64: Ctx size overflow")?;
                if cur > MAX_CTX_BYTES {
                    return Err(format!(
                        "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                    ));
                }
                extra_mem_offs.push(off);
            }
            extra_mem_is64.push(em.memory64);
            extra_mem_min_bytes.push(em.min_pages.saturating_mul(1u64 << em.page_size_log2));
            extra_mem_page_size_log2.push(em.page_size_log2);
            extra_mem_host_ro.push(em.host_ro);
        }
        let exn_state_off = if module.uses_exceptions {
            if is_store {
                Some(0)
            } else {
                cur = align_up_checked(cur, 8)?;
                let off =
                    i32::try_from(cur).map_err(|_| "x64: Ctx exception offset exceeds i32")?;
                cur = cur.checked_add(32).ok_or("x64: Ctx size overflow")?;
                if cur > MAX_CTX_BYTES {
                    return Err(format!(
                        "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                    ));
                }
                Some(off)
            }
        } else {
            None
        };
        let data_dropped_off = if module.uses_bulk_data {
            cur = align_up_checked(cur, 8)?;
            let off = i32::try_from(cur).map_err(|_| "x64: Ctx data_dropped offset exceeds i32")?;
            cur = cur
                .checked_add(module.data_seg_count.max(1))
                .ok_or("x64: Ctx size overflow")?;
            if cur > MAX_CTX_BYTES {
                return Err(format!(
                    "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                ));
            }
            Some(off)
        } else {
            None
        };
        let elem_dropped_off = if module.uses_bulk_elem {
            cur = align_up_checked(cur, 8)?;
            let off = i32::try_from(cur).map_err(|_| "x64: Ctx elem_dropped offset exceeds i32")?;
            cur = cur
                .checked_add(module.elem_segs.len().max(1))
                .ok_or("x64: Ctx size overflow")?;
            if cur > MAX_CTX_BYTES {
                return Err(format!(
                    "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                ));
            }
            Some(off)
        } else {
            None
        };
        let gc = if module.uses_gc {
            let gc_state_off = if is_store {
                0
            } else {
                cur = align_up_checked(cur, 16)?;
                let off = i32::try_from(cur).map_err(|_| "x64: Ctx GC offset exceeds i32")?;
                cur = cur
                    .checked_add(gc_rt::GC_STATE_BYTES)
                    .ok_or("x64: Ctx size overflow")?;
                if cur > MAX_CTX_BYTES {
                    return Err(format!(
                        "x64: Ctx layout ({cur} B) exceeds cap {MAX_CTX_BYTES} B"
                    ));
                }
                off
            };
            Some(gc_rt::GcCtxLayout {
                gc_state_off,
                init_heap_bytes: module::DEFAULT_GC_INIT_HEAP_BYTES,
                max_heap_bytes: module::DEFAULT_GC_MAX_HEAP_BYTES,
                gc_elem_buf_bytes: 0,
                type_desc_ro_off: 0,
                func_canon_ro_off: 0,
                gc_elem_desc_ro_off: 0,
                gc_root_globals_ro_off: 0,
                gc_root_globals_count: 0,
                gc_root_inline_tables_ro_off: 0,
                gc_root_inline_tables_count: 0,
                gc_root_dyn_tables_ro_off: 0,
                gc_root_dyn_tables_count: 0,
                gc_root_exn_tags_ro_off: 0,
                has_traced_exn_tags: false,
                passive_gc_elem_offs: Vec::new(),
            })
        } else {
            None
        };
        let mut ci_tables = ci_tables;
        for (ci_sig, ci_lay) in module.ci_sigs.iter().zip(&mut ci_tables) {
            if ci_sig.is_dynamic {
                ci_lay.dyn_table_desc_off = dyn_tables[&ci_sig.table].0;
                ci_lay.canon_sig = ci_sig.canon_sig;
            }
        }
        let tag_layouts = (0..module.tags.len() as u32)
            .map(|t| module.tag_payload_layout(t))
            .collect();
        let total_bytes = align_up_checked(cur, 4096)?;
        if total_bytes > MAX_CTX_BYTES {
            return Err(format!(
                "x64: page-aligned Ctx size ({total_bytes} B) exceeds cap {MAX_CTX_BYTES} B"
            ));
        }
        Ok(Self {
            pinned_global: module.pinned_global,
            pinned_global_2: module.pinned_global_2,
            fixed_mem_bytes: module.fixed32,
            mem_min_bytes: module.mem_min_bytes(0),
            mem_page_size_log2: module.memory_page_size_log2,
            memory64: module.memory64,
            use_guard_pages: module.target == X64Target::StandaloneExec
                && !module.memory64
                && module.memory.is_some()
                && module.memory_page_size_log2 == 16,
            spectre_mitigations: false,
            debug_info: false,
            consume_fuel: false,
            store_context_restore: StoreContextRestore::Inline,
            global_offs,
            table_lens: module.table_lens.clone(),
            table_is64: module.table_is64.clone(),
            extern_tables,
            dyn_tables,
            data_dropped_off,
            elem_dropped_off,
            func_sig_ro_off: 0,
            func_addr_ro_off: 0,
            passive_data_table_off: 0,
            extra_mem_offs,
            extra_mem_is64,
            extra_mem_min_bytes,
            extra_mem_page_size_log2,
            extra_mem_host_ro,
            exn_state_off,
            tag_layouts,
            ci_tables,
            pgo_gen: None,
            gc,
            is_store,
            imported_global_count,
            total_bytes,
        })
    }
}

#[inline]
pub(super) fn align_up_checked(v: usize, align: usize) -> Result<usize, String> {
    let mask = align - 1;
    v.checked_add(mask)
        .map(|x| x & !mask)
        .ok_or_else(|| "x64: layout size overflow".to_string())
}
