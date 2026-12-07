//! Self-contained pure-Rust (`#![forbid(unsafe_code)]`) Wasm -> Linux AArch64 (`EM_AARCH64`)
//! AOT compiler (`wtime-aot --backend aarch64`).
//!
//! Shares the target-independent decoding, incremental validation, admission, SSA IR lowering,
//! Stage 2 optimizer (inlining, LICM, GVN/BCE, loop versioning, loop rotation, boundary-clamp
//! peeling, byte-sum & 3-tap blur vectorization, and bit-exact `f64x2`/`f64x4` SLP), and SSA
//! verifier with `--backend x64`, then performs AArch64 register allocation, ARMv8-A/NEON
//! lowering, per-function incremental caching (`a64-inc`), standalone guard-page BCE +
//! WASI/Goose/Ryū runtime emission, and ELF64 `ET_DYN` / `ET_EXEC` linking with zero external
//! toolchain dependencies.

pub mod asm;
pub mod elf;
pub mod inc_cache;
pub mod lower;
mod outline;
pub mod regalloc;
pub mod runtime;
pub mod simd_lower;
pub mod standalone_rt;
pub mod store_rt;
#[cfg(test)]
mod tests_aarch64;

use std::cmp::Reverse;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use asm::{A64Asm, A64RelocTarget, patch_a64_relocs, patch_a64_relocs_in_slice};
use elf::{A64ElfExecLayout, A64ElfSoLayout};
use inc_cache::{
    A64IncCacheData, CachedA64Fn, compute_a64_abi_hash, compute_a64_shell_salt, has_a64_val_index,
    load_a64_inc_cache_checked, load_a64_val_index, save_a64_inc_cache, save_a64_val_index,
    try_build_cached_a64_fn,
};
use lower::{
    Fragment, FragmentOffset, SGP3, StartupCode, lower_ir_to_aarch64_with_budget,
    lower_ir_to_aarch64_with_startup,
};
use regalloc::{
    A64AllocConfig, A64AllocResult, A64RegAllocScratch, allocate_with_config_and_scratch,
    allocate_with_config_pgo_and_scratch,
};
use runtime::{
    emit_a64_cdylib_import_trampoline, emit_a64_exports, emit_a64_helper_host_call,
    emit_a64_helper_read_global, emit_a64_helpers,
};
use standalone_rt::{
    emit_a64_helper_goose_fmt_float, emit_a64_helper_standalone_fs,
    emit_a64_helper_standalone_reserve_copy, emit_a64_standalone_import_trampoline,
    emit_a64_standalone_start,
};

use crate::x64::dwarf::{DebugFnInput, DwarfArch, build_debug_line, plan_eh_frame};
use crate::x64::elf::{DebugSections, ExportDef};
use crate::x64::gc_rt;
use crate::x64::inc_cache::{
    self as x64_inc, ValBodyEntry, ValIndexData, hash_callee_effects,
    scan_wasm_shell_and_body_spans,
};
use crate::x64::ir::{
    CTX_FLAG_TAIL_SWITCH, IrFunc, OptIrScratch, Term, lower_wasm_to_ir_with_budget_and_scratch,
};
use crate::x64::lower::TargetIsa;
use crate::x64::module::{
    self as x64_mod, BodyAdmitSummary, CompileBudget, MAX_TOTAL_CODE_BYTES, MAX_TOTAL_RODATA_BYTES,
    X64Module, X64Target, admit_x64_module_for_target_with_summaries, x64_validate_features,
    x64_validate_limits,
};
use crate::x64::opt::{
    self, FnOwnEffects, InlineMode, ModuleEffects, Stage2Scratch,
    compute_module_effects_from_summaries, inline_small_helpers, optimize_func_stage2_with_fuel,
    optimize_func_stage2_with_pgo, try_compute_fn_own_effects,
};
use crate::x64::runtime::{EXPORT_NAMES, RuntimeTables, TRAP_MESSAGES, global_kind_code};
use crate::x64::store_rt as x64_store_rt;
use crate::x64::verify::verify_ir;
use crate::x64::{
    CiTableLayout, CtxLayout, HELPER_GOOSE_FMT_FLOAT, HELPER_HOST_CALL, HELPER_READ_GLOBAL,
    HELPER_STANDALONE_FS, HELPER_STANDALONE_RESERVE_COPY, MAX_WASM_BYTES_X64, NUM_HELPERS,
    NativeOutlinePlan, NativeStartupFunctionRange, NativeStartupLayout, NativeStartupPlan,
    X64CompileError,
};

const HELPER_STORE_BUMP: u32 = NUM_HELPERS as u32;
const HELPER_STORE_COLLECT_COMMON: u32 = HELPER_STORE_BUMP + 1;

const FIRST_OUTLINE_HELPER: u32 = HELPER_STORE_COLLECT_COMMON + 1;

/// Compilation options for `--backend aarch64`.
#[derive(Clone, Debug)]
pub struct A64CompileOptions {
    pub target: X64Target,
    pub optimize: bool,
    /// Limit inlining and share non-loop fixed allocation sequences.
    pub optimize_for_size: bool,
    /// Run SSA IR verification (`verify_ir`) after Stage 2 optimization (default `true`).
    pub verify: bool,
    /// Store cross-instance call context restoration strategy.
    pub store_context_restore: crate::x64::StoreContextRestore,
    /// Worker thread count (`0` = automatic up to available CPU cores).
    pub jobs: usize,
    pub deadline: Option<Instant>,
    /// Opt-in `8 GiB + 64 KiB` `PROT_NONE` guard pages + chained `SIGSEGV` handler for
    /// `--cdylib` `memory32` modules (mutually exclusive with `spectre_mitigations`).
    pub guard_pages: bool,
    /// Emit speculation barriers and keep software bounds checks through lowering.
    pub spectre_mitigations: bool,
    /// Optional per-function incremental cache directory (`<cache>/a64-inc`).
    pub inc_cache_dir: Option<PathBuf>,
    /// Generator build fingerprint bound into incremental cache keys.
    pub gen_fingerprint: [u8; 32],
    /// Optional `--pgo-gen` profile output path (mutually exclusive with `pgo_use`/`pgo_profile`).
    pub pgo_gen_path: Option<PathBuf>,
    /// Optional verified `WTPGO1`/`WTPGO2` profile (`--pgo-use`) driving devirt, inlining, and `.text` layout.
    pub pgo_use: Option<crate::pgo::PgoProfile>,
    /// Optional shared verified `WTPGO1`/`WTPGO2` profile (mutually exclusive with `pgo_use`/`pgo_gen_path`).
    pub pgo_profile: Option<Arc<crate::pgo::PgoProfile>>,
    /// Initial Wasm GC semi-space heap size in bytes (`0` = default 4 MiB).
    pub gc_initial_heap_bytes: u64,
    /// Maximum Wasm GC semi-space heap size in bytes (`0` = default 512 MiB).
    pub gc_max_heap_bytes: u64,
    /// Emit opt-in DWARF `.eh_frame` unwind tables and `.debug_line` PC-to-Wasm-offset mappings (default `false`).
    pub debug_info: bool,
    /// Opt-in native backedge fuel metering on `StoreCdylib` (default `false` — zero overhead when disabled).
    pub consume_fuel: bool,
    /// Opt-in cross-module pure-leaf import inlining declarations (default empty).
    pub cross_module_inlines: Vec<crate::x64::CrossModuleInline>,
}

impl Default for A64CompileOptions {
    fn default() -> Self {
        Self {
            target: X64Target::Cdylib,
            optimize: true,
            optimize_for_size: false,
            verify: true,
            store_context_restore: crate::x64::StoreContextRestore::Inline,
            jobs: 0,
            deadline: None,
            guard_pages: false,
            spectre_mitigations: false,
            inc_cache_dir: None,
            gen_fingerprint: [0u8; 32],
            pgo_gen_path: None,
            pgo_use: None,
            pgo_profile: None,
            gc_initial_heap_bytes: 0,
            gc_max_heap_bytes: 0,
            debug_info: false,
            consume_fuel: false,
            cross_module_inlines: Vec::new(),
        }
    }
}

impl A64CompileOptions {
    /// Returns the active PGO profile supplied via `pgo_profile` or `pgo_use`.
    pub fn effective_pgo_profile(&self) -> Option<&crate::pgo::PgoProfile> {
        self.pgo_profile.as_deref().or(self.pgo_use.as_ref())
    }
}

// The shared inliner accepts a per-callee exclusion mask. Keep the actual SCC
// membership for interprocedural analysis and cache topology.
fn inline_exclusions<'a>(
    cyclic: &'a [bool],
    eligible: &[bool],
    size: bool,
) -> std::borrow::Cow<'a, [bool]> {
    if size {
        cyclic
            .iter()
            .zip(eligible)
            .map(|(&cycle, &ok)| cycle || !ok)
            .collect()
    } else {
        cyclic.into()
    }
}

fn host_ro_mask(layout: &CtxLayout, optimize: bool) -> u64 {
    if !optimize || layout.is_store {
        return 0;
    }
    layout
        .extra_mem_host_ro
        .iter()
        .enumerate()
        .fold(0, |mask, (i, &ro)| mask | (u64::from(ro) << i))
}

fn resolve_a64_jobs(jobs: usize) -> usize {
    if jobs > 0 {
        return jobs.min(64);
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(16)
}

/// Compiled AArch64 artifact details (used by both ELF emission and the in-process AArch64 test oracle).
#[cfg(test)]
pub struct A64CompiledImage {
    pub elf: Vec<u8>,
    pub rodata_vaddr: u64,
    pub text_vaddr: u64,
    pub rodata: Vec<u8>,
    pub text: Vec<u8>,
    pub export_vaddrs: Vec<(String, u64)>,
    pub entry_vaddr: Option<u64>,
    pub inc_reused_funcs: usize,
}

fn align_up(v: usize, a: usize) -> usize {
    let m = a - 1;
    (v + m) & !m
}

fn append_rodata(rodata: &mut Vec<u8>, align: usize, bytes: &[u8]) -> Result<u32, String> {
    let pad = (align - (rodata.len() & (align - 1))) & (align - 1);
    if rodata.len() + pad + bytes.len() > MAX_TOTAL_RODATA_BYTES {
        return Err("aarch64: .rodata exceeds cap".into());
    }
    rodata.resize(rodata.len() + pad, 0);
    let off = rodata.len() as u32;
    rodata.extend_from_slice(bytes);
    Ok(off)
}

/// Maximum resident snapshots retained per cache table in [`A64AotSession`].
const MAX_A64_SESSION_SNAPSHOTS: usize = 16;

#[derive(Default)]
struct A64SessionState {
    /// Warm `.vidx` validation/admission snapshots keyed by `shell_hash` (MRU at back).
    vidx_entries: Vec<([u8; 32], Arc<ValIndexData>)>,
    /// Warm `A64IncCacheData` function snapshots keyed by `abi_hash` (MRU at back).
    inc_entries: Vec<([u8; 32], Arc<A64IncCacheData>)>,
}

/// Thread-safe resident in-memory incremental AArch64 AOT compilation session
/// (`#![forbid(unsafe_code)]`).
///
/// Holds warm `A64IncCacheData` and `.vidx` snapshots in RAM keyed by cache hash so embedding
/// hosts can perform 1-function incremental AArch64 rebuilds completely in memory with zero disk
/// `.bin`/`.vidx` reload I/O and 100% byte-identical ELF parity against fresh cold builds.
pub struct A64AotSession {
    state: RwLock<A64SessionState>,
    last_reused_funcs: AtomicUsize,
}

impl Default for A64AotSession {
    fn default() -> Self {
        Self::new()
    }
}

impl A64AotSession {
    /// Creates an empty resident AArch64 compilation session.
    pub fn new() -> Self {
        Self {
            state: RwLock::new(A64SessionState::default()),
            last_reused_funcs: AtomicUsize::new(0),
        }
    }

    /// Compiles Wasm module bytes into a self-contained Linux AArch64 ELF64 image
    /// (`Cdylib`, `StoreCdylib`, or `StandaloneExec`), reusing warm in-memory `.vidx` and
    /// `a64-inc` function snapshots whenever available and updating the session cache on
    /// completion.
    pub fn compile_aarch64(
        &self,
        wasm: &[u8],
        opts: &A64CompileOptions,
    ) -> Result<Vec<u8>, X64CompileError> {
        compile_wasm_to_aarch64_detailed(
            wasm,
            opts,
            &[],
            &NativeOutlinePlan::default(),
            None,
            Some(self),
        )
        .map(|d| d.elf)
    }

    #[cfg(test)]
    pub fn compile_aarch64_for_test(
        &self,
        wasm: &[u8],
        opts: &A64CompileOptions,
    ) -> Result<A64CompiledImage, X64CompileError> {
        compile_wasm_to_aarch64_detailed(
            wasm,
            opts,
            &[],
            &NativeOutlinePlan::default(),
            None,
            Some(self),
        )
        .map(Into::into)
    }

    /// Returns the number of defined functions reused from the resident cache on the most recent
    /// `compile_aarch64` call.
    pub fn last_reused_funcs(&self) -> usize {
        self.last_reused_funcs.load(Ordering::Acquire)
    }

    /// Evicts all resident snapshots held by this session.
    pub fn clear(&self) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        st.vidx_entries.clear();
        st.inc_entries.clear();
        self.last_reused_funcs.store(0, Ordering::Release);
    }

    fn get_vidx(&self, shell_hash: &[u8; 32]) -> Option<Arc<ValIndexData>> {
        let st = self.state.read().unwrap_or_else(|g| g.into_inner());
        st.vidx_entries
            .iter()
            .rev()
            .find(|(k, _)| k == shell_hash)
            .map(|(_, v)| Arc::clone(v))
    }

    fn put_vidx(&self, shell_hash: [u8; 32], vidx: Arc<ValIndexData>) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        if let Some(pos) = st.vidx_entries.iter().position(|(k, _)| *k == shell_hash) {
            st.vidx_entries.remove(pos);
        } else if st.vidx_entries.len() >= MAX_A64_SESSION_SNAPSHOTS {
            st.vidx_entries.remove(0);
        }
        st.vidx_entries.push((shell_hash, vidx));
    }

    fn get_inc(&self, abi_hash: &[u8; 32]) -> Option<Arc<A64IncCacheData>> {
        let st = self.state.read().unwrap_or_else(|g| g.into_inner());
        st.inc_entries
            .iter()
            .rev()
            .find(|(k, _)| k == abi_hash)
            .map(|(_, v)| Arc::clone(v))
    }

    fn put_inc(&self, abi_hash: [u8; 32], data: Arc<A64IncCacheData>) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        if let Some(pos) = st.inc_entries.iter().position(|(k, _)| *k == abi_hash) {
            st.inc_entries.remove(pos);
        } else if st.inc_entries.len() >= MAX_A64_SESSION_SNAPSHOTS {
            st.inc_entries.remove(0);
        }
        st.inc_entries.push((abi_hash, data));
    }

    fn set_last_reused_funcs(&self, reused: usize) {
        self.last_reused_funcs.store(reused, Ordering::Release);
    }
}

/// Compiles a WebAssembly module directly to a Linux AArch64 ELF64 `.so` (`Cdylib` or
/// `StoreCdylib`) or standalone static executable (`StandaloneExec`).
pub fn compile_wasm_to_aarch64(
    wasm: &[u8],
    opts: &A64CompileOptions,
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_aarch64_detailed(wasm, opts, &[], &NativeOutlinePlan::default(), None, None)
        .map(|d| d.elf)
}

/// Compiles a WebAssembly module directly to a Linux AArch64 ELF64 `.so` (`Cdylib` or
/// `StoreCdylib`), returning the complete `.so` image bytes.
pub fn compile_wasm_to_aarch64_so(
    wasm: &[u8],
    opts: &A64CompileOptions,
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_aarch64(wasm, opts)
}

/// Places the listed zero-based defined function ordinals first in `.text` and
/// function-local `.rodata`, followed by the remaining definitions in ordinal order.
/// This takes precedence over PGO and `squid:cold` text placement.
pub fn compile_wasm_to_aarch64_so_with_layout(
    wasm: &[u8],
    opts: &A64CompileOptions,
    defined_order: &[u32],
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_aarch64_so_with_layout_and_outline(
        wasm,
        opts,
        defined_order,
        &NativeOutlinePlan::default(),
    )
}

/// Shares checked sequences from exact finalized, pre-link AArch64 Store bodies.
pub fn compile_wasm_to_aarch64_so_with_layout_and_outline(
    wasm: &[u8],
    opts: &A64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_aarch64_detailed(wasm, opts, defined_order, outline, None, None).map(|d| d.elf)
}

/// Compiles an AArch64 Store image and captures exact ELF file ranges for startup profiling.
/// A plan places selected entry fragments before unselected definitions and
/// appends the cold fragments to the end of guest code. An absent plan
/// captures the normal layout.
pub fn compile_wasm_to_aarch64_so_with_startup_layout(
    wasm: &[u8],
    opts: &A64CompileOptions,
    defined_order: &[u32],
    startup: Option<&NativeStartupPlan>,
) -> Result<(Vec<u8>, NativeStartupLayout), X64CompileError> {
    compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
        wasm,
        opts,
        defined_order,
        &NativeOutlinePlan::default(),
        startup,
    )
}

/// Packs startup fragments and shares checked instruction sequences. Outline digests
/// and offsets use the unoutlined entry followed by cold code, before module relocations.
pub fn compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
    wasm: &[u8],
    opts: &A64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<&NativeStartupPlan>,
) -> Result<(Vec<u8>, NativeStartupLayout), X64CompileError> {
    if opts.target != X64Target::StoreCdylib {
        return Err(X64CompileError::Failed(
            "startup layout requires StoreCdylib".into(),
        ));
    }
    if let Some(plan) = startup {
        plan.check_input(wasm).map_err(X64CompileError::Failed)?;
    }
    let mut ranges = NativeStartupLayout::default();
    let output = compile_wasm_to_aarch64_detailed(
        wasm,
        opts,
        defined_order,
        outline,
        Some((startup, &mut ranges)),
        None,
    )?;
    Ok((output.elf, ranges))
}

type StartupBuild<'a> = (Option<&'a NativeStartupPlan>, &'a mut NativeStartupLayout);

#[derive(Default)]
struct ColdPlacement {
    text: usize,
    rodata: u32,
    first_safepoint: usize,
}

fn fragment_offset(offset: FragmentOffset, entry: usize, cold: usize) -> usize {
    offset.offset
        + match offset.fragment {
            Fragment::Entry => entry,
            Fragment::Cold => cold,
        }
}

/// Relax a reserved cross-fragment transfer to a direct B where possible.
/// The ADRP + ADD + BR form covers the full permitted .text size.
fn patch_fragment_branch(branch: &mut [u8], pc: u64, target: u64) {
    let displacement = (target as i64 - pc as i64) >> 2;
    let (first, second) = if (-(1 << 25)..(1 << 25)).contains(&displacement) {
        branch[8..12].copy_from_slice(&0xd503_201fu32.to_le_bytes());
        (
            0x1400_0000 | (displacement as u32 & 0x03ff_ffff),
            0xd503_201f,
        )
    } else {
        let pages = ((target >> 12) as i64 - (pc >> 12) as i64) as u32;
        let reg = u32::from(SGP3.id());
        (
            0x9000_0000 | ((pages & 3) << 29) | (((pages >> 2) & 0x7_ffff) << 5) | reg,
            0x9100_0000 | (((target as u32) & 0xfff) << 10) | (reg << 5) | reg,
        )
    };
    branch[..4].copy_from_slice(&first.to_le_bytes());
    branch[4..8].copy_from_slice(&second.to_le_bytes());
}

struct A64BuildOutput {
    elf: Vec<u8>,
    #[cfg(test)]
    rodata_vaddr: u64,
    #[cfg(test)]
    text_vaddr: u64,
    #[cfg(test)]
    rodata: Vec<u8>,
    #[cfg(test)]
    text: Vec<u8>,
    #[cfg(test)]
    export_vaddrs: Vec<(String, u64)>,
    #[cfg(test)]
    entry_vaddr: Option<u64>,
    #[cfg(test)]
    inc_reused_funcs: usize,
}

#[cfg(test)]
pub fn compile_wasm_to_aarch64_for_test(
    wasm: &[u8],
    opts: &A64CompileOptions,
) -> Result<A64CompiledImage, X64CompileError> {
    compile_wasm_to_aarch64_detailed(wasm, opts, &[], &NativeOutlinePlan::default(), None, None)
        .map(Into::into)
}

#[cfg(test)]
impl From<A64BuildOutput> for A64CompiledImage {
    fn from(d: A64BuildOutput) -> Self {
        Self {
            elf: d.elf,
            rodata_vaddr: d.rodata_vaddr,
            text_vaddr: d.text_vaddr,
            rodata: d.rodata,
            text: d.text,
            export_vaddrs: d.export_vaddrs,
            entry_vaddr: d.entry_vaddr,
            inc_reused_funcs: d.inc_reused_funcs,
        }
    }
}

enum A64Validated {
    Full(wtime_validate::ValidatedModule),
    Incremental(wtime_validate::IncrementalModule),
}

impl A64Validated {
    fn decoded(&self) -> &wtime_validate::DecodedModule {
        match self {
            A64Validated::Full(v) => v.decoded(),
            A64Validated::Incremental(v) => v.decoded(),
        }
    }

    fn ensure_body_decoded(&mut self, bi: usize) -> Result<(), X64CompileError> {
        match self {
            A64Validated::Full(_) => Ok(()),
            A64Validated::Incremental(v) => v
                .ensure_body_validated(bi)
                .map_err(|e| X64CompileError::Failed(format!("aarch64: validate body {bi}: {e}"))),
        }
    }
}

fn hash_spans_parallel(wasm: &[u8], spans: &[(usize, usize)], n_workers: usize) -> Vec<[u8; 32]> {
    let n = spans.len();
    let mut out = vec![[0u8; 32]; n];
    if n_workers <= 1 || n < 64 {
        for (slot, &(s, e)) in out.iter_mut().zip(spans) {
            *slot = crate::sha256::digest(&wasm[s..e]);
        }
        return out;
    }
    let workers = n_workers.min(16).min(n);
    let per = n.div_ceil(workers);
    std::thread::scope(|sc| {
        let mut rem = out.as_mut_slice();
        let mut idx = 0usize;
        while !rem.is_empty() {
            let take = per.min(rem.len());
            let (slice, rest) = rem.split_at_mut(take);
            let start = idx;
            rem = rest;
            idx += take;
            let mut job = move || {
                for (j, slot) in slice.iter_mut().enumerate() {
                    let (s, e) = spans[start + j];
                    *slot = crate::sha256::digest(&wasm[s..e]);
                }
            };
            if rem.is_empty() {
                job();
            } else {
                let _ = std::thread::Builder::new().spawn_scoped(sc, job);
            }
        }
    });
    // Guarantee every slot is filled (covers rare spawn_scoped failure cleanly).
    for (i, slot) in out.iter_mut().enumerate() {
        if *slot == [0u8; 32] {
            let (s, e) = spans[i];
            *slot = crate::sha256::digest(&wasm[s..e]);
        }
    }
    out
}

fn build_val_body_entry(raw_body_hash: [u8; 32], admit: BodyAdmitSummary) -> ValBodyEntry {
    ValBodyEntry {
        raw_body_hash,
        total_locals: admit.total_locals,
        insn_count: admit.insn_count,
        imm_elems: admit.imm_elems,
        saw_data_count_op: admit.saw_data_count_op,
        uses_exceptions: admit.uses_exceptions,
        uses_bulk_data: admit.uses_bulk_data,
        uses_bulk_elem: admit.uses_bulk_elem,
        uses_gc: admit.uses_gc,
        uses_threads: admit.uses_threads,
        uses_continuations: admit.uses_continuations,
        written_extra_mems: admit.written_extra_mems,
        dyn_table_ops: admit.dyn_table_ops,
        sig_arity: admit.sig_arity as u32,
        br_table_entries: admit.br_table_entries as u32,
        g_reads: admit.g_reads,
        g_writes: admit.g_writes,
        ci_pairs: admit.ci_pairs,
    }
}

fn extract_a64_tail_info(ir: &IrFunc, n_total: usize) -> Option<(bool, Vec<u32>)> {
    let mut has_rci = false;
    let mut tail_callees: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        match bb.term {
            Term::ReturnCall { func, .. } if (func as usize) < n_total => {
                if tail_callees.len() == tail_callees.capacity() {
                    tail_callees.try_reserve(1).ok()?;
                }
                tail_callees.push(func);
            }
            Term::ReturnCallIndirect { .. } => {
                has_rci = true;
            }
            _ => {}
        }
    }
    tail_callees.sort_unstable();
    tail_callees.dedup();
    Some((has_rci, tail_callees))
}

fn compute_a64_ctx_switch_flags<'a>(
    n_imports: usize,
    n_defs: usize,
    tail_info: impl Fn(usize) -> (bool, &'a [u32]),
) -> Option<std::sync::Arc<[u8]>> {
    let n_total = n_imports + n_defs;
    let mut flags = x64_inc::try_vec_with_capacity::<u8>(n_total)?;
    flags.resize(n_total, 0u8);
    flags[..n_imports].fill(CTX_FLAG_TAIL_SWITCH);
    let mut tail_callers = x64_inc::try_vec_with_capacity::<Vec<usize>>(n_total)?;
    for _ in 0..n_total {
        tail_callers.push(Vec::new());
    }
    let mut tail_work = x64_inc::try_vec_with_capacity::<usize>(n_imports)?;
    for i in 0..n_imports {
        tail_work.push(i);
    }
    for bi in 0..n_defs {
        let fi = n_imports + bi;
        let (has_rci, tcs) = tail_info(bi);
        if has_rci && (flags[fi] & CTX_FLAG_TAIL_SWITCH) == 0 {
            flags[fi] |= CTX_FLAG_TAIL_SWITCH;
            if tail_work.len() == tail_work.capacity() {
                tail_work.try_reserve(1).ok()?;
            }
            tail_work.push(fi);
        }
        for &callee in tcs {
            let cu = callee as usize;
            if cu < n_total {
                let row = &mut tail_callers[cu];
                if row.len() == row.capacity() {
                    row.try_reserve(1).ok()?;
                }
                row.push(fi);
            }
        }
    }
    while let Some(f) = tail_work.pop() {
        for &caller in &tail_callers[f] {
            if (flags[caller] & CTX_FLAG_TAIL_SWITCH) == 0 {
                flags[caller] |= CTX_FLAG_TAIL_SWITCH;
                if tail_work.len() == tail_work.capacity() {
                    tail_work.try_reserve(1).ok()?;
                }
                tail_work.push(caller);
            }
        }
    }
    Some(flags.into())
}

fn hash_a64_callee_deps(
    direct_callees: &[u32],
    effects: &ModuleEffects,
    ctx_switch_flags: Option<&[u8]>,
) -> [u8; 32] {
    let eff_h = hash_callee_effects(direct_callees, effects);
    let Some(flags) = ctx_switch_flags else {
        return eff_h;
    };
    let mut h = crate::sha256::Sha256::new();
    h.update(b"WTA64-STORE-CALLEE-DEPS-V1\0");
    h.update(&eff_h);
    for &fi in direct_callees {
        let sw = flags
            .get(fi as usize)
            .map_or(1u8, |&f| u8::from((f & CTX_FLAG_TAIL_SWITCH) != 0));
        h.update(&[sw]);
    }
    h.finish()
}

/// Attempts incremental compilation against `prev_cache`; returns `Ok(None)` to fall back to cold compile.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn try_compile_a64_incremental(
    validated: &mut A64Validated,
    module: &X64Module,
    layout: &CtxLayout,
    opts: &A64CompileOptions,
    cross_inlines: &std::collections::BTreeMap<u32, IrFunc>,
    n_workers: usize,
    abi_hash: [u8; 32],
    body_hashes: &[[u8; 32]],
    prev_cache: A64IncCacheData,
    prev_topo_cycle: Option<(&[usize], &[bool])>,
    budget: &CompileBudget,
) -> Result<
    Option<(
        Vec<A64Asm>,
        Option<A64IncCacheData>,
        usize,
        Vec<usize>,
        Vec<bool>,
    )>,
    X64CompileError,
> {
    let n_defs = body_hashes.len();
    let n_imports = module.imports.len();
    let n_total = n_imports + n_defs;
    let global_words = module.globals.len().div_ceil(64);
    if prev_cache.hit_inline_cap || prev_cache.funcs.len() != n_defs {
        return Ok(None);
    }

    let mut direct_dirty = vec![false; n_defs];
    let mut n_direct_dirty = 0usize;
    for bi in 0..n_defs {
        if body_hashes[bi] != prev_cache.funcs[bi].raw_body_hash {
            direct_dirty[bi] = true;
            n_direct_dirty += 1;
        }
    }
    if n_direct_dirty > n_defs / 2 && (n_defs > 8 || n_direct_dirty == n_defs) {
        return Ok(None);
    }

    // Fast path: 100% cache hit (zero edited bodies with identical ABI hash).
    if n_direct_dirty == 0 {
        let (in_cycle, topo) = if let Some((pt, pc)) = prev_topo_cycle {
            (pc.to_vec(), pt.to_vec())
        } else {
            let edges: Vec<Vec<usize>> = prev_cache
                .funcs
                .iter()
                .map(|f| {
                    f.pre_inline_callees
                        .iter()
                        .map(|&(c, _)| c as usize)
                        .collect()
                })
                .collect();
            opt::call_graph_sccs_from_edges(&edges)
        };
        let backing = prev_cache.backing.as_deref().map(Vec::as_slice);
        let mut fn_asms = Vec::with_capacity(n_defs);
        for prev_fn in prev_cache.funcs {
            fn_asms.push(prev_fn.into_asm(backing));
        }
        return Ok(Some((fn_asms, None, n_defs, topo, in_cycle)));
    }
    if opts.effective_pgo_profile().is_some() {
        return Ok(None);
    }

    // 1. Lower `direct_dirty` bodies to compute their new `pre_inline_callees` and inlinability.
    let mut lowered_irs: Vec<Option<IrFunc>> = (0..n_defs).map(|_| None).collect();
    let mut new_pre_callees: Vec<Option<Vec<(u32, u32)>>> = vec![None; n_defs];
    let mut new_inlinable: Vec<bool> = prev_cache.funcs.iter().map(|f| f.was_inlinable).collect();
    let mut any_callees_changed = false;
    {
        for (bi, &is_dirty) in direct_dirty.iter().enumerate() {
            if is_dirty {
                validated.ensure_body_decoded(bi)?;
            }
        }
        let decoded = validated.decoded();
        let mut opt_scratch = OptIrScratch::default();
        for (bi, &is_dirty) in direct_dirty.iter().enumerate() {
            if !is_dirty {
                continue;
            }
            budget.check_deadline().map_err(X64CompileError::Failed)?;
            let mut ir = lower_wasm_to_ir_with_budget_and_scratch(
                decoded,
                module,
                n_imports + bi,
                opts.optimize,
                Some(budget),
                &mut opt_scratch,
            )
            .map_err(X64CompileError::AdmissionRejected)?;
            opt::prune_early_block_params(&mut ir, Some(budget))
                .map_err(X64CompileError::Failed)?;
            if opts.optimize
                && opts.pgo_gen_path.is_none()
                && opts.effective_pgo_profile().is_none()
            {
                let _ =
                    opt::devirtualize_static_single_target_indirect_calls_in_func(&mut ir, module)
                        .map_err(X64CompileError::Failed)?;
            }
            if opts.optimize && opts.pgo_gen_path.is_none() && !cross_inlines.is_empty() {
                let _ =
                    opt::inline_cross_module_leaves_in_func(&mut ir, cross_inlines, Some(budget))
                        .map_err(X64CompileError::Failed)?;
            }
            let Some((ic, inl, callees)) =
                opt::try_collect_pre_inline_summary(&ir, n_imports, n_defs)
            else {
                return Ok(None);
            };
            if callees != prev_cache.funcs[bi].pre_inline_callees {
                any_callees_changed = true;
            }
            new_inlinable[bi] = inl && (!opts.optimize_for_size || ic <= 4);
            new_pre_callees[bi] = Some(callees);
            lowered_irs[bi] = Some(ir);
        }
    }

    // 2. Build updated call graph, call counts, SCCs, and transitive `inline_dirty` set.
    let mut old_counts = vec![0u32; n_defs];
    let mut new_counts = vec![0u32; n_defs];
    let mut rev_callers: Vec<Vec<usize>> = vec![Vec::new(); n_defs];
    for (bi, prev_fn) in prev_cache.funcs.iter().enumerate() {
        for &(c, cnt) in &prev_fn.pre_inline_callees {
            old_counts[c as usize] = old_counts[c as usize].saturating_add(cnt);
        }
        let cs: &[(u32, u32)] = new_pre_callees[bi]
            .as_deref()
            .unwrap_or(&prev_fn.pre_inline_callees);
        for &(c, cnt) in cs {
            let cu = c as usize;
            new_counts[cu] = new_counts[cu].saturating_add(cnt);
            rev_callers[cu].push(bi);
        }
    }
    let (in_cycle, topo) =
        if !any_callees_changed && let Some((prev_topo, prev_cyc)) = prev_topo_cycle {
            (prev_cyc.to_vec(), prev_topo.to_vec())
        } else {
            let Some(pair) = opt::try_call_graph_sccs_from_pair_lookup(n_defs, |bi| {
                new_pre_callees[bi]
                    .as_deref()
                    .unwrap_or(&prev_cache.funcs[bi].pre_inline_callees)
            }) else {
                return Ok(None);
            };
            pair
        };
    let prev_in_cycle: Option<Vec<bool>> = if any_callees_changed {
        let Some((prev_cyc, _)) = opt::try_call_graph_sccs_from_pair_lookup(n_defs, |bi| {
            prev_cache.funcs[bi].pre_inline_callees.as_slice()
        }) else {
            return Ok(None);
        };
        Some(prev_cyc)
    } else {
        None
    };

    // Seed `inline_dirty` with direct edits, call-count threshold changes, or cycle membership changes.
    let mut inline_dirty = direct_dirty.clone();
    let mut wl: Vec<usize> = Vec::new();
    for bi in 0..n_defs {
        let count_changed = old_counts[bi] != new_counts[bi];
        let cycle_changed = prev_in_cycle
            .as_ref()
            .is_some_and(|prev| prev[bi] != in_cycle[bi]);
        if direct_dirty[bi] || count_changed || cycle_changed {
            for &caller in &rev_callers[bi] {
                if !inline_dirty[caller] {
                    inline_dirty[caller] = true;
                    wl.push(caller);
                }
            }
        }
        if !inline_dirty[bi]
            && prev_cache.funcs[bi].inlined_callees.iter().any(|&c| {
                let cu = c as usize;
                direct_dirty[cu]
                    || old_counts[cu] != new_counts[cu]
                    || prev_in_cycle
                        .as_ref()
                        .is_some_and(|prev| prev[cu] != in_cycle[cu])
            })
        {
            inline_dirty[bi] = true;
            wl.push(bi);
        }
    }
    while let Some(u) = wl.pop() {
        if new_inlinable[u] || prev_cache.funcs[u].was_inlinable {
            for &caller in &rev_callers[u] {
                if !inline_dirty[caller] {
                    inline_dirty[caller] = true;
                    wl.push(caller);
                }
            }
        }
    }

    // 3. Ensure every `inline_dirty` function AND any callee it might inline is lowered!
    let mut need_lower = inline_dirty.clone();
    let mut l_wl: Vec<usize> = (0..n_defs).filter(|&i| inline_dirty[i]).collect();
    while let Some(u) = l_wl.pop() {
        let cs: &[(u32, u32)] = new_pre_callees[u]
            .as_deref()
            .unwrap_or(&prev_cache.funcs[u].pre_inline_callees);
        for &(c, _) in cs {
            let cu = c as usize;
            if !need_lower[cu] && new_inlinable[cu] && !in_cycle[cu] {
                need_lower[cu] = true;
                l_wl.push(cu);
            }
        }
    }
    for bi in 0..n_defs {
        if need_lower[bi] && lowered_irs[bi].is_none() {
            validated.ensure_body_decoded(bi)?;
        }
    }
    {
        let decoded = validated.decoded();
        let mut opt_scratch = OptIrScratch::default();
        for bi in 0..n_defs {
            if need_lower[bi] && lowered_irs[bi].is_none() {
                budget.check_deadline().map_err(X64CompileError::Failed)?;
                let mut ir = lower_wasm_to_ir_with_budget_and_scratch(
                    decoded,
                    module,
                    n_imports + bi,
                    opts.optimize,
                    Some(budget),
                    &mut opt_scratch,
                )
                .map_err(X64CompileError::AdmissionRejected)?;
                opt::prune_early_block_params(&mut ir, Some(budget))
                    .map_err(X64CompileError::Failed)?;
                if opts.optimize
                    && opts.pgo_gen_path.is_none()
                    && opts.effective_pgo_profile().is_none()
                {
                    let _ = opt::devirtualize_static_single_target_indirect_calls_in_func(
                        &mut ir, module,
                    )
                    .map_err(X64CompileError::Failed)?;
                }
                if opts.optimize && opts.pgo_gen_path.is_none() && !cross_inlines.is_empty() {
                    let _ = opt::inline_cross_module_leaves_in_func(
                        &mut ir,
                        cross_inlines,
                        Some(budget),
                    )
                    .map_err(X64CompileError::Failed)?;
                }
                lowered_irs[bi] = Some(ir);
            }
        }
    }

    // 4. Run bottom-up parallel inlining over the lowered subset (tracking total added insts against cap).
    let reused_added: usize = (0..n_defs)
        .filter(|&i| !inline_dirty[i])
        .map(|i| prev_cache.funcs[i].inline_added_insts as usize)
        .sum();
    let Some(inl_track) = opt::inline_small_helpers_subset_parallel_with_pre(
        &mut lowered_irs,
        &inline_exclusions(&in_cycle, &new_inlinable, opts.optimize_for_size),
        &topo,
        &new_counts,
        module,
        reused_added,
        InlineMode::WarmSpeculative,
        n_workers,
        None,
        None,
        Some(&new_inlinable),
        Some(budget),
    )
    .map_err(X64CompileError::Failed)?
    else {
        return Ok(None);
    };
    if inl_track.hit_module_cap || !inl_track.tracking_complete {
        return Ok(None);
    }

    // 5. Recompute `FnOwnEffects` and Store tail-call context-switch summaries for `inline_dirty`
    //    functions, merge with cached summaries, and run exact module-wide fixpoints.
    let mut own_effects: Vec<FnOwnEffects> = Vec::with_capacity(n_defs);
    let mut new_has_rci: Vec<bool> = Vec::with_capacity(n_defs);
    let mut new_tail_callees: Vec<Option<Vec<u32>>> = vec![None; n_defs];
    for bi in 0..n_defs {
        if inline_dirty[bi] {
            let ir = lowered_irs[bi].as_ref().unwrap();
            let Some(eff) = try_compute_fn_own_effects(ir, module, n_total) else {
                return Ok(None);
            };
            let Some((has_rci, tcs)) = extract_a64_tail_info(ir, n_total) else {
                return Ok(None);
            };
            own_effects.push(eff);
            new_has_rci.push(has_rci);
            new_tail_callees[bi] = Some(tcs);
        } else {
            own_effects.push(prev_cache.funcs[bi].own_effects.clone());
            new_has_rci.push(prev_cache.funcs[bi].has_return_call_indirect);
        }
    }
    let effects = compute_module_effects_from_summaries(&own_effects, module, Some(budget))
        .map_err(X64CompileError::Failed)?;
    let ctx_switch_flags: Option<std::sync::Arc<[u8]>> = if layout.is_store {
        let Some(flags) = compute_a64_ctx_switch_flags(n_imports, n_defs, |bi| {
            let tcs: &[u32] = new_tail_callees[bi]
                .as_deref()
                .unwrap_or(&prev_cache.funcs[bi].tail_callees);
            (new_has_rci[bi], tcs)
        }) else {
            return Ok(None);
        };
        Some(flags)
    } else {
        None
    };

    // 6. Determine exact `stage2_dirty` set (inlined-dirty OR callee transitive effects / ctx-switch changed).
    let mut new_callee_eff_hashes = Vec::with_capacity(n_defs);
    let mut stage2_dirty = vec![false; n_defs];
    let mut dirty_list = Vec::new();
    for bi in 0..n_defs {
        let h = hash_a64_callee_deps(
            &own_effects[bi].direct_callees,
            &effects,
            ctx_switch_flags.as_deref(),
        );
        new_callee_eff_hashes.push(h);
        if inline_dirty[bi] || h != prev_cache.funcs[bi].callee_effects_hash {
            if !inline_dirty[bi] && !prev_cache.funcs[bi].inlined_callees.is_empty() {
                // Fall back to cold compile so cached inlined bodies are re-inlined byte-identically.
                return Ok(None);
            }
            stage2_dirty[bi] = true;
            dirty_list.push(bi);
        }
    }

    // Ensure any newly `stage2_dirty` function (not previously lowered) is lowered, and attach
    // Store context-switch flags to every dirty function before Stage 2 / regalloc / lowering.
    for &bi in &dirty_list {
        if lowered_irs[bi].is_none() {
            validated.ensure_body_decoded(bi)?;
            let decoded = validated.decoded();
            let mut opt_scratch = OptIrScratch::default();
            let mut ir = lower_wasm_to_ir_with_budget_and_scratch(
                decoded,
                module,
                n_imports + bi,
                opts.optimize,
                Some(budget),
                &mut opt_scratch,
            )
            .map_err(X64CompileError::AdmissionRejected)?;
            opt::prune_early_block_params(&mut ir, Some(budget))
                .map_err(X64CompileError::Failed)?;
            if opts.optimize
                && opts.pgo_gen_path.is_none()
                && opts.effective_pgo_profile().is_none()
            {
                let _ =
                    opt::devirtualize_static_single_target_indirect_calls_in_func(&mut ir, module)
                        .map_err(X64CompileError::Failed)?;
            }
            if opts.optimize && opts.pgo_gen_path.is_none() && !cross_inlines.is_empty() {
                let _ =
                    opt::inline_cross_module_leaves_in_func(&mut ir, cross_inlines, Some(budget))
                        .map_err(X64CompileError::Failed)?;
            }
            lowered_irs[bi] = Some(ir);
        }
        if let Some(ref flags) = ctx_switch_flags {
            lowered_irs[bi].as_mut().unwrap().context_switching_funcs =
                Some(std::sync::Arc::clone(flags));
        }
    }

    // 7. Compile ONLY `dirty_list` through Stage 2 -> optional verify_ir -> regalloc -> AArch64 lower!
    let mut dirty_asms: Vec<Option<A64Asm>> = (0..n_defs).map(|_| None).collect();
    if !dirty_list.is_empty() {
        let x26_fixed_mem = !layout.is_store && layout.fixed_mem_bytes.is_some();
        let alloc_cfg = A64AllocConfig {
            host_ro_mask: host_ro_mask(layout, opts.optimize),
            optimize_for_size: opts.optimize_for_size,
            is_store: layout.is_store,
            n_imports,
            allow_x25: layout.pinned_global.is_none(),
            allow_x26: x26_fixed_mem || module.memory.is_none(),
            allow_x27: module.memory.is_none(),
            x26_fixed_mem,
            consume_fuel: layout.consume_fuel,
        };
        let workers = n_workers.min(dirty_list.len());
        if workers <= 1 {
            let mut scratch = Stage2Scratch::default();
            let mut ra_scratch = A64RegAllocScratch::default();
            for &bi in &dirty_list {
                let mut ir = lowered_irs[bi].take().unwrap();
                optimize_func_stage2_with_fuel(
                    &mut ir,
                    module,
                    &effects,
                    opts.spectre_mitigations,
                    opts.optimize_for_size,
                    layout.consume_fuel,
                    Some(budget),
                    &mut scratch,
                )
                .map_err(X64CompileError::Failed)?;
                let orig_dc = own_effects[bi].direct_callees.len();
                opt::append_post_stage2_direct_callees(&ir, &mut own_effects[bi].direct_callees);
                if own_effects[bi].direct_callees.len() > orig_dc {
                    new_callee_eff_hashes[bi] = hash_a64_callee_deps(
                        &own_effects[bi].direct_callees,
                        &effects,
                        ctx_switch_flags.as_deref(),
                    );
                }
                if opts.verify {
                    verify_ir(&ir, module).map_err(X64CompileError::Failed)?;
                }
                let alloc =
                    allocate_with_config_and_scratch(&ir, alloc_cfg, Some(budget), &mut ra_scratch)
                        .map_err(X64CompileError::AdmissionRejected)?;
                let fa = lower_ir_to_aarch64_with_budget(&ir, &alloc, layout, module, Some(budget))
                    .map_err(X64CompileError::AdmissionRejected)?;
                dirty_asms[bi] = Some(fa);
            }
        } else {
            let mut queue_vec: Vec<(usize, IrFunc)> = dirty_list
                .iter()
                .map(|&bi| (bi, lowered_irs[bi].take().unwrap()))
                .collect();
            queue_vec.sort_unstable_by(|(a_bi, a_ir), (b_bi, b_ir)| {
                a_ir.val_tys
                    .len()
                    .cmp(&b_ir.val_tys.len())
                    .then_with(|| Reverse(*a_bi).cmp(&Reverse(*b_bi)))
            });
            type A64WorkerBatch = Vec<(usize, A64Asm, Vec<u32>)>;
            let work_queue: Mutex<Vec<(usize, IrFunc)>> = Mutex::new(queue_vec);
            let worker_asms: Mutex<Vec<A64WorkerBatch>> = Mutex::new(Vec::with_capacity(workers));
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<(usize, X64CompileError)>> = Mutex::new(None);
            let own_effs_ref = own_effects.as_slice();
            let run_w = || {
                let mut local_out: Vec<(usize, A64Asm, Vec<u32>)> = Vec::new();
                let mut local_batch: Vec<(usize, IrFunc)> = Vec::with_capacity(16);
                let mut scratch = Stage2Scratch::default();
                let mut ra_scratch = A64RegAllocScratch::default();
                'outer: loop {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    {
                        let mut q = work_queue.lock().unwrap_or_else(|g| g.into_inner());
                        let Some((bi, ir)) = q.pop() else {
                            break;
                        };
                        let small = ir.val_tys.len() <= 96;
                        local_batch.push((bi, ir));
                        if small {
                            let take = q.len().min(15);
                            let split = q.len() - take;
                            local_batch.extend(q.drain(split..));
                        }
                    }
                    for (bi, mut ir) in local_batch.drain(..) {
                        if failed.load(Ordering::Acquire) {
                            break 'outer;
                        }
                        let res = (|| -> Result<(A64Asm, Vec<u32>), X64CompileError> {
                            optimize_func_stage2_with_fuel(
                                &mut ir,
                                module,
                                &effects,
                                opts.spectre_mitigations,
                                opts.optimize_for_size,
                                layout.consume_fuel,
                                Some(budget),
                                &mut scratch,
                            )
                            .map_err(X64CompileError::Failed)?;
                            let mut extra_dc = Vec::new();
                            let existing = &own_effs_ref[bi].direct_callees;
                            opt::append_post_stage2_direct_callees(&ir, &mut extra_dc);
                            extra_dc.retain(|f| existing.binary_search(f).is_err());
                            if opts.verify {
                                verify_ir(&ir, module).map_err(X64CompileError::Failed)?;
                            }
                            let alloc = allocate_with_config_and_scratch(
                                &ir,
                                alloc_cfg,
                                Some(budget),
                                &mut ra_scratch,
                            )
                            .map_err(X64CompileError::AdmissionRejected)?;
                            let fa = lower_ir_to_aarch64_with_budget(
                                &ir,
                                &alloc,
                                layout,
                                module,
                                Some(budget),
                            )
                            .map_err(X64CompileError::AdmissionRejected)?;
                            Ok((fa, extra_dc))
                        })();
                        match res {
                            Ok((fa, extra_dc)) => local_out.push((bi, fa, extra_dc)),
                            Err(err) => {
                                failed.store(true, Ordering::Release);
                                let mut g = first_err.lock().unwrap_or_else(|g| g.into_inner());
                                if g.as_ref().is_none_or(|(prev, _)| bi < *prev) {
                                    *g = Some((bi, err));
                                }
                                break 'outer;
                            }
                        }
                    }
                }
                worker_asms
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .push(local_out);
            };
            std::thread::scope(|sc| {
                for _ in 1..workers {
                    let _ = std::thread::Builder::new().spawn_scoped(sc, run_w);
                }
                run_w();
            });
            if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
                return Err(err);
            }
            for batch in worker_asms.into_inner().unwrap_or_else(|g| g.into_inner()) {
                for (bi, fa, extra_dc) in batch {
                    if !extra_dc.is_empty() {
                        own_effects[bi].direct_callees.extend(extra_dc);
                        crate::x64::sort::sort_u32(&mut own_effects[bi].direct_callees);
                        own_effects[bi].direct_callees.dedup();
                        new_callee_eff_hashes[bi] = hash_a64_callee_deps(
                            &own_effects[bi].direct_callees,
                            &effects,
                            ctx_switch_flags.as_deref(),
                        );
                    }
                    dirty_asms[bi] = Some(fa);
                }
            }
        }
    }

    // 8. Assemble final `fn_asms` and updated `A64IncCacheData` preserving exact `0..n_defs` order.
    let backing = prev_cache.backing.as_deref().map(Vec::as_slice);
    let prev_base_checksum = prev_cache.base_checksum;
    let mut merged_delta_dirty = prev_cache.delta_dirty;
    let mut fn_asms = Vec::with_capacity(n_defs);
    let mut new_funcs: Vec<CachedA64Fn> = Vec::with_capacity(n_defs);
    let mut reused = 0usize;
    for (bi, prev_fn) in prev_cache.funcs.into_iter().enumerate() {
        if stage2_dirty[bi] {
            let fa = dirty_asms[bi].take().unwrap();
            let pre_c = new_pre_callees[bi]
                .take()
                .unwrap_or(prev_fn.pre_inline_callees);
            let inl_c = if inline_dirty[bi] {
                inl_track.inlined_callees[bi].clone()
            } else {
                prev_fn.inlined_callees
            };
            let inl_add = if inline_dirty[bi] {
                inl_track.added_insts[bi]
            } else {
                prev_fn.inline_added_insts
            };
            let tail_c = new_tail_callees[bi].take().unwrap_or(prev_fn.tail_callees);
            let cf = try_build_cached_a64_fn(
                body_hashes[bi],
                new_inlinable[bi],
                new_has_rci[bi],
                pre_c,
                inl_c,
                inl_add,
                own_effects[bi].clone(),
                tail_c,
                new_callee_eff_hashes[bi],
                &fa,
            );
            if let Some(cf) = cf {
                new_funcs.push(cf);
            } else {
                return Ok(None);
            }
            fn_asms.push(fa);
        } else {
            reused += 1;
            let asm = prev_fn.clone().into_asm(backing);
            new_funcs.push(prev_fn);
            fn_asms.push(asm);
        }
    }

    if prev_base_checksum.is_some() {
        if merged_delta_dirty.try_reserve(dirty_list.len()).is_ok() {
            merged_delta_dirty.extend_from_slice(&dirty_list);
            merged_delta_dirty.sort_unstable();
            merged_delta_dirty.dedup();
        } else {
            merged_delta_dirty.clear();
        }
    } else {
        merged_delta_dirty.clear();
    }

    let updated = if dirty_list.is_empty() {
        None
    } else {
        Some(A64IncCacheData {
            abi_hash,
            global_words,
            hit_inline_cap: false,
            funcs: new_funcs,
            backing: prev_cache.backing,
            base_checksum: if prev_base_checksum.is_some() && !merged_delta_dirty.is_empty() {
                prev_base_checksum
            } else {
                None
            },
            delta_dirty: merged_delta_dirty,
        })
    };
    Ok(Some((fn_asms, updated, reused, topo, in_cycle)))
}

fn compile_wasm_to_aarch64_detailed(
    wasm: &[u8],
    opts: &A64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<StartupBuild<'_>>,
    session: Option<&A64AotSession>,
) -> Result<A64BuildOutput, X64CompileError> {
    if !outline.is_empty() && opts.target != X64Target::StoreCdylib {
        return Err(X64CompileError::Failed(
            "native outlines require StoreCdylib".into(),
        ));
    }
    let session = if !outline.is_empty() || startup.is_some() {
        None
    } else {
        session
    };
    let uncached;
    let opts = if (!outline.is_empty() || startup.is_some()) && opts.inc_cache_dir.is_some() {
        uncached = A64CompileOptions {
            inc_cache_dir: None,
            ..opts.clone()
        };
        &uncached
    } else {
        opts
    };
    if wasm.len() > MAX_WASM_BYTES_X64 {
        return Err(X64CompileError::AdmissionRejected(format!(
            "aarch64: module size ({} B) exceeds cap ({MAX_WASM_BYTES_X64} B)",
            wasm.len()
        )));
    }
    let budget = CompileBudget::new(opts.deadline);
    budget.check_deadline().map_err(X64CompileError::Failed)?;

    if opts.guard_pages && opts.spectre_mitigations {
        return Err(X64CompileError::Failed(
            "aarch64: --guard-pages cannot be combined with --spectre-mitigations".into(),
        ));
    }
    if opts.pgo_use.is_some() && opts.pgo_profile.is_some() {
        return Err(X64CompileError::Failed(
            "aarch64: pgo_use and pgo_profile cannot both be set".into(),
        ));
    }
    let active_pgo = opts.effective_pgo_profile();
    if opts.pgo_gen_path.is_some() && active_pgo.is_some() {
        return Err(X64CompileError::Failed(
            "aarch64: --pgo-gen and --pgo-use cannot be used together".into(),
        ));
    }
    let pgo_gen_path_nul = match opts.pgo_gen_path.as_deref() {
        Some(p) => Some(crate::pgo::validate_pgo_gen_path(p).map_err(X64CompileError::Failed)?),
        None => None,
    };

    let inc_enabled = (opts.inc_cache_dir.is_some() || session.is_some())
        && opts.optimize
        && opts.pgo_gen_path.is_none();
    let mut vlimits = x64_validate_limits();
    vlimits.compile_threads = if wasm.len() >= 256 * 1024 {
        resolve_a64_jobs(opts.jobs).min(16)
    } else {
        1
    };

    // Optional `.vidx` incremental validation fast path inside `A64AotSession` RAM or `a64-inc/`.
    let mut shell_hash_opt: Option<[u8; 32]> = None;
    let mut pre_body_hashes: Option<Vec<[u8; 32]>> = None;
    let mut pre_vidx: Option<ValIndexData> = None;
    let mut pre_admit_skip: Vec<bool> = Vec::new();

    if inc_enabled && active_pgo.is_none() {
        let shell_salt = compute_a64_shell_salt(opts);
        if let Some((sh, spans)) = scan_wasm_shell_and_body_spans(
            wasm,
            &shell_salt,
            TargetIsa::default(),
            opts.optimize,
            opts.optimize_for_size,
            opts.spectre_mitigations,
            opts.verify,
            opts.target,
        ) {
            shell_hash_opt = Some(sh);
            let n_hint = spans.len();
            if n_hint > 0 {
                let ram_vidx = session.and_then(|s| s.get_vidx(&sh));
                let have_disk_vidx = ram_vidx.is_none()
                    && opts
                        .inc_cache_dir
                        .as_deref()
                        .is_some_and(|cache_dir| has_a64_val_index(cache_dir, &sh));
                if ram_vidx.is_some() || have_disk_vidx {
                    let hashes = hash_spans_parallel(wasm, &spans, resolve_a64_jobs(opts.jobs));
                    let loaded_vidx = ram_vidx
                        .filter(|v| v.bodies.len() == n_hint)
                        .map(|v| (*v).clone())
                        .or_else(|| {
                            opts.inc_cache_dir
                                .as_deref()
                                .and_then(|cache_dir| load_a64_val_index(cache_dir, &sh, n_hint))
                        });
                    if let Some(vidx) = loaded_vidx {
                        let changed = hashes
                            .iter()
                            .zip(&vidx.bodies)
                            .filter(|(bh, vb)| *bh != &vb.raw_body_hash)
                            .count();
                        if changed <= n_hint / 2 {
                            pre_vidx = Some(vidx);
                        }
                    }
                    pre_body_hashes = Some(hashes);
                }
            }
        }
    }

    let mut validated: A64Validated = if let (Some(vidx), Some(bhs)) =
        (pre_vidx.as_ref(), pre_body_hashes.as_ref())
    {
        let bodies_ref = &vidx.bodies;
        let inc_mod = wtime_validate::validate_incremental(
            wasm,
            &x64_validate_features(),
            &vlimits,
            |idx, _slice| {
                let vb = bodies_ref.get(idx)?;
                if bhs.get(idx)? == &vb.raw_body_hash {
                    Some(wtime_validate::CachedBodyMetrics {
                        total_locals: vb.total_locals,
                        insn_count: vb.insn_count as usize,
                        imm_elems: vb.imm_elems as usize,
                        saw_data_count_op: vb.saw_data_count_op,
                    })
                } else {
                    None
                }
            },
        )
        .map_err(|e| X64CompileError::Failed(format!("aarch64: validation failed: {e}")))?;
        pre_admit_skip = (0..bodies_ref.len())
            .map(|idx| !inc_mod.is_body_validated(idx))
            .collect();
        A64Validated::Incremental(inc_mod)
    } else {
        A64Validated::Full(
            wtime_validate::validate(wasm, &x64_validate_features(), &vlimits)
                .map_err(|e| X64CompileError::Failed(format!("aarch64: validation failed: {e}")))?,
        )
    };

    let pre_vidx_admit = pre_vidx
        .as_ref()
        .filter(|v| pre_admit_skip.len() == v.bodies.len())
        .map(|v| (v.bodies.as_slice(), pre_admit_skip.as_slice()));
    let (module, mut admit_summaries) = admit_x64_module_for_target_with_summaries(
        validated.decoded(),
        opts.target,
        Some(&budget),
        pre_vidx_admit,
        inc_enabled,
    )
    .map_err(X64CompileError::AdmissionRejected)?;
    if module.uses_gc && opts.target != X64Target::StoreCdylib {
        return Err(X64CompileError::AdmissionRejected(
            "aarch64: Wasm GC is only supported for StoreCdylib target".into(),
        ));
    }
    if module.uses_threads && opts.target != X64Target::StoreCdylib {
        return Err(X64CompileError::AdmissionRejected(
            "aarch64: Wasm Threads / shared memory is only supported for StoreCdylib target".into(),
        ));
    }
    let cross_inlines = if !opts.cross_module_inlines.is_empty() {
        opt::prepare_cross_module_inlines(&opts.cross_module_inlines, &module, Some(&budget))
            .map_err(X64CompileError::Failed)?
    } else {
        std::collections::BTreeMap::new()
    };

    // 1. Build shared `.rodata` tables (trap messages, call_indirect slots BEFORE data segments
    //    so edits to data segments do not shift `ci_tables` offsets).
    let mut rodata = Vec::with_capacity(4096);
    let mut trap_str_offs = [0u32; 22];
    for (i, msg) in TRAP_MESSAGES.iter().enumerate() {
        let mut s = msg.as_bytes().to_vec();
        s.push(0);
        trap_str_offs[i] = append_rodata(&mut rodata, 1, &s).map_err(X64CompileError::Failed)?;
    }
    let trap_table_off =
        append_rodata(&mut rodata, 8, &[0u8; 22 * 8]).map_err(X64CompileError::Failed)?;
    for (i, msg) in TRAP_MESSAGES.iter().enumerate() {
        let rel = (trap_str_offs[i] as i32) - (trap_table_off as i32);
        let pos = (trap_table_off as usize) + i * 8;
        rodata[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
        rodata[pos + 4..pos + 8].copy_from_slice(&(msg.len() as u32).to_le_bytes());
    }

    let pgo_n_ci_sites = if pgo_gen_path_nul.is_some() || active_pgo.is_some() {
        crate::pgo::count_wasm_ci_sites(validated.decoded()).map_err(X64CompileError::Failed)?
    } else {
        0
    };
    let pgo_mod_hash_lo = if pgo_gen_path_nul.is_some() || active_pgo.is_some() {
        crate::pgo::module_hash_lo(wasm)
    } else {
        0
    };
    if let Some(prof) = active_pgo {
        let n_defs_u32 = u32::try_from(validated.decoded().code.len()).map_err(|_| {
            X64CompileError::Failed("aarch64: defined function count exceeds u32".into())
        })?;
        prof.verify_matches_module(n_defs_u32, pgo_n_ci_sites, pgo_mod_hash_lo)
            .map_err(X64CompileError::Failed)?;
    }

    let mut ci_tables = Vec::with_capacity(module.ci_sigs.len());
    let mut ci_patch_info: Vec<(u32, Vec<Option<u32>>)> = Vec::with_capacity(module.ci_sigs.len());
    for sig in &module.ci_sigs {
        let (roff, pgo_id_off, slice) = if sig.is_dynamic || sig.is_call_ref || sig.span == 0 {
            (0, 0, Vec::new())
        } else {
            let mut sl = vec![None; sig.span as usize];
            for &(slot, fidx) in &sig.targets {
                sl[(slot - sig.min_slot) as usize] = Some(fidx);
            }
            let roff = append_rodata(&mut rodata, 4, &vec![0u8; (sig.span as usize) * 4])
                .map_err(X64CompileError::Failed)?;
            let pgo_id_off = if pgo_gen_path_nul.is_some() {
                let mut id_bytes = Vec::with_capacity((sig.span as usize) * 4);
                for opt_f in &sl {
                    let v = opt_f.map_or(0u32, |f| f + 1);
                    id_bytes.extend_from_slice(&v.to_le_bytes());
                }
                append_rodata(&mut rodata, 4, &id_bytes).map_err(X64CompileError::Failed)?
            } else {
                0
            };
            (roff, pgo_id_off, sl)
        };
        ci_tables.push(CiTableLayout {
            table_len: sig.table_len,
            min_slot: sig.min_slot,
            span: sig.span,
            rodata_off: roff,
            pgo_func_id_ro_off: pgo_id_off,
            dyn_table_desc_off: -1,
            canon_sig: sig.canon_sig,
            is_call_ref: sig.is_call_ref,
            table_is64: sig.table_is64,
        });
        ci_patch_info.push((roff, slice));
    }

    let is_store = opts.target == X64Target::StoreCdylib;
    let func_sig_ro_off = if !is_store && module.uses_dyn_ci {
        let mut sig_bytes = Vec::with_capacity(module.func_canon_sig.len() * 4);
        for &cs in &module.func_canon_sig {
            sig_bytes.extend_from_slice(&cs.to_le_bytes());
        }
        append_rodata(&mut rodata, 4, &sig_bytes).map_err(X64CompileError::Failed)?
    } else {
        0
    };
    let func_addr_ro_off = if !is_store && (module.uses_dyn_ci || module.uses_call_ref) {
        append_rodata(&mut rodata, 4, &vec![0u8; module.func_canon_sig.len() * 4])
            .map_err(X64CompileError::Failed)?
    } else {
        0
    };

    let empty_off = append_rodata(&mut rodata, 1, &[0]).map_err(X64CompileError::Failed)?;
    let mut data_segs = Vec::with_capacity(module.active_data_segs.len());
    for &(mem_idx, mem_off, data_idx) in &module.active_data_segs {
        let span = validated.decoded().data[data_idx].bytes;
        let bytes = &wasm[span.start..span.end];
        let roff = if bytes.is_empty() {
            empty_off
        } else {
            append_rodata(&mut rodata, 1, bytes).map_err(X64CompileError::Failed)?
        };
        data_segs.push((mem_idx, mem_off, roff, bytes.len() as u32));
    }

    let passive_data_table_off = if module.uses_bulk_data && module.data_seg_count > 0 {
        let mut entries = vec![(empty_off, 0u32); module.data_seg_count];
        for &di in &module.passive_data_segs {
            let span = validated.decoded().data[di].bytes;
            let bytes = &wasm[span.start..span.end];
            let roff = if bytes.is_empty() {
                empty_off
            } else {
                append_rodata(&mut rodata, 1, bytes).map_err(X64CompileError::Failed)?
            };
            entries[di] = (roff, bytes.len() as u32);
        }
        let tbl_off = append_rodata(&mut rodata, 8, &vec![0u8; entries.len() * 8])
            .map_err(X64CompileError::Failed)?;
        for (i, &(roff, len)) in entries.iter().enumerate() {
            let rel = (roff as i64 - tbl_off as i64) as i32;
            let pos = (tbl_off as usize) + i * 8;
            rodata[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            rodata[pos + 4..pos + 8].copy_from_slice(&len.to_le_bytes());
        }
        tbl_off
    } else {
        0
    };

    let mut active_dyn_elem_inits = Vec::new();
    let mut passive_elem_entries = if module.uses_bulk_elem {
        vec![(empty_off, 0u32); module.elem_segs.len()]
    } else {
        Vec::new()
    };
    for (ei, seg) in module.elem_segs.iter().enumerate() {
        let need_active_dyn = seg.gc_entries.is_none()
            && seg
                .active_target
                .is_some_and(|(tbl, _)| module.dyn_tables.contains_key(&tbl));
        let need_passive = module.uses_bulk_elem && seg.is_passive;
        if !need_active_dyn && !need_passive {
            continue;
        }
        let len = seg.entries.len() as u32;
        let roff = if seg.entries.is_empty() {
            empty_off
        } else {
            let mut buf = Vec::with_capacity(seg.entries.len() * 4);
            for &enc in &seg.entries {
                buf.extend_from_slice(&enc.to_le_bytes());
            }
            append_rodata(&mut rodata, 4, &buf).map_err(X64CompileError::Failed)?
        };
        if let Some((tbl, dst_off)) = seg.active_target
            && need_active_dyn
        {
            active_dyn_elem_inits.push((tbl, dst_off, roff, len));
        }
        if need_passive {
            passive_elem_entries[ei] = (roff, len);
        }
    }
    let elem_seg_table_off = if module.uses_bulk_elem && !module.elem_segs.is_empty() {
        let tbl_off = append_rodata(&mut rodata, 8, &vec![0u8; passive_elem_entries.len() * 8])
            .map_err(X64CompileError::Failed)?;
        for (i, &(roff, len)) in passive_elem_entries.iter().enumerate() {
            let rel = (roff as i64 - tbl_off as i64) as i32;
            let pos = (tbl_off as usize) + i * 8;
            rodata[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            rodata[pos + 4..pos + 8].copy_from_slice(&len.to_le_bytes());
        }
        tbl_off
    } else {
        0
    };

    let mut layout = CtxLayout::compute(&module, ci_tables)
        .map_err(X64CompileError::AdmissionRejected)?
        .with_spectre_mitigations(opts.spectre_mitigations)
        .with_guard_pages(opts.guard_pages, module.memory.is_some());
    if layout.is_store {
        layout.store_context_restore = opts.store_context_restore;
    }
    layout.debug_info = opts.debug_info;
    layout.consume_fuel = opts.consume_fuel && layout.is_store;
    for (ci_sig, ci_lay) in module.ci_sigs.iter().zip(&mut layout.ci_tables) {
        if ci_sig.is_dynamic {
            ci_lay.dyn_table_desc_off = layout.dyn_tables[&ci_sig.table].0;
            ci_lay.canon_sig = ci_sig.canon_sig;
        }
    }
    layout.func_sig_ro_off = func_sig_ro_off;
    layout.func_addr_ro_off = func_addr_ro_off;
    layout.passive_data_table_off = passive_data_table_off;
    if module.uses_gc {
        let gc_ro = gc_rt::build_gc_rodata(&mut rodata, &module, &layout, &passive_elem_entries)
            .map_err(X64CompileError::Failed)?;
        if let Some(ref mut gc_lay) = layout.gc {
            let raw_max = if opts.gc_max_heap_bytes == 0 {
                x64_mod::DEFAULT_GC_MAX_HEAP_BYTES
            } else {
                opts.gc_max_heap_bytes
            };
            let raw_init = if opts.gc_initial_heap_bytes == 0 {
                x64_mod::DEFAULT_GC_INIT_HEAP_BYTES
            } else {
                opts.gc_initial_heap_bytes
            };
            let max_heap = raw_max.max(4096).saturating_add(4095) & !4095;
            let init_heap = raw_init.max(4096).saturating_add(4095) & !4095;
            gc_lay.max_heap_bytes = max_heap;
            gc_lay.init_heap_bytes = init_heap.min(max_heap);
            gc_lay.gc_elem_buf_bytes = gc_ro.gc_elem_buf_bytes;
            gc_lay.type_desc_ro_off = gc_ro.type_desc_ro_off;
            gc_lay.func_canon_ro_off = gc_ro.func_canon_ro_off;
            gc_lay.gc_elem_desc_ro_off = gc_ro.gc_elem_desc_ro_off;
            gc_lay.gc_root_globals_ro_off = gc_ro.gc_root_globals_ro_off;
            gc_lay.gc_root_globals_count = gc_ro.gc_root_globals_count;
            gc_lay.gc_root_inline_tables_ro_off = gc_ro.gc_root_inline_tables_ro_off;
            gc_lay.gc_root_inline_tables_count = gc_ro.gc_root_inline_tables_count;
            gc_lay.gc_root_dyn_tables_ro_off = gc_ro.gc_root_dyn_tables_ro_off;
            gc_lay.gc_root_dyn_tables_count = gc_ro.gc_root_dyn_tables_count;
            gc_lay.gc_root_exn_tags_ro_off = gc_ro.gc_root_exn_tags_ro_off;
            gc_lay.has_traced_exn_tags = gc_ro.has_traced_exn_tags;
            gc_lay.passive_gc_elem_offs = gc_ro.passive_gc_elem_offs;
        }
    }
    if let Some(ref path_nul) = pgo_gen_path_nul {
        let path_ro_off =
            append_rodata(&mut rodata, 1, path_nul).map_err(X64CompileError::Failed)?;
        let n_defs_u32 = u32::try_from(validated.decoded().code.len()).map_err(|_| {
            X64CompileError::Failed("aarch64: defined function count exceeds u32".into())
        })?;
        let (payload_bytes, alloc_bytes) =
            crate::pgo::compute_pgo_v2_buffer_sizes(n_defs_u32, pgo_n_ci_sites, 0)
                .map_err(X64CompileError::AdmissionRejected)?;
        layout = layout
            .with_pgo_gen(
                payload_bytes,
                alloc_bytes,
                n_defs_u32,
                pgo_n_ci_sites,
                pgo_mod_hash_lo,
                path_ro_off,
            )
            .map_err(X64CompileError::AdmissionRejected)?;
    }

    let (
        imp_table_off,
        imp_count,
        get_global_table_off,
        get_global_count,
        set_global_table_off,
        set_global_count,
    ) = if opts.target == X64Target::Cdylib {
        let push_ro_str = |rodata: &mut Vec<u8>, s: &str| -> Result<(u32, u32), X64CompileError> {
            let len = u32::try_from(s.len()).map_err(|_| {
                X64CompileError::Failed("aarch64: rodata string exceeds u32".into())
            })?;
            if s.is_empty() {
                Ok((empty_off, 0))
            } else {
                let mut bytes = Vec::with_capacity(s.len() + 1);
                bytes.extend_from_slice(s.as_bytes());
                bytes.push(0);
                let off = append_rodata(rodata, 1, &bytes).map_err(X64CompileError::Failed)?;
                Ok((off, len))
            }
        };

        let mut imp_offs = Vec::with_capacity(module.imports.len());
        for (m, n) in &module.imports {
            imp_offs.push((push_ro_str(&mut rodata, m)?, push_ro_str(&mut rodata, n)?));
        }
        let imp_count = u32::try_from(imp_offs.len())
            .map_err(|_| X64CompileError::Failed("aarch64: import count exceeds u32".into()))?;
        let imp_table_off = if imp_offs.is_empty() {
            0
        } else {
            let tbl = append_rodata(&mut rodata, 4, &vec![0u8; imp_offs.len() * 16])
                .map_err(X64CompileError::Failed)?;
            for (i, &((moff, mlen), (noff, nlen))) in imp_offs.iter().enumerate() {
                let mrel = i32::try_from(i64::from(moff) - i64::from(tbl)).map_err(|_| {
                    X64CompileError::Failed("aarch64: import mod rel32 overflow".into())
                })?;
                let nrel = i32::try_from(i64::from(noff) - i64::from(tbl)).map_err(|_| {
                    X64CompileError::Failed("aarch64: import name rel32 overflow".into())
                })?;
                let pos = (tbl as usize) + i * 16;
                rodata[pos..pos + 4].copy_from_slice(&mrel.to_le_bytes());
                rodata[pos + 4..pos + 8].copy_from_slice(&mlen.to_le_bytes());
                rodata[pos + 8..pos + 12].copy_from_slice(&nrel.to_le_bytes());
                rodata[pos + 12..pos + 16].copy_from_slice(&nlen.to_le_bytes());
            }
            tbl
        };

        let mut get_global_items = Vec::new();
        let mut set_global_items = Vec::new();
        for (name, gi, vt, mutable) in &module.exported_globals {
            let Some(kind) = global_kind_code(*vt) else {
                continue;
            };
            let (noff, nlen) = push_ro_str(&mut rodata, name)?;
            match module.global_consts[*gi] {
                Some(c) => {
                    let bits: u64 = match c {
                        x64_mod::X64ConstVal::I32(v) => u64::from(v as u32),
                        x64_mod::X64ConstVal::I64(v) => v as u64,
                        x64_mod::X64ConstVal::F32(b) => u64::from(b),
                        x64_mod::X64ConstVal::F64(b) => b,
                        x64_mod::X64ConstVal::RefNull => 0,
                        x64_mod::X64ConstVal::FuncRef(f) => u64::from(f) + 1,
                        x64_mod::X64ConstVal::I31(enc) => u64::from(enc),
                        x64_mod::X64ConstVal::ExternI31(enc) => {
                            x64_mod::GC_EXT_I31_TAG_HI | u64::from(enc)
                        }
                        x64_mod::X64ConstVal::V128(_) | x64_mod::X64ConstVal::RuntimeGc => continue,
                    };
                    get_global_items.push((noff, nlen, kind, 1u8, 0i32, bits));
                }
                None => {
                    let ctx_off = layout.global_offs[*gi];
                    get_global_items.push((noff, nlen, kind, 0u8, ctx_off, 0u64));
                    if *mutable {
                        let is64 = u8::from(!matches!(
                            vt,
                            wtime_types::ValType::I32 | wtime_types::ValType::F32
                        ));
                        set_global_items.push((noff, nlen, ctx_off, is64));
                    }
                }
            }
        }
        let get_global_count = u32::try_from(get_global_items.len()).map_err(|_| {
            X64CompileError::Failed("aarch64: global export count exceeds u32".into())
        })?;
        let get_global_table_off = if get_global_items.is_empty() {
            0
        } else {
            let tbl = append_rodata(&mut rodata, 8, &vec![0u8; get_global_items.len() * 24])
                .map_err(X64CompileError::Failed)?;
            for (i, &(noff, nlen, kind, is_const, ctx_off, const_bits)) in
                get_global_items.iter().enumerate()
            {
                let nrel = i32::try_from(i64::from(noff) - i64::from(tbl)).map_err(|_| {
                    X64CompileError::Failed("aarch64: get_global name rel32 overflow".into())
                })?;
                let pos = (tbl as usize) + i * 24;
                rodata[pos..pos + 4].copy_from_slice(&nrel.to_le_bytes());
                rodata[pos + 4..pos + 8].copy_from_slice(&nlen.to_le_bytes());
                rodata[pos + 8] = kind;
                rodata[pos + 9] = is_const;
                rodata[pos + 12..pos + 16].copy_from_slice(&ctx_off.to_le_bytes());
                rodata[pos + 16..pos + 24].copy_from_slice(&const_bits.to_le_bytes());
            }
            tbl
        };

        let set_global_count = u32::try_from(set_global_items.len()).map_err(|_| {
            X64CompileError::Failed("aarch64: mutable global export count exceeds u32".into())
        })?;
        let set_global_table_off = if set_global_items.is_empty() {
            0
        } else {
            let tbl = append_rodata(&mut rodata, 4, &vec![0u8; set_global_items.len() * 16])
                .map_err(X64CompileError::Failed)?;
            for (i, &(noff, nlen, ctx_off, is64)) in set_global_items.iter().enumerate() {
                let nrel = i32::try_from(i64::from(noff) - i64::from(tbl)).map_err(|_| {
                    X64CompileError::Failed("aarch64: set_global name rel32 overflow".into())
                })?;
                let pos = (tbl as usize) + i * 16;
                rodata[pos..pos + 4].copy_from_slice(&nrel.to_le_bytes());
                rodata[pos + 4..pos + 8].copy_from_slice(&nlen.to_le_bytes());
                rodata[pos + 8..pos + 12].copy_from_slice(&ctx_off.to_le_bytes());
                rodata[pos + 12] = is64;
            }
            tbl
        };

        (
            imp_table_off,
            imp_count,
            get_global_table_off,
            get_global_count,
            set_global_table_off,
            set_global_count,
        )
    } else {
        (0, 0, 0, 0, 0, 0)
    };

    let tables = RuntimeTables {
        trap_table_off,
        imp_table_off,
        imp_count,
        call_export_table_off: 0,
        call_export_count: 0,
        get_global_table_off,
        get_global_count,
        set_global_table_off,
        set_global_count,
        data_segs,
        v128_global_inits: Vec::new(),
        passive_data_table_off,
        elem_seg_table_off,
        active_dyn_elem_inits,
        func_sig_ro_off,
        func_addr_ro_off,
    };

    // 2. Try incremental compilation against `a64-inc`, falling back cleanly to full parallel cold compile.
    let n_defs = validated.decoded().code.len();
    let fn_wasm_body_offs: Vec<u32> = if opts.debug_info {
        validated
            .decoded()
            .code
            .iter()
            .map(|b| (b.span.start as u32).max(1))
            .collect()
    } else {
        Vec::new()
    };
    outline
        .check_definitions(n_defs)
        .map_err(X64CompileError::Failed)?;
    let groups = Mutex::new(outline::Groups::new());
    let plan = startup.as_ref().and_then(|(plan, _)| *plan);
    if let Some(plan) = plan {
        plan.check_definitions(n_defs)
            .map_err(X64CompileError::Failed)?;
    }
    let mut placed = vec![false; n_defs];
    for &ordinal in defined_order {
        let Some(slot) = placed.get_mut(ordinal as usize) else {
            return Err(X64CompileError::Failed(format!(
                "layout ordinal {ordinal} exceeds defined function count {n_defs}"
            )));
        };
        if std::mem::replace(slot, true) {
            return Err(X64CompileError::Failed(format!(
                "duplicate layout ordinal {ordinal}"
            )));
        }
    }
    let data_order: Vec<usize> = defined_order
        .iter()
        .map(|&id| id as usize)
        .chain((0..n_defs).filter(|&id| !placed[id]))
        .collect();
    let n_imports = module.imports.len();
    let n_total = n_imports + n_defs;
    let n_workers = resolve_a64_jobs(opts.jobs).min(n_defs.max(1));
    let global_words = module.globals.len().div_ceil(64);
    let abi_hash = compute_a64_abi_hash(opts, n_defs, &module, &layout);

    let mut inc_reused_funcs = 0usize;
    let mut fn_asms_opt: Option<Vec<A64Asm>> = None;
    type PendingA64CacheSave = (PathBuf, Option<A64IncCacheData>, Option<ValIndexData>);
    let mut pending_cache_save: Option<PendingA64CacheSave> = None;

    let body_hashes_opt: Option<Vec<[u8; 32]>> = if inc_enabled && n_defs > 0 {
        if let Some(h) = pre_body_hashes.take() {
            Some(h)
        } else {
            let dec = validated.decoded();
            let spans: Vec<(usize, usize)> = dec
                .code
                .iter()
                .map(|b| (b.span.start, b.span.end))
                .collect();
            Some(hash_spans_parallel(wasm, &spans, n_workers))
        }
    } else {
        None
    };

    if inc_enabled
        && n_defs > 0
        && let Some(ref bhs) = body_hashes_opt
    {
        let mut from_session = false;
        let loaded_prev = session
            .and_then(|s| s.get_inc(&abi_hash))
            .filter(|c| {
                c.abi_hash == abi_hash
                    && c.global_words == global_words
                    && !c.hit_inline_cap
                    && c.funcs.len() == n_defs
            })
            .map(|c| {
                from_session = true;
                (*c).clone()
            })
            .or_else(|| {
                opts.inc_cache_dir.as_deref().and_then(|cache_dir| {
                    load_a64_inc_cache_checked(
                        cache_dir,
                        &abi_hash,
                        n_defs,
                        n_total,
                        global_words,
                        rodata.len(),
                        Some(bhs.as_slice()),
                    )
                })
            });
        if let Some(prev_cache) = loaded_prev {
            if !from_session && let Some(sess) = session {
                sess.put_inc(abi_hash, Arc::new(prev_cache.clone()));
            }
            let prev_topo_cycle = pre_vidx.as_ref().and_then(|v| {
                (v.topo_bottom_up.len() == n_defs && v.in_cycle.len() == n_defs)
                    .then_some((v.topo_bottom_up.as_slice(), v.in_cycle.as_slice()))
            });
            if let Some((asms, updated_cache, reused, topo_bu, in_cyc)) =
                try_compile_a64_incremental(
                    &mut validated,
                    &module,
                    &layout,
                    opts,
                    &cross_inlines,
                    n_workers,
                    abi_hash,
                    bhs,
                    prev_cache,
                    prev_topo_cycle,
                    &budget,
                )?
            {
                inc_reused_funcs = reused;
                fn_asms_opt = Some(asms);
                let need_vidx_save = updated_cache.is_some()
                    || pre_vidx.as_ref().is_none_or(|v| v.abi_hash != abi_hash);
                let vidx_opt = if need_vidx_save
                    && let Some(sh) = shell_hash_opt
                    && admit_summaries.len() == n_defs
                {
                    let mut prev_bodies = pre_vidx.take().map(|v| v.bodies);
                    let mut v_bodies = Vec::with_capacity(n_defs);
                    for (bi, a) in admit_summaries.drain(..).enumerate() {
                        if let Some(ref mut pbs) = prev_bodies
                            && pre_admit_skip.get(bi).copied().unwrap_or(false)
                            && pbs[bi].raw_body_hash == bhs[bi]
                        {
                            v_bodies.push(std::mem::replace(
                                &mut pbs[bi],
                                ValBodyEntry {
                                    raw_body_hash: [0u8; 32],
                                    total_locals: 0,
                                    insn_count: 0,
                                    imm_elems: 0,
                                    saw_data_count_op: false,
                                    uses_exceptions: false,
                                    uses_bulk_data: false,
                                    uses_bulk_elem: false,
                                    uses_gc: false,
                                    uses_threads: false,
                                    uses_continuations: false,
                                    written_extra_mems: 0,
                                    dyn_table_ops: Vec::new(),
                                    sig_arity: 0,
                                    br_table_entries: 0,
                                    g_reads: Vec::new(),
                                    g_writes: Vec::new(),
                                    ci_pairs: Vec::new(),
                                },
                            ));
                        } else {
                            v_bodies.push(build_val_body_entry(bhs[bi], a));
                        }
                    }
                    Some(ValIndexData {
                        shell_hash: sh,
                        abi_hash,
                        bodies: v_bodies,
                        topo_bottom_up: topo_bu,
                        in_cycle: in_cyc,
                    })
                } else {
                    None
                };
                if let Some(sess) = session {
                    if let Some(ref data) = updated_cache {
                        sess.put_inc(abi_hash, Arc::new(data.clone()));
                    }
                    if let Some(ref vidx) = vidx_opt {
                        sess.put_vidx(vidx.shell_hash, Arc::new(vidx.clone()));
                    }
                }
                if let Some(cache_dir) = opts.inc_cache_dir.as_deref()
                    && (updated_cache.is_some() || vidx_opt.is_some())
                {
                    pending_cache_save = Some((cache_dir.to_path_buf(), updated_cache, vidx_opt));
                }
            }
        }
    }

    let startup_code: Option<Vec<OnceLock<StartupCode>>> = startup
        .as_ref()
        .map(|_| (0..n_defs).map(|_| OnceLock::new()).collect());
    let mut fn_asms: Vec<A64Asm> = if let Some(asms) = fn_asms_opt {
        asms
    } else {
        // Cold path: ensure every body is decoded (if incremental validation skipped any).
        for bi in 0..n_defs {
            validated.ensure_body_decoded(bi)?;
        }
        let decoded = validated.decoded();

        let mut work_order: Vec<usize> = (0..n_defs).collect();
        if n_workers > 1 && n_defs > 1 {
            work_order.sort_unstable_by(|&a, &b| {
                decoded.code[b]
                    .instructions
                    .len()
                    .cmp(&decoded.code[a].instructions.len())
                    .then_with(|| a.cmp(&b))
            });
        }

        let mut irs: Vec<IrFunc> = if n_workers <= 1 || n_defs <= 1 {
            let mut out = Vec::with_capacity(n_defs);
            let mut opt_scratch = OptIrScratch::default();
            for di in 0..n_defs {
                budget.check_deadline().map_err(X64CompileError::Failed)?;
                let mut ir = lower_wasm_to_ir_with_budget_and_scratch(
                    decoded,
                    &module,
                    n_imports + di,
                    opts.optimize,
                    Some(&budget),
                    &mut opt_scratch,
                )
                .map_err(X64CompileError::AdmissionRejected)?;
                if opts.optimize {
                    opt::prune_early_block_params(&mut ir, Some(&budget))
                        .map_err(X64CompileError::Failed)?;
                    if layout.pgo_gen.is_none() && active_pgo.is_none() {
                        let _ = opt::devirtualize_static_single_target_indirect_calls_in_func(
                            &mut ir, &module,
                        )
                        .map_err(X64CompileError::Failed)?;
                    }
                    if layout.pgo_gen.is_none() && !cross_inlines.is_empty() {
                        let _ = opt::inline_cross_module_leaves_in_func(
                            &mut ir,
                            &cross_inlines,
                            Some(&budget),
                        )
                        .map_err(X64CompileError::Failed)?;
                    }
                }
                out.push(ir);
            }
            out
        } else {
            let worker_irs: Mutex<Vec<Vec<(usize, IrFunc)>>> =
                Mutex::new(Vec::with_capacity(n_workers));
            let next_pos = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<(usize, X64CompileError)>> = Mutex::new(None);
            let run_lower = || {
                let mut local_out: Vec<(usize, IrFunc)> = Vec::new();
                let mut opt_scratch = OptIrScratch::default();
                loop {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                    if pos >= n_defs {
                        break;
                    }
                    let di = work_order[pos];
                    let res = budget
                        .check_deadline()
                        .map_err(X64CompileError::Failed)
                        .and_then(|()| {
                            let mut ir = lower_wasm_to_ir_with_budget_and_scratch(
                                decoded,
                                &module,
                                n_imports + di,
                                opts.optimize,
                                Some(&budget),
                                &mut opt_scratch,
                            )
                            .map_err(X64CompileError::AdmissionRejected)?;
                            if opts.optimize {
                                opt::prune_early_block_params(&mut ir, Some(&budget))
                                    .map_err(X64CompileError::Failed)?;
                                if layout.pgo_gen.is_none() && active_pgo.is_none() {
                                    let _ =
                                        opt::devirtualize_static_single_target_indirect_calls_in_func(
                                            &mut ir, &module,
                                        )
                                        .map_err(X64CompileError::Failed)?;
                                }
                                if layout.pgo_gen.is_none() && !cross_inlines.is_empty() {
                                    let _ = opt::inline_cross_module_leaves_in_func(
                                        &mut ir,
                                        &cross_inlines,
                                        Some(&budget),
                                    )
                                    .map_err(X64CompileError::Failed)?;
                                }
                            }
                            Ok(ir)
                        });
                    match res {
                        Ok(ir) => local_out.push((di, ir)),
                        Err(err) => {
                            failed.store(true, Ordering::Release);
                            let mut g = first_err.lock().unwrap_or_else(|g| g.into_inner());
                            if g.as_ref().is_none_or(|(prev, _)| di < *prev) {
                                *g = Some((di, err));
                            }
                            break;
                        }
                    }
                }
                worker_irs
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .push(local_out);
            };
            std::thread::scope(|s| {
                for _ in 1..n_workers {
                    let _ = std::thread::Builder::new().spawn_scoped(s, run_lower);
                }
                run_lower();
            });
            if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
                return Err(err);
            }
            let mut ir_slots: Vec<Option<IrFunc>> = (0..n_defs).map(|_| None).collect();
            for batch in worker_irs.into_inner().unwrap_or_else(|g| g.into_inner()) {
                for (di, ir) in batch {
                    ir_slots[di] = Some(ir);
                }
            }
            ir_slots.into_iter().map(Option::unwrap).collect()
        };

        let mut pre_callees_save: Vec<Vec<(u32, u32)>> = Vec::new();
        let mut pre_inlinable_save: Vec<bool> = Vec::new();
        let mut inl_callees_cap: Vec<Vec<u32>> = Vec::new();
        let mut inl_added_cap: Vec<u32> = Vec::new();
        let mut hit_inline_cap = false;
        let mut tracking_ok = false;
        let mut topo_cycle_save: Option<(Vec<usize>, Vec<bool>)> = None;

        if layout.pgo_gen.is_some() {
            opt::instrument_pgo(&mut irs, pgo_n_ci_sites).map_err(X64CompileError::Failed)?;
        } else if let Some(prof) = active_pgo
            && opts.optimize
        {
            let devirted = opt::devirtualize_hot_indirect_calls(&mut irs, &module, prof)
                .map_err(X64CompileError::Failed)?;
            if devirted > 0 && !cross_inlines.is_empty() {
                for ir in &mut irs {
                    let _ =
                        opt::inline_cross_module_leaves_in_func(ir, &cross_inlines, Some(&budget))
                            .map_err(X64CompileError::Failed)?;
                }
            }
        }

        let (effects, mut own_effs_save) = if opts.optimize && n_defs > 0 {
            if layout.pgo_gen.is_some() {
                // Keep exact un-inlined call-entry counts during `--pgo-gen`.
            } else {
                let mut pre_inst_counts: Vec<usize> = Vec::with_capacity(n_defs);
                let mut pre_was_inlinable: Vec<bool> = Vec::with_capacity(n_defs);
                let mut pre_callees: Vec<Vec<(u32, u32)>> = Vec::with_capacity(n_defs);
                let mut ok_pre = true;
                for ir in &irs {
                    if let Some((ic, inl, cs)) =
                        opt::try_collect_pre_inline_summary(ir, n_imports, n_defs)
                    {
                        pre_inst_counts.push(ic);
                        pre_was_inlinable.push(inl && (!opts.optimize_for_size || ic <= 4));
                        pre_callees.push(cs);
                    } else {
                        ok_pre = false;
                        break;
                    }
                }
                if ok_pre {
                    let mut counts = vec![0u32; n_defs];
                    let mut edges: Vec<Vec<usize>> = Vec::with_capacity(n_defs);
                    for cs in &pre_callees {
                        edges.push(cs.iter().map(|&(c, _)| c as usize).collect());
                        for &(c, cnt) in cs {
                            counts[c as usize] = counts[c as usize].saturating_add(cnt);
                        }
                    }
                    let (in_cycle, topo) = opt::call_graph_sccs_from_edges(&edges);
                    let mut opt_irs: Vec<Option<IrFunc>> = irs.into_iter().map(Some).collect();
                    let mode = if inc_enabled {
                        InlineMode::ColdCaptureCache
                    } else {
                        InlineMode::ColdNoCache
                    };
                    let res = if active_pgo.is_some() {
                        opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
                            &mut opt_irs,
                            &in_cycle,
                            &topo,
                            &counts,
                            &module,
                            0,
                            mode,
                            n_workers,
                            Some(&pre_callees),
                            Some(&pre_inst_counts),
                            Some(&pre_was_inlinable),
                            active_pgo,
                            opts.optimize_for_size,
                            Some(&budget),
                        )
                        .map_err(X64CompileError::Failed)?
                    } else {
                        opt::inline_small_helpers_subset_parallel_with_pre(
                            &mut opt_irs,
                            &inline_exclusions(
                                &in_cycle,
                                &pre_was_inlinable,
                                opts.optimize_for_size,
                            ),
                            &topo,
                            &counts,
                            &module,
                            0,
                            mode,
                            n_workers,
                            Some(&pre_callees),
                            Some(&pre_inst_counts),
                            Some(&pre_was_inlinable),
                            Some(&budget),
                        )
                        .map_err(X64CompileError::Failed)?
                    };
                    if let Some(track) = res {
                        hit_inline_cap = track.hit_module_cap;
                        tracking_ok = track.tracking_complete;
                        inl_callees_cap = track.inlined_callees;
                        inl_added_cap = track.added_insts;
                        if inc_enabled && tracking_ok {
                            pre_callees_save = pre_callees;
                            pre_inlinable_save = pre_was_inlinable;
                            topo_cycle_save = Some((topo, in_cycle));
                        }
                    }
                    irs = opt_irs.into_iter().map(|o| o.unwrap()).collect();
                } else {
                    if !opts.optimize_for_size {
                        inline_small_helpers(&mut irs, &module, Some(&budget))
                            .map_err(X64CompileError::Failed)?;
                    }
                    hit_inline_cap = true;
                }
            }
            let own_effs: Vec<FnOwnEffects> = if n_workers > 1 && n_defs >= 64 {
                let eff_workers = n_workers.min(n_defs / 32).max(1);
                let chunk_sz = n_defs.div_ceil(eff_workers);
                let mut out: Vec<Option<FnOwnEffects>> = (0..n_defs).map(|_| None).collect();
                let oom = AtomicBool::new(false);
                let irs_ref = irs.as_slice();
                let mod_ref = &module;
                std::thread::scope(|s| {
                    for (ci, slot_chunk) in out.chunks_mut(chunk_sz).enumerate() {
                        let start = ci * chunk_sz;
                        let oom_ref = &oom;
                        let is_last = start + slot_chunk.len() == n_defs;
                        let mut run = move || {
                            for (off, slot) in slot_chunk.iter_mut().enumerate() {
                                if oom_ref.load(Ordering::Relaxed) {
                                    return;
                                }
                                let bi = start + off;
                                match try_compute_fn_own_effects(&irs_ref[bi], mod_ref, n_total) {
                                    Some(eff) => *slot = Some(eff),
                                    None => {
                                        oom_ref.store(true, Ordering::Release);
                                        return;
                                    }
                                }
                            }
                        };
                        if is_last {
                            run();
                        } else {
                            let _ = std::thread::Builder::new().spawn_scoped(s, run);
                        }
                    }
                });
                if oom.load(Ordering::Acquire) {
                    return Err(X64CompileError::Failed(
                        "aarch64: out of memory computing effects".into(),
                    ));
                }
                for (bi, slot) in out.iter_mut().enumerate() {
                    if slot.is_none() {
                        let s = try_compute_fn_own_effects(&irs[bi], &module, n_total).ok_or_else(
                            || {
                                X64CompileError::Failed(
                                    "aarch64: out of memory computing effects".into(),
                                )
                            },
                        )?;
                        *slot = Some(s);
                    }
                }
                out.into_iter().map(|o| o.unwrap()).collect()
            } else {
                let mut own_effs = Vec::with_capacity(n_defs);
                for ir in &irs {
                    let s = try_compute_fn_own_effects(ir, &module, n_total).ok_or_else(|| {
                        X64CompileError::Failed("aarch64: out of memory computing effects".into())
                    })?;
                    own_effs.push(s);
                }
                own_effs
            };
            let eff = compute_module_effects_from_summaries(&own_effs, &module, Some(&budget))
                .map_err(X64CompileError::Failed)?;
            (Some(eff), Some(own_effs))
        } else {
            (None, None)
        };

        if layout.is_store {
            opt::mark_context_switching_functions(&mut irs, n_imports, &budget)
                .map_err(X64CompileError::Failed)?;
        }
        let ctx_switch_flags_save: Option<std::sync::Arc<[u8]>> = if layout.is_store {
            irs.first()
                .and_then(|ir| ir.context_switching_funcs.clone())
        } else {
            None
        };
        let mut tail_info_save: Vec<(bool, Vec<u32>)> = Vec::new();
        if inc_enabled && tracking_ok && n_defs > 0 {
            let mut infos = Vec::with_capacity(n_defs);
            let mut ok = true;
            for ir in &irs {
                if let Some(info) = extract_a64_tail_info(ir, n_total) {
                    infos.push(info);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                tail_info_save = infos;
            }
        }

        // For `--pgo-gen` builds, run Stage 2 optimization first so `WTPGO2` edge counter IDs
        // bind 1:1 to post-Stage-2 CFG block IDs before lowering and export/entry emission.
        if let Some(ref pgo_init) = layout.pgo_gen {
            let mut scratch = Stage2Scratch::default();
            for (di, ir) in irs.iter_mut().enumerate() {
                if let Some(ref eff) = effects {
                    optimize_func_stage2_with_pgo(
                        ir,
                        &module,
                        eff,
                        opts.spectre_mitigations,
                        opts.optimize_for_size,
                        layout.consume_fuel,
                        active_pgo,
                        di as u32,
                        Some(&budget),
                        &mut scratch,
                    )
                    .map_err(X64CompileError::Failed)?;
                }
            }
            let max_edges = crate::pgo::max_pgo_gen_edges_for(pgo_init.n_defs, pgo_init.n_ci_sites)
                .map_err(X64CompileError::AdmissionRejected)?;
            let (edges_meta, func_cond_edges) = opt::assign_pgo_v2_edges(&irs, max_edges);
            let n_edges = u32::try_from(edges_meta.len()).map_err(|_| {
                X64CompileError::Failed("aarch64: WTPGO2 edge count exceeds u32".into())
            })?;
            let edge_meta_ro_off = if !edges_meta.is_empty() {
                let mut raw = Vec::with_capacity(edges_meta.len() * 12);
                for &(fbi, sbb, dbb) in &edges_meta {
                    raw.extend_from_slice(&fbi.to_le_bytes());
                    raw.extend_from_slice(&sbb.to_le_bytes());
                    raw.extend_from_slice(&dbb.to_le_bytes());
                }
                append_rodata(&mut rodata, 4, &raw).map_err(X64CompileError::Failed)?
            } else {
                0
            };
            layout
                .finalize_pgo_v2_edges(n_edges, edge_meta_ro_off, func_cond_edges)
                .map_err(X64CompileError::AdmissionRejected)?;
        }

        let x26_fixed_mem = !layout.is_store && layout.fixed_mem_bytes.is_some();
        let alloc_cfg = A64AllocConfig {
            host_ro_mask: host_ro_mask(&layout, opts.optimize),
            optimize_for_size: opts.optimize_for_size,
            is_store: layout.is_store,
            n_imports,
            allow_x25: layout.pinned_global.is_none(),
            allow_x26: x26_fixed_mem || module.memory.is_none(),
            allow_x27: module.memory.is_none(),
            x26_fixed_mem,
            consume_fuel: layout.consume_fuel,
        };
        let lower_function = |ir: &IrFunc, alloc: &A64AllocResult| {
            let di = ir.func_index - n_imports;
            let mut receipt = StartupCode::default();
            let request = outline.function(di);
            let build = (startup_code.is_some() || request.is_some())
                .then(|| (plan.and_then(|plan| plan.function(di)), &mut receipt));
            let lower = || {
                lower_ir_to_aarch64_with_startup(ir, alloc, &layout, &module, Some(&budget), build)
            };
            let asm = if let Some(request) = request {
                if !alloc.has_calls {
                    return Err(X64CompileError::Failed(format!(
                        "native outline definition {di} has unsaved LR"
                    )));
                }
                let mut asm =
                    outline::recording(lower).map_err(X64CompileError::AdmissionRejected)?;
                // Ordinary blocks follow the FP/LR save. A tail-call terminator
                // can restore LR inline before its final branch.
                let framed: Vec<_> = alloc
                    .block_order
                    .iter()
                    .map(|&id| {
                        !matches!(
                            ir.blocks[id as usize].term,
                            crate::x64::ir::Term::ReturnCall { .. }
                                | crate::x64::ir::Term::ReturnCallIndirect { .. }
                        )
                    })
                    .collect();
                let mut local = outline::Groups::new();
                outline::apply(
                    &mut asm,
                    &mut receipt,
                    request.digest,
                    &request.sites,
                    &framed,
                    &mut local,
                )
                .map_err(X64CompileError::Failed)?;
                outline::merge(&mut groups.lock().unwrap(), local)
                    .map_err(X64CompileError::Failed)?;
                asm
            } else {
                lower().map_err(X64CompileError::AdmissionRejected)?
            };
            if let Some(slots) = &startup_code {
                assert!(slots[di].set(receipt).is_ok(), "definition lowered twice");
            }
            Ok(asm)
        };
        let compiled_asms: Vec<A64Asm> = if n_workers <= 1 || n_defs <= 1 {
            let mut out = Vec::with_capacity(n_defs);
            let mut scratch = Stage2Scratch::default();
            let mut ra_scratch = A64RegAllocScratch::default();
            for (di, mut ir) in irs.into_iter().enumerate() {
                if layout.pgo_gen.is_none()
                    && let Some(ref eff) = effects
                {
                    optimize_func_stage2_with_pgo(
                        &mut ir,
                        &module,
                        eff,
                        opts.spectre_mitigations,
                        opts.optimize_for_size,
                        layout.consume_fuel,
                        active_pgo,
                        di as u32,
                        Some(&budget),
                        &mut scratch,
                    )
                    .map_err(X64CompileError::Failed)?;
                    if let Some(ref mut own_effs) = own_effs_save {
                        opt::append_post_stage2_direct_callees(
                            &ir,
                            &mut own_effs[di].direct_callees,
                        );
                    }
                }
                if opts.verify {
                    verify_ir(&ir, &module).map_err(X64CompileError::Failed)?;
                }
                let alloc = allocate_with_config_pgo_and_scratch(
                    &ir,
                    alloc_cfg,
                    active_pgo,
                    Some(&budget),
                    &mut ra_scratch,
                )
                .map_err(X64CompileError::AdmissionRejected)?;
                out.push(lower_function(&ir, &alloc)?);
            }
            out
        } else {
            // Sort ascending by SSA value count so `.pop()` pops largest functions first (LPT),
            // and drain up to 15 small functions (`<= 96` vals) per lock to cut mutex contention.
            let mut queue_vec: Vec<(usize, IrFunc)> = irs.into_iter().enumerate().collect();
            queue_vec.sort_unstable_by(|(a_di, a_ir), (b_di, b_ir)| {
                a_ir.val_tys
                    .len()
                    .cmp(&b_ir.val_tys.len())
                    .then_with(|| Reverse(*a_di).cmp(&Reverse(*b_di)))
            });
            type A64WorkerBatch = Vec<(usize, A64Asm, Vec<u32>)>;
            let work_queue: Mutex<Vec<(usize, IrFunc)>> = Mutex::new(queue_vec);
            let worker_asms: Mutex<Vec<A64WorkerBatch>> = Mutex::new(Vec::with_capacity(n_workers));
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<(usize, X64CompileError)>> = Mutex::new(None);
            let eff_ref = effects.as_ref();
            let own_effs_ref = own_effs_save.as_deref();
            let capture_post_dc = inc_enabled && tracking_ok && own_effs_ref.is_some();
            let run_compile = || {
                let mut local_out: Vec<(usize, A64Asm, Vec<u32>)> = Vec::new();
                let mut local_batch: Vec<(usize, IrFunc)> = Vec::with_capacity(16);
                let mut scratch = Stage2Scratch::default();
                let mut ra_scratch = A64RegAllocScratch::default();
                'outer: loop {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    {
                        let mut q = work_queue.lock().unwrap_or_else(|g| g.into_inner());
                        let Some((di, ir)) = q.pop() else {
                            break;
                        };
                        let small = ir.val_tys.len() <= 96;
                        local_batch.push((di, ir));
                        if small {
                            let take = q.len().min(15);
                            let split = q.len() - take;
                            local_batch.extend(q.drain(split..));
                        }
                    }
                    for (di, mut ir) in local_batch.drain(..) {
                        if failed.load(Ordering::Acquire) {
                            break 'outer;
                        }
                        let res = (|| -> Result<(A64Asm, Vec<u32>), X64CompileError> {
                            let mut extra_dc = Vec::new();
                            if layout.pgo_gen.is_none()
                                && let Some(eff) = eff_ref
                            {
                                optimize_func_stage2_with_pgo(
                                    &mut ir,
                                    &module,
                                    eff,
                                    opts.spectre_mitigations,
                                    opts.optimize_for_size,
                                    layout.consume_fuel,
                                    active_pgo,
                                    di as u32,
                                    Some(&budget),
                                    &mut scratch,
                                )
                                .map_err(X64CompileError::Failed)?;
                                if capture_post_dc && let Some(own_effs) = own_effs_ref {
                                    let existing = &own_effs[di].direct_callees;
                                    opt::append_post_stage2_direct_callees(&ir, &mut extra_dc);
                                    extra_dc.retain(|f| existing.binary_search(f).is_err());
                                }
                            }
                            if opts.verify {
                                verify_ir(&ir, &module).map_err(X64CompileError::Failed)?;
                            }
                            let alloc = allocate_with_config_pgo_and_scratch(
                                &ir,
                                alloc_cfg,
                                active_pgo,
                                Some(&budget),
                                &mut ra_scratch,
                            )
                            .map_err(X64CompileError::AdmissionRejected)?;
                            Ok((lower_function(&ir, &alloc)?, extra_dc))
                        })();
                        match res {
                            Ok((fa, extra_dc)) => local_out.push((di, fa, extra_dc)),
                            Err(err) => {
                                failed.store(true, Ordering::Release);
                                let mut g = first_err.lock().unwrap_or_else(|g| g.into_inner());
                                if g.as_ref().is_none_or(|(prev, _)| di < *prev) {
                                    *g = Some((di, err));
                                }
                                break 'outer;
                            }
                        }
                    }
                }
                worker_asms
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .push(local_out);
            };
            std::thread::scope(|s| {
                for _ in 1..n_workers {
                    let _ = std::thread::Builder::new().spawn_scoped(s, run_compile);
                }
                run_compile();
            });
            if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
                return Err(err);
            }
            let mut asm_slots: Vec<Option<A64Asm>> = (0..n_defs).map(|_| None).collect();
            for batch in worker_asms.into_inner().unwrap_or_else(|g| g.into_inner()) {
                for (di, fa, extra_dc) in batch {
                    if !extra_dc.is_empty()
                        && let Some(ref mut own_effs) = own_effs_save
                    {
                        own_effs[di].direct_callees.extend(extra_dc);
                        crate::x64::sort::sort_u32(&mut own_effs[di].direct_callees);
                        own_effs[di].direct_callees.dedup();
                    }
                    asm_slots[di] = Some(fa);
                }
            }
            asm_slots.into_iter().map(Option::unwrap).collect()
        };

        // Snapshot cold build into `A64AotSession` RAM and/or `a64-inc` + `.vidx` so the next 1-fn edit hits warm cache!
        if inc_enabled
            && tracking_ok
            && n_defs > 0
            && let (Some(bhs), Some(eff), Some(own_effs)) =
                (body_hashes_opt.as_ref(), effects.as_ref(), own_effs_save)
            && pre_callees_save.len() == n_defs
            && pre_inlinable_save.len() == n_defs
            && tail_info_save.len() == n_defs
        {
            let mut cached_funcs = Vec::with_capacity(n_defs);
            let mut all_ok = true;
            for bi in 0..n_defs {
                let ch = hash_a64_callee_deps(
                    &own_effs[bi].direct_callees,
                    eff,
                    ctx_switch_flags_save.as_deref(),
                );
                let inl_c = inl_callees_cap.get(bi).cloned().unwrap_or_default();
                let inl_a = inl_added_cap.get(bi).copied().unwrap_or(0);
                let (has_rci, tail_c) = std::mem::take(&mut tail_info_save[bi]);
                if let Some(cf) = try_build_cached_a64_fn(
                    bhs[bi],
                    pre_inlinable_save[bi],
                    has_rci,
                    std::mem::take(&mut pre_callees_save[bi]),
                    inl_c,
                    inl_a,
                    own_effs[bi].clone(),
                    tail_c,
                    ch,
                    &compiled_asms[bi],
                ) {
                    cached_funcs.push(cf);
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok {
                let data = A64IncCacheData {
                    abi_hash,
                    global_words,
                    hit_inline_cap,
                    funcs: cached_funcs,
                    backing: None,
                    base_checksum: None,
                    delta_dirty: Vec::new(),
                };
                let vidx_opt = if let (Some(sh), Some((topo_bu, in_cyc))) =
                    (shell_hash_opt, topo_cycle_save)
                    && admit_summaries.len() == n_defs
                {
                    let mut prev_bodies = pre_vidx.take().map(|v| v.bodies);
                    let mut v_bodies = Vec::with_capacity(n_defs);
                    for (bi, a) in admit_summaries.drain(..).enumerate() {
                        if let Some(ref mut pbs) = prev_bodies
                            && pre_admit_skip.get(bi).copied().unwrap_or(false)
                            && pbs[bi].raw_body_hash == bhs[bi]
                        {
                            v_bodies.push(std::mem::replace(
                                &mut pbs[bi],
                                ValBodyEntry {
                                    raw_body_hash: [0u8; 32],
                                    total_locals: 0,
                                    insn_count: 0,
                                    imm_elems: 0,
                                    saw_data_count_op: false,
                                    uses_exceptions: false,
                                    uses_bulk_data: false,
                                    uses_bulk_elem: false,
                                    uses_gc: false,
                                    uses_threads: false,
                                    uses_continuations: false,
                                    written_extra_mems: 0,
                                    dyn_table_ops: Vec::new(),
                                    sig_arity: 0,
                                    br_table_entries: 0,
                                    g_reads: Vec::new(),
                                    g_writes: Vec::new(),
                                    ci_pairs: Vec::new(),
                                },
                            ));
                        } else {
                            v_bodies.push(build_val_body_entry(bhs[bi], a));
                        }
                    }
                    Some(ValIndexData {
                        shell_hash: sh,
                        abi_hash,
                        bodies: v_bodies,
                        topo_bottom_up: topo_bu,
                        in_cycle: in_cyc,
                    })
                } else {
                    None
                };
                if let Some(sess) = session {
                    sess.put_inc(abi_hash, Arc::new(data.clone()));
                    if let Some(ref vidx) = vidx_opt {
                        sess.put_vidx(vidx.shell_hash, Arc::new(vidx.clone()));
                    }
                }
                if let Some(cache_dir) = opts.inc_cache_dir.as_deref() {
                    pending_cache_save = Some((cache_dir.to_path_buf(), Some(data), vidx_opt));
                }
            }
        }

        compiled_asms
    };

    let mut startup_code: Vec<_> = startup_code
        .into_iter()
        .flatten()
        .map(|code| code.into_inner().expect("definition missing startup code"))
        .collect();
    let mut cold_placement: Vec<_> = (0..startup_code.len())
        .map(|_| ColdPlacement::default())
        .collect();

    // 3. Emit helpers, import/host/export trampolines, and target entry points (`StoreCdylib`, `Cdylib`, `_start`).
    let mut store_ro_info = if opts.target == X64Target::StoreCdylib {
        Some(
            x64_store_rt::build_store_rodata(&mut rodata, &module, &layout, n_defs)
                .map_err(X64CompileError::Failed)?,
        )
    } else {
        None
    };

    let late_metadata = if plan.is_some_and(|plan| plan.metadata_adjacent) {
        let meta = store_ro_info.as_ref().expect("Store startup layout");
        debug_assert_eq!(
            rodata.len() - meta.meta_ro_off as usize,
            meta.meta_len as usize
        );
        Some(rodata.split_off(meta.meta_ro_off as usize))
    } else {
        None
    };

    let mut helper_asms = if opts.target == X64Target::StoreCdylib {
        let uses = |id| {
            fn_asms
                .iter()
                .chain(
                    startup_code
                        .iter()
                        .filter_map(|s| s.cold.as_ref().map(|c| &c.asm)),
                )
                .any(|a| {
                    a.relocs
                        .iter()
                        .any(|r| r.target == A64RelocTarget::Helper(id))
                })
        };
        store_rt::emit_a64_store_helpers(&module, &layout, &tables, uses(HELPER_STORE_BUMP))
            .map_err(X64CompileError::Failed)?
    } else {
        emit_a64_helpers(&module, &layout, &tables).map_err(X64CompileError::Failed)?
    };
    let needs_float_fmt = opts.target == X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            (m == "goose"
                && matches!(
                    f.as_str(),
                    "print_f64" | "print_f32" | "format_f64" | "format_f32"
                ))
                || (m == "env" && f == "gs_f64_digits")
        });
    if needs_float_fmt {
        helper_asms.push((
            HELPER_GOOSE_FMT_FLOAT,
            emit_a64_helper_goose_fmt_float().map_err(X64CompileError::Failed)?,
        ));
    }
    let needs_standalone_fs = opts.target == X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            m == "env"
                && matches!(
                    f.as_str(),
                    "gs_os_file_exists"
                        | "gs_os_is_dir"
                        | "gs_os_read_file"
                        | "gs_os_write_file"
                        | "gs_os_append_file"
                        | "gs_os_make_dir"
                        | "gs_os_remove_file"
                        | "gs_os_remove_dir"
                        | "gs_os_rename_file"
                        | "gs_os_realpath"
                )
        });
    if needs_standalone_fs {
        helper_asms.push((
            HELPER_STANDALONE_FS,
            emit_a64_helper_standalone_fs().map_err(X64CompileError::Failed)?,
        ));
    }
    let needs_standalone_reserve = opts.target == X64Target::StandaloneExec
        && module.imports.iter().any(|(m, f)| {
            m == "env"
                && matches!(
                    f.as_str(),
                    "gs_os_arg"
                        | "gs_os_getenv"
                        | "gs_os_read_file"
                        | "gs_os_read_line"
                        | "gs_os_read_stdin"
                        | "gs_os_read_stdin_max"
                )
        });
    if needs_standalone_reserve {
        helper_asms.push((
            HELPER_STANDALONE_RESERVE_COPY,
            emit_a64_helper_standalone_reserve_copy(&module).map_err(X64CompileError::Failed)?,
        ));
    }

    if opts.target == X64Target::Cdylib {
        helper_asms.push((
            HELPER_READ_GLOBAL,
            emit_a64_helper_read_global(&tables).map_err(X64CompileError::Failed)?,
        ));
        if !module.imports.is_empty() {
            helper_asms.push((
                HELPER_HOST_CALL,
                emit_a64_helper_host_call(&module, &layout).map_err(X64CompileError::Failed)?,
            ));
        }
    }

    let mut import_asms: Vec<A64Asm> = Vec::new();
    let mut store_host_tramp_asms: Vec<A64Asm> = Vec::new();
    let mut store_export_tramp_asms: Vec<A64Asm> = Vec::new();
    match opts.target {
        X64Target::StandaloneExec => {
            import_asms.reserve(n_imports);
            for k in 0..n_imports {
                import_asms.push(
                    emit_a64_standalone_import_trampoline(&module, k)
                        .map_err(X64CompileError::Failed)?,
                );
            }
        }
        X64Target::Cdylib => {
            import_asms.reserve(n_imports);
            for k in 0..n_imports {
                import_asms.push(
                    emit_a64_cdylib_import_trampoline(&module, &layout, k)
                        .map_err(X64CompileError::AdmissionRejected)?,
                );
            }
        }
        X64Target::StoreCdylib => {
            let sro = store_ro_info.as_ref().unwrap();
            store_host_tramp_asms.reserve(sro.host_tramp_sigs.len());
            for (ps, rs) in &sro.host_tramp_sigs {
                store_host_tramp_asms.push(
                    store_rt::emit_a64_store_host_trampoline(ps, rs)
                        .map_err(X64CompileError::Failed)?,
                );
            }
            store_export_tramp_asms.reserve(sro.export_tramp_sigs.len());
            for (ps, rs) in &sro.export_tramp_sigs {
                store_export_tramp_asms.push(
                    store_rt::emit_a64_store_export_entry(ps, rs)
                        .map_err(X64CompileError::Failed)?,
                );
            }
        }
    }

    let (mut export_asms, standalone_asm) = match opts.target {
        X64Target::Cdylib => (
            emit_a64_exports(&module, &layout, &tables).map_err(X64CompileError::Failed)?,
            None,
        ),
        X64Target::StandaloneExec => (
            Vec::new(),
            Some(
                emit_a64_standalone_start(&module, &layout, &tables)
                    .map_err(X64CompileError::Failed)?,
            ),
        ),
        X64Target::StoreCdylib => (Vec::new(), None),
    };

    // 4. Append all per-function / import / helper / export / store-trampoline local `.rodata`
    //    and reserve post-link GC safepoint table in `.rodata`.
    let mut export_lro: Vec<u32> = Vec::with_capacity(export_asms.len());
    for (_, a) in &export_asms {
        let off = if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        };
        export_lro.push(off);
    }
    let standalone_lro = if let Some(a) = &standalone_asm {
        if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        }
    } else {
        0
    };
    let mut helper_lro: Vec<u32> = Vec::with_capacity(helper_asms.len());
    for (_, a) in &helper_asms {
        let off = if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        };
        helper_lro.push(off);
    }
    let mut import_lro: Vec<u32> = Vec::with_capacity(import_asms.len());
    for a in &import_asms {
        let off = if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        };
        import_lro.push(off);
    }
    let mut store_host_lro: Vec<u32> = Vec::with_capacity(store_host_tramp_asms.len());
    for a in &store_host_tramp_asms {
        let off = if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        };
        store_host_lro.push(off);
    }
    let mut store_export_lro: Vec<u32> = Vec::with_capacity(store_export_tramp_asms.len());
    for a in &store_export_tramp_asms {
        let off = if a.local_rodata.is_empty() {
            0
        } else {
            append_rodata(&mut rodata, 16, &a.local_rodata).map_err(X64CompileError::Failed)?
        };
        store_export_lro.push(off);
    }
    let mut fn_lro = vec![0u32; n_defs];
    for &di in &data_order {
        let local = &fn_asms[di].local_rodata;
        if !local.is_empty() {
            fn_lro[di] = append_rodata(&mut rodata, 16, local).map_err(X64CompileError::Failed)?;
        }
        if let Some(cold) = startup_code.get_mut(di).and_then(|code| code.cold.as_mut()) {
            let placement = &mut cold_placement[di];
            if !cold.asm.local_rodata.is_empty() {
                placement.rodata = append_rodata(&mut rodata, 16, &cold.asm.local_rodata)
                    .map_err(X64CompileError::Failed)?;
            }
            // Reserve the GC table once for both fragments. Keep the ordinal
            // of the first cold return PC so linking can rebase exactly those entries.
            let points = &mut fn_asms[di].safepoints;
            placement.first_safepoint = points.len();
            points.append(&mut cold.asm.safepoints);
        }
    }
    let gc_safepoint_ro_off: Option<u32> = if module.needs_safepoints() {
        let sp_bytes = store_rt::planned_a64_safepoint_table_bytes(&fn_asms)
            .map_err(X64CompileError::Failed)?;
        let off =
            append_rodata(&mut rodata, 8, &vec![0u8; sp_bytes]).map_err(X64CompileError::Failed)?;
        Some(off)
    } else {
        None
    };

    if let Some(meta) = &mut store_ro_info {
        if let Some(bytes) = late_metadata {
            meta.meta_ro_off =
                append_rodata(&mut rodata, 8, &bytes).map_err(X64CompileError::Failed)?;
        }
        // Emit the Store descriptor once the metadata offset is final.
        let descriptor = store_rt::emit_a64_store_get_desc(&module, &layout, meta)
            .map_err(X64CompileError::Failed)?;
        debug_assert!(descriptor.local_rodata.is_empty());
        export_asms.push((x64_store_rt::STORE_EXPORT_NAMES[0], descriptor));
        export_lro.push(0);
    }

    // 5. Place all `.text` sections (16-byte aligned in Speed mode, 4-byte aligned in Size mode).
    let fn_align = if opts.optimize_for_size { 4 } else { 16 };
    let mut text = Vec::new();
    let pad_text = |text: &mut Vec<u8>| {
        let next = align_up(text.len(), fn_align);
        while text.len() < next {
            text.extend_from_slice(&0xd503_201fu32.to_le_bytes()); // AArch64 NOP
        }
    };

    let mut export_defs: Vec<(String, u64, u64)> = Vec::with_capacity(export_asms.len());
    let mut export_offs: Vec<usize> = Vec::with_capacity(export_asms.len());
    for (name, a) in &export_asms {
        pad_text(&mut text);
        let off = text.len();
        export_offs.push(off);
        export_defs.push(((*name).to_string(), off as u64, a.code.len() as u64));
        text.extend_from_slice(&a.code);
    }

    let standalone_off = if let Some(a) = &standalone_asm {
        pad_text(&mut text);
        let off = text.len();
        text.extend_from_slice(&a.code);
        Some(off)
    } else {
        None
    };

    let mut helper_offs: Vec<Option<usize>> = vec![None; HELPER_STORE_COLLECT_COMMON as usize + 1];
    for (hid, a) in &helper_asms {
        pad_text(&mut text);
        let off = text.len();
        helper_offs[*hid as usize] = Some(off);
        text.extend_from_slice(&a.code);
    }

    // `func_offs[0..n_total]`: import trampolines (`0..n_imports`), then defined functions (`n_imports..`).
    let mut func_offs: Vec<usize> = vec![0; n_total];
    for (k, a) in import_asms.iter().enumerate() {
        pad_text(&mut text);
        let off = text.len();
        func_offs[k] = off;
        text.extend_from_slice(&a.code);
    }
    let mut store_host_tramp_offs: Vec<usize> = Vec::with_capacity(store_host_tramp_asms.len());
    for a in &store_host_tramp_asms {
        pad_text(&mut text);
        let off = text.len();
        store_host_tramp_offs.push(off);
        text.extend_from_slice(&a.code);
    }
    let mut store_export_tramp_offs: Vec<usize> = Vec::with_capacity(store_export_tramp_asms.len());
    for a in &store_export_tramp_asms {
        pad_text(&mut text);
        let off = text.len();
        store_export_tramp_offs.push(off);
        text.extend_from_slice(&a.code);
    }
    let mut a64_text_order = if !defined_order.is_empty() {
        data_order
    } else if let Some(p) = active_pgo {
        p.text_layout_order()
    } else if !module.squid_cold_funcs.is_empty() {
        (0..n_defs)
            .filter(|&bi| !module.is_squid_cold(bi))
            .chain((0..n_defs).filter(|&bi| module.is_squid_cold(bi)))
            .collect()
    } else {
        data_order
    };
    if let Some(plan) = plan {
        a64_text_order.sort_by_key(|&di| plan.function(di).is_none());
    }
    let prefix_len = text.len();
    let use_parallel_link = n_workers > 1
        && startup.is_none()
        && outline.is_empty()
        && n_defs >= 32
        && a64_text_order.len() == n_defs;
    let fill_a64_nops = |buf: &mut [u8]| {
        debug_assert_eq!(buf.len() & 3, 0);
        let nop = 0xd503_201fu32.to_le_bytes();
        for chunk in buf.as_chunks_mut::<4>().0 {
            *chunk = nop;
        }
    };
    let mut defs_start_off = text.len();
    if use_parallel_link {
        let mut planned_text_len = text.len();
        for (pos, &di) in a64_text_order.iter().enumerate() {
            let align = if !opts.optimize_for_size && module.is_squid_cold(di) {
                4
            } else {
                fn_align
            };
            let off = align_up(planned_text_len, align);
            if pos == 0 {
                defs_start_off = off;
            }
            func_offs[n_imports + di] = off;
            planned_text_len = off.checked_add(fn_asms[di].code.len()).ok_or_else(|| {
                X64CompileError::AdmissionRejected("aarch64: .text exceeds cap".into())
            })?;
            if planned_text_len > MAX_TOTAL_CODE_BYTES {
                return Err(X64CompileError::AdmissionRejected(
                    "aarch64: .text exceeds cap".into(),
                ));
            }
        }
        text.resize(planned_text_len, 0u8);
        if defs_start_off > prefix_len {
            fill_a64_nops(&mut text[prefix_len..defs_start_off]);
        }
    } else {
        let mut thunks = outline::Thunks::new(groups.into_inner().unwrap());
        for (pos, &di) in a64_text_order.iter().enumerate() {
            thunks.before_fragment(&mut text, &mut helper_offs, fn_asms[di].pos());
            if !opts.optimize_for_size && module.is_squid_cold(di) {
                let next = align_up(text.len(), 4);
                while text.len() < next {
                    text.extend_from_slice(&0xd503_201fu32.to_le_bytes());
                }
            } else {
                pad_text(&mut text);
            }
            let off = text.len();
            if pos == 0 {
                defs_start_off = off;
            }
            thunks.bind_calls(&mut fn_asms[di], off, &mut helper_offs);
            func_offs[n_imports + di] = off;
            text.extend_from_slice(&fn_asms[di].code);
        }
        for &di in &a64_text_order {
            if let Some(cold) = startup_code.get_mut(di).and_then(|code| code.cold.as_mut()) {
                thunks.before_fragment(&mut text, &mut helper_offs, cold.asm.pos());
                pad_text(&mut text);
                let placement = &mut cold_placement[di];
                placement.text = text.len();
                thunks.bind_calls(&mut cold.asm, placement.text, &mut helper_offs);
                text.extend_from_slice(&cold.asm.code);
                let advance = placement.text - func_offs[n_imports + di];
                for sp in &mut fn_asms[di].safepoints[placement.first_safepoint..] {
                    sp.code_off = u32::try_from(advance + sp.code_off as usize).map_err(|_| {
                        X64CompileError::Failed("aarch64: cold safepoint offset overflow".into())
                    })?;
                }
            }
        }
        thunks
            .link(&mut text, &mut helper_offs)
            .map_err(X64CompileError::Failed)?;
        if text.len() > MAX_TOTAL_CODE_BYTES {
            return Err(X64CompileError::AdmissionRejected(
                "aarch64: .text exceeds cap".into(),
            ));
        }
    }

    // 6. Plan optional DWARF `.eh_frame` & final ELF layout (`rodata_vaddr`, `eh_frame_vaddr`, `text_vaddr`).
    let debug_fn_inputs: Vec<DebugFnInput<'_>> = if opts.debug_info {
        let mut inputs = Vec::with_capacity(n_defs);
        for (di, a) in fn_asms.iter().enumerate() {
            let wasm_body_off = fn_wasm_body_offs.get(di).copied().unwrap_or(1);
            inputs.push(DebugFnInput {
                wasm_func_idx: (n_imports + di) as u32,
                wasm_body_off,
                text_off: func_offs[n_imports + di] as u64,
                code_len: a.code.len() as u32,
                info: a.debug_info.as_ref(),
            });
            if let Some(cold) = startup_code.get(di).and_then(|c| c.cold.as_ref())
                && !cold.asm.code.is_empty()
            {
                inputs.push(DebugFnInput {
                    wasm_func_idx: (n_imports + di) as u32,
                    wasm_body_off,
                    text_off: cold_placement[di].text as u64,
                    code_len: cold.asm.code.len() as u32,
                    info: cold.asm.debug_info.as_ref(),
                });
            }
        }
        inputs
    } else {
        Vec::new()
    };
    let planned_eh = if opts.debug_info {
        struct OwnedEhEntry {
            wasm_func_idx: u32,
            wasm_body_off: u32,
            text_off: u64,
            code_len: u32,
            info: Option<crate::x64::dwarf::FnDebugInfo>,
        }
        let mut owned: Vec<OwnedEhEntry> = Vec::with_capacity(debug_fn_inputs.len() * 2);
        for (di, a) in fn_asms.iter().enumerate() {
            let wasm_func_idx = (n_imports + di) as u32;
            let wasm_body_off = fn_wasm_body_offs.get(di).copied().unwrap_or(1);
            let fn_text_off = func_offs[n_imports + di] as u64;
            let entry_ranges = startup_code
                .get(di)
                .and_then(|c| c.cold.as_ref())
                .map(|cold| cold.entry_eh_ranges.as_slice())
                .unwrap_or(&[]);
            if !entry_ranges.is_empty() {
                for r in entry_ranges {
                    if r.end_off > r.start_off {
                        owned.push(OwnedEhEntry {
                            wasm_func_idx,
                            wasm_body_off,
                            text_off: fn_text_off + u64::from(r.start_off),
                            code_len: r.end_off - r.start_off,
                            info: r.info.clone(),
                        });
                    }
                }
            } else {
                // Separate any trailing pre-frame stack-limit trap stub (`DefCfa(r31, 0)` at the
                // tail of `a.code`) into its own FDE with pure CIE entry rules (`CFA = sp + 0`,
                // no saved `x29`/`x30` slot rules). This keeps `a64-inc` cached `FnDebugInfo`
                // deterministic and byte-identical between cold and warm builds.
                let code_len = a.code.len() as u32;
                let tail_stub =
                    a.debug_info
                        .as_ref()
                        .and_then(|di| match di.unwind_actions.last().copied() {
                            Some(crate::x64::dwarf::UnwindAction::DefCfa {
                                code_off,
                                dwarf_reg: 31,
                                cfa_offset: 0,
                            }) if code_off > 0 && code_off < code_len => Some(code_off),
                            _ => None,
                        });
                if let Some(stub_off) = tail_stub {
                    let mut framed = a.debug_info.clone().unwrap();
                    framed.unwind_actions.pop();
                    owned.push(OwnedEhEntry {
                        wasm_func_idx,
                        wasm_body_off,
                        text_off: fn_text_off,
                        code_len: stub_off,
                        info: Some(framed),
                    });
                    owned.push(OwnedEhEntry {
                        wasm_func_idx,
                        wasm_body_off,
                        text_off: fn_text_off + u64::from(stub_off),
                        code_len: code_len - stub_off,
                        info: None,
                    });
                } else {
                    owned.push(OwnedEhEntry {
                        wasm_func_idx,
                        wasm_body_off,
                        text_off: fn_text_off,
                        code_len,
                        info: a.debug_info.clone(),
                    });
                }
            }
            if let Some(cold) = startup_code.get(di).and_then(|c| c.cold.as_ref())
                && !cold.asm.code.is_empty()
            {
                let cold_text_off = cold_placement[di].text as u64;
                if !cold.eh_ranges.is_empty() {
                    for r in &cold.eh_ranges {
                        if r.end_off > r.start_off {
                            owned.push(OwnedEhEntry {
                                wasm_func_idx,
                                wasm_body_off,
                                text_off: cold_text_off + u64::from(r.start_off),
                                code_len: r.end_off - r.start_off,
                                info: r.info.clone(),
                            });
                        }
                    }
                } else {
                    owned.push(OwnedEhEntry {
                        wasm_func_idx,
                        wasm_body_off,
                        text_off: cold_text_off,
                        code_len: cold.asm.code.len() as u32,
                        info: cold.asm.debug_info.clone(),
                    });
                }
            }
        }
        let eh_inputs: Vec<DebugFnInput<'_>> = owned
            .iter()
            .map(|e| DebugFnInput {
                wasm_func_idx: e.wasm_func_idx,
                wasm_body_off: e.wasm_body_off,
                text_off: e.text_off,
                code_len: e.code_len,
                info: e.info.as_ref(),
            })
            .collect();
        Some(plan_eh_frame(DwarfArch::AArch64, &eh_inputs).map_err(X64CompileError::Failed)?)
    } else {
        None
    };
    let planned_eh_len = planned_eh.as_ref().map_or(0, |p| p.len());

    enum PlannedElf {
        So(A64ElfSoLayout),
        Exec(A64ElfExecLayout),
    }
    let planned = match opts.target {
        X64Target::Cdylib => PlannedElf::So(
            A64ElfSoLayout::plan_with_eh_frame(&EXPORT_NAMES, rodata.len(), planned_eh_len)
                .map_err(X64CompileError::Failed)?,
        ),
        X64Target::StoreCdylib => PlannedElf::So(
            A64ElfSoLayout::plan_with_eh_frame(
                &x64_store_rt::STORE_EXPORT_NAMES,
                rodata.len(),
                planned_eh_len,
            )
            .map_err(X64CompileError::Failed)?,
        ),
        X64Target::StandaloneExec => PlannedElf::Exec(
            A64ElfExecLayout::plan_with_eh_frame(rodata.len(), planned_eh_len)
                .map_err(X64CompileError::Failed)?,
        ),
    };
    let (rodata_vaddr, eh_frame_vaddr, text_vaddr, text_off) = match &planned {
        PlannedElf::So(p) => (
            p.rodata_vaddr as u64,
            p.eh_frame_vaddr as u64,
            p.text_vaddr as u64,
            p.text_off,
        ),
        PlannedElf::Exec(p) => (
            p.rodata_vaddr as u64,
            p.eh_frame_vaddr as u64,
            p.text_vaddr as u64,
            p.text_off,
        ),
    };
    let finalized_debug: Option<(Vec<u8>, Vec<u8>)> = if let Some(peh) = planned_eh {
        let eh = peh
            .finalize(eh_frame_vaddr, text_vaddr)
            .map_err(X64CompileError::Failed)?;
        let dl = build_debug_line(DwarfArch::AArch64, text_vaddr, &debug_fn_inputs)
            .map_err(X64CompileError::Failed)?;
        Some((eh, dl))
    } else {
        None
    };
    drop(debug_fn_inputs);

    // 7. Patch jump tables, safepoint table, call_indirect tables, and StoreCdylib rel32 tables in `.rodata`.
    for (di, a) in fn_asms.iter_mut().enumerate() {
        if !a.jump_tables.is_empty() {
            let fn_va = text_vaddr + func_offs[n_imports + di] as u64;
            let lro_va = rodata_vaddr + u64::from(fn_lro[di]);
            a.patch_jump_tables(fn_va, lro_va)
                .map_err(X64CompileError::Failed)?;
            let start = fn_lro[di] as usize;
            rodata[start..start + a.local_rodata.len()].copy_from_slice(&a.local_rodata);
        }
    }
    for (di, code) in startup_code.iter().enumerate() {
        if let Some(cold) = &code.cold {
            let placement = &cold_placement[di];
            for (table, targets) in &cold.jump_tables {
                let table_off =
                    fragment_offset(*table, fn_lro[di] as usize, placement.rodata as usize);
                let table_va = rodata_vaddr as i64 + table_off as i64;
                for (i, &target) in targets.iter().enumerate() {
                    let target_off =
                        fragment_offset(target, func_offs[n_imports + di], placement.text);
                    let displacement = text_vaddr as i64 + target_off as i64 - table_va;
                    let rel = i32::try_from(displacement).map_err(|_| {
                        X64CompileError::Failed(
                            "aarch64: jump table target exceeds i32 range".into(),
                        )
                    })?;
                    let at = table_off + i * 4;
                    rodata[at..at + 4].copy_from_slice(&rel.to_le_bytes());
                }
            }
        }
    }
    if let Some(sp_off) = gc_safepoint_ro_off {
        store_rt::emit_a64_safepoint_table_rodata(
            &mut rodata,
            sp_off as usize,
            &fn_asms,
            &func_offs,
            n_imports,
            defs_start_off,
        )
        .map_err(X64CompileError::Failed)?;
    }
    for (roff, slots) in &ci_patch_info {
        if slots.is_empty() {
            continue;
        }
        let base_va = rodata_vaddr + u64::from(*roff);
        for (i, opt_f) in slots.iter().enumerate() {
            if let Some(fidx) = *opt_f {
                let target_va = text_vaddr + func_offs[fidx as usize] as u64;
                let rel = i32::try_from((target_va as i64) - (base_va as i64)).map_err(|_| {
                    X64CompileError::Failed("aarch64: ci_table offset overflow".into())
                })?;
                let pos = (*roff as usize) + i * 4;
                rodata[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
            }
        }
    }
    if !layout.is_store && (module.uses_dyn_ci || module.uses_call_ref) {
        let base_va = rodata_vaddr + u64::from(layout.func_addr_ro_off);
        for (fi, &target_off) in func_offs.iter().enumerate() {
            let target_va = text_vaddr + target_off as u64;
            let rel = i32::try_from((target_va as i64) - (base_va as i64)).map_err(|_| {
                X64CompileError::Failed("aarch64: func_addr offset overflow".into())
            })?;
            let pos = (layout.func_addr_ro_off as usize) + fi * 4;
            rodata[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }
    if let Some(ref sro) = store_ro_info {
        let mut patch_rel32_table = |ro_off: u32,
                                     text_offs: &[usize]|
         -> Result<(), X64CompileError> {
            let base_va = rodata_vaddr + u64::from(ro_off);
            for (i, &t_off) in text_offs.iter().enumerate() {
                let target_va = text_vaddr + t_off as u64;
                let disp = i32::try_from((target_va as i64) - (base_va as i64)).map_err(|_| {
                    X64CompileError::Failed("aarch64: store rel32 table overflow".into())
                })?;
                let pos = (ro_off as usize) + i * 4;
                rodata[pos..pos + 4].copy_from_slice(&disp.to_le_bytes());
            }
            Ok(())
        };
        patch_rel32_table(sro.def_fn_rel_ro_off, &func_offs[n_imports..])?;
        patch_rel32_table(sro.host_tramp_rel_ro_off, &store_host_tramp_offs)?;
        patch_rel32_table(sro.export_tramp_rel_ro_off, &store_export_tramp_offs)?;
    }

    // 8. Patch all link-time AArch64 relocations (`bl`, `b`, `adrp+add`).
    let guest_code_start_va = text_vaddr + defs_start_off as u64;
    let guest_code_end_va = text_vaddr + text.len() as u64;
    let guard_state_va = match &planned {
        PlannedElf::So(p) if layout.use_guard_pages => Some(
            p.guard_state_vaddr_for(text.len())
                .map_err(X64CompileError::Failed)? as u64,
        ),
        _ => None,
    };
    let gc_safepoint_va = gc_safepoint_ro_off.map(|off| rodata_vaddr + u64::from(off));
    let resolve_reloc = |target: A64RelocTarget, local_ro_off: u32| -> Result<u64, String> {
        match target {
            A64RelocTarget::Func(f) => {
                let off = *func_offs
                    .get(f as usize)
                    .ok_or_else(|| format!("aarch64: bad Func({f}) reloc"))?;
                Ok(text_vaddr + off as u64)
            }
            A64RelocTarget::Helper(h) => {
                let off = helper_offs
                    .get(h as usize)
                    .copied()
                    .flatten()
                    .ok_or_else(|| format!("aarch64: bad Helper({h}) reloc"))?;
                Ok(text_vaddr + off as u64)
            }
            A64RelocTarget::Rodata(off) => Ok(rodata_vaddr + u64::from(off)),
            A64RelocTarget::LocalRodata(off) => {
                Ok(rodata_vaddr + u64::from(local_ro_off) + u64::from(off))
            }
            A64RelocTarget::GuestCodeStart => Ok(guest_code_start_va),
            A64RelocTarget::GuestCodeEnd => Ok(guest_code_end_va),
            A64RelocTarget::GuardState => guard_state_va
                .ok_or_else(|| "aarch64: GuardState reloc without guard-pages ET_DYN".into()),
            A64RelocTarget::GcSafepointHeader => gc_safepoint_va.ok_or_else(|| {
                "aarch64: GcSafepointHeader reloc without GC safepoint table".into()
            }),
        }
    };

    for (i, (_, a)) in export_asms.iter().enumerate() {
        let lro = export_lro[i];
        patch_a64_relocs(&mut text, text_vaddr, export_offs[i], &a.relocs, |t| {
            resolve_reloc(t, lro)
        })
        .map_err(X64CompileError::Failed)?;
    }
    if let (Some(a), Some(off)) = (&standalone_asm, standalone_off) {
        patch_a64_relocs(&mut text, text_vaddr, off, &a.relocs, |t| {
            resolve_reloc(t, standalone_lro)
        })
        .map_err(X64CompileError::Failed)?;
    }
    for (i, (hid, a)) in helper_asms.iter().enumerate() {
        let lro = helper_lro[i];
        let off = helper_offs[*hid as usize].unwrap();
        patch_a64_relocs(&mut text, text_vaddr, off, &a.relocs, |t| {
            resolve_reloc(t, lro)
        })
        .map_err(X64CompileError::Failed)?;
    }
    for (k, a) in import_asms.iter().enumerate() {
        let lro = import_lro[k];
        patch_a64_relocs(&mut text, text_vaddr, func_offs[k], &a.relocs, |t| {
            resolve_reloc(t, lro)
        })
        .map_err(X64CompileError::Failed)?;
    }
    for (k, a) in store_host_tramp_asms.iter().enumerate() {
        let lro = store_host_lro[k];
        patch_a64_relocs(
            &mut text,
            text_vaddr,
            store_host_tramp_offs[k],
            &a.relocs,
            |t| resolve_reloc(t, lro),
        )
        .map_err(X64CompileError::Failed)?;
    }
    for (k, a) in store_export_tramp_asms.iter().enumerate() {
        let lro = store_export_lro[k];
        patch_a64_relocs(
            &mut text,
            text_vaddr,
            store_export_tramp_offs[k],
            &a.relocs,
            |t| resolve_reloc(t, lro),
        )
        .map_err(X64CompileError::Failed)?;
    }
    if use_parallel_link {
        let planned_text_len = text.len();
        let defs_slice = &mut text[defs_start_off..];
        let fn_asms_ref = fn_asms.as_slice();
        let fn_lro_ref = fn_lro.as_slice();
        let func_offs_ref = func_offs.as_slice();
        let text_order_ref = a64_text_order.as_slice();
        let resolve_ref = &resolve_reloc;
        let budget_ref = &budget;
        let write_and_patch_range = |start_pos: usize,
                                     end_pos: usize,
                                     chunk_base_off: usize,
                                     chunk: &mut [u8]|
         -> Result<(), String> {
            for pos in start_pos..end_pos {
                if (pos & 1023) == 1023 {
                    budget_ref.check_deadline()?;
                }
                let di = text_order_ref[pos];
                let asm = &fn_asms_ref[di];
                let fn_off = func_offs_ref[n_imports + di];
                let local_off = fn_off - chunk_base_off;
                let code_end = local_off + asm.code.len();
                chunk[local_off..code_end].copy_from_slice(&asm.code);
                let next_off = if pos + 1 < end_pos {
                    let next_di = text_order_ref[pos + 1];
                    func_offs_ref[n_imports + next_di] - chunk_base_off
                } else {
                    chunk.len()
                };
                if next_off > code_end {
                    fill_a64_nops(&mut chunk[code_end..next_off]);
                }
                let lro = fn_lro_ref[di];
                patch_a64_relocs_in_slice(
                    chunk,
                    chunk_base_off,
                    text_vaddr,
                    fn_off,
                    &asm.relocs,
                    |t| resolve_ref(t, lro),
                )?;
            }
            Ok(())
        };

        let link_workers = n_workers.min(8).min(n_defs);
        let total_def_bytes = defs_slice.len();
        let target_bytes = total_def_bytes.div_ceil(link_workers).max(1);
        let mut ranges: [(usize, usize); 8] = [(0, 0); 8];
        let mut n_ranges = 0usize;
        let mut cur_pos = 0usize;
        let mut cur_byte = defs_start_off;
        while cur_pos < n_defs {
            let start_pos = cur_pos;
            if n_ranges + 1 == link_workers {
                cur_pos = n_defs;
            } else {
                let goal = cur_byte + target_bytes;
                while cur_pos < n_defs && func_offs_ref[n_imports + text_order_ref[cur_pos]] < goal
                {
                    cur_pos += 1;
                }
                if cur_pos == start_pos {
                    cur_pos += 1;
                }
            }
            ranges[n_ranges] = (start_pos, cur_pos);
            n_ranges += 1;
            if cur_pos < n_defs {
                cur_byte = func_offs_ref[n_imports + text_order_ref[cur_pos]];
            }
        }

        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        let failed = AtomicBool::new(false);
        let mut unspawned: [Option<(usize, usize)>; 8] = [None; 8];
        let mut n_unspawned = 0usize;
        std::thread::scope(|s| {
            let mut rem = &mut *defs_slice;
            let mut cur_base = defs_start_off;
            for &(start_pos, end_pos) in &ranges[..n_ranges] {
                let next_base = if end_pos < n_defs {
                    func_offs_ref[n_imports + text_order_ref[end_pos]]
                } else {
                    planned_text_len
                };
                let chunk_len = next_base - cur_base;
                let (chunk, rest) = rem.split_at_mut(chunk_len);
                let base_off = cur_base;
                rem = rest;
                cur_base = next_base;
                let first_err_ref = &first_err;
                let failed_ref = &failed;
                let mut task = move || {
                    if failed_ref.load(Ordering::Acquire) {
                        return;
                    }
                    if let Err(e) = write_and_patch_range(start_pos, end_pos, base_off, chunk) {
                        failed_ref.store(true, Ordering::Release);
                        let mut g = first_err_ref.lock().unwrap_or_else(|x| x.into_inner());
                        if g.as_ref().is_none_or(|(prev, _)| start_pos < *prev) {
                            *g = Some((start_pos, e));
                        }
                    }
                };
                if end_pos == n_defs {
                    task();
                } else if std::thread::Builder::new().spawn_scoped(s, task).is_err() {
                    unspawned[n_unspawned] = Some((start_pos, end_pos));
                    n_unspawned += 1;
                }
            }
        });
        for &(start_pos, end_pos) in unspawned[..n_unspawned].iter().flatten() {
            if failed.load(Ordering::Acquire) {
                break;
            }
            let base_off = func_offs_ref[n_imports + text_order_ref[start_pos]];
            let end_off = if end_pos < n_defs {
                func_offs_ref[n_imports + text_order_ref[end_pos]]
            } else {
                planned_text_len
            };
            if let Err(e) = write_and_patch_range(
                start_pos,
                end_pos,
                base_off,
                &mut defs_slice[base_off - defs_start_off..end_off - defs_start_off],
            ) {
                failed.store(true, Ordering::Release);
                let mut g = first_err.lock().unwrap_or_else(|x| x.into_inner());
                if g.as_ref().is_none_or(|(prev, _)| start_pos < *prev) {
                    *g = Some((start_pos, e));
                }
            }
        }
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|x| x.into_inner()) {
            return Err(X64CompileError::Failed(err));
        }
    } else {
        for (di, a) in fn_asms.iter().enumerate() {
            let lro = fn_lro[di];
            patch_a64_relocs(
                &mut text,
                text_vaddr,
                func_offs[n_imports + di],
                &a.relocs,
                |t| resolve_reloc(t, lro),
            )
            .map_err(X64CompileError::Failed)?;
        }
    }

    for (di, code) in startup_code.iter().enumerate() {
        if let Some(cold) = &code.cold {
            let placement = &cold_placement[di];
            let entry = func_offs[n_imports + di];
            for &(from, to) in &cold.branches {
                let from = fragment_offset(from, entry, placement.text);
                let to = fragment_offset(to, entry, placement.text);
                patch_fragment_branch(
                    &mut text[from..from + 12],
                    text_vaddr + from as u64,
                    text_vaddr + to as u64,
                );
            }
            patch_a64_relocs(
                &mut text,
                text_vaddr,
                placement.text,
                &cold.asm.relocs,
                |t| resolve_reloc(t, placement.rodata),
            )
            .map_err(X64CompileError::Failed)?;
        }
    }

    if let Some((_, map)) = startup {
        let meta = store_ro_info.as_ref().expect("Store startup layout");
        // `NativeStartupLayout` records ELF file offsets: `.rodata` sits in `PT_LOAD[0]`
        // (`p_offset == p_vaddr == 0`), while `.text` sits at compact file offset `text_off`.
        let metadata_start = rodata_vaddr as usize + meta.meta_ro_off as usize;
        map.store_metadata = metadata_start..metadata_start + meta.meta_len as usize;
        map.functions = fn_asms
            .iter()
            .zip(startup_code)
            .enumerate()
            .map(|(di, (asm, code))| {
                let entry = text_off + func_offs[n_imports + di];
                let placement = &cold_placement[di];
                let cold_start = text_off + placement.text;
                let local = rodata_vaddr as usize + fn_lro[di] as usize;
                let mut local_rodata =
                    (!asm.local_rodata.is_empty()).then_some(local..local + asm.local_rodata.len());
                let cold = code.cold.map(|cold| {
                    if !cold.asm.local_rodata.is_empty() {
                        let local = rodata_vaddr as usize + placement.rodata as usize;
                        let start = local_rodata.as_ref().map_or(local, |r| r.start);
                        local_rodata = Some(start..local + cold.asm.local_rodata.len());
                    }
                    cold_start..cold_start + cold.asm.code.len()
                });
                NativeStartupFunctionRange {
                    defined_ordinal: di as u32,
                    entry: entry..entry + asm.code.len(),
                    cold,
                    local_rodata,
                    blocks: code
                        .blocks
                        .into_iter()
                        .map(|(fragment, range)| {
                            let base = match fragment {
                                Fragment::Entry => entry,
                                Fragment::Cold => cold_start,
                            };
                            base + range.start..base + range.end
                        })
                        .collect(),
                }
            })
            .collect();
    }

    // 9. Emit final ELF64 image and persist incremental cache (`a64-inc` + `.vidx`) concurrently.
    let debug_sections = finalized_debug.as_ref().map(|(eh, dl)| DebugSections {
        eh_frame: eh.as_slice(),
        debug_line: dl.as_slice(),
    });
    let emit_elf = || -> Result<Vec<u8>, X64CompileError> {
        match planned {
            PlannedElf::So(p) => {
                let defs: Vec<ExportDef<'_>> = export_defs
                    .iter()
                    .map(|(n, o, s)| ExportDef {
                        name: n.as_str(),
                        text_off: *o,
                        size: *s,
                    })
                    .collect();
                p.emit_with_guard_pages_and_debug(
                    &rodata,
                    &text,
                    &defs,
                    layout.use_guard_pages,
                    debug_sections,
                )
                .map_err(X64CompileError::Failed)
            }
            PlannedElf::Exec(p) => p
                .emit_with_debug(
                    &rodata,
                    &text,
                    standalone_off.unwrap() as u64,
                    debug_sections,
                )
                .map_err(X64CompileError::Failed),
        }
    };

    let elf = if let Some((dir, cache_data_opt, vidx_opt)) = pending_cache_save {
        if n_workers > 1 && (cache_data_opt.is_some() || vidx_opt.is_some()) {
            let mut cache_fallback = false;
            let mut vidx_fallback = false;
            let elf_res = std::thread::scope(|s| {
                if let Some(ref cache_data) = cache_data_opt {
                    let dir_ref = &dir;
                    if std::thread::Builder::new()
                        .spawn_scoped(s, move || save_a64_inc_cache(dir_ref, cache_data))
                        .is_err()
                    {
                        cache_fallback = true;
                    }
                }
                if let Some(ref vidx) = vidx_opt {
                    let dir_ref = &dir;
                    if std::thread::Builder::new()
                        .spawn_scoped(s, move || save_a64_val_index(dir_ref, vidx))
                        .is_err()
                    {
                        vidx_fallback = true;
                    }
                }
                emit_elf()
            });
            if cache_fallback && let Some(ref cache_data) = cache_data_opt {
                save_a64_inc_cache(&dir, cache_data);
            }
            if vidx_fallback && let Some(ref vidx) = vidx_opt {
                save_a64_val_index(&dir, vidx);
            }
            elf_res?
        } else {
            let elf = emit_elf()?;
            if let Some(cache_data) = cache_data_opt {
                save_a64_inc_cache(&dir, &cache_data);
            }
            if let Some(vidx) = vidx_opt {
                save_a64_val_index(&dir, &vidx);
            }
            elf
        }
    } else {
        emit_elf()?
    };

    if let Some(sess) = session {
        sess.set_last_reused_funcs(inc_reused_funcs);
    }

    let _ = (
        x64_inc::try_vec_with_capacity::<u8>,
        x64_mod::MAX_FRAME_BYTES,
        inc_reused_funcs,
    );

    Ok(A64BuildOutput {
        elf,
        #[cfg(test)]
        rodata_vaddr,
        #[cfg(test)]
        text_vaddr,
        #[cfg(test)]
        rodata,
        #[cfg(test)]
        text,
        #[cfg(test)]
        export_vaddrs: export_defs
            .iter()
            .map(|(n, o, _)| (n.clone(), text_vaddr + *o))
            .collect(),
        #[cfg(test)]
        entry_vaddr: standalone_off.map(|o| text_vaddr + o as u64),
        #[cfg(test)]
        inc_reused_funcs,
    })
}
