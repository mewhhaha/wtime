//! Wasm admission, native compilation, and ELF image construction.

use crate::x64::layout::StoreContextRestore;
use crate::x64::lower::TargetIsa;
use crate::x64::module::X64Target;
use crate::x64::runtime::RuntimeTestHooks;
use crate::x64::{NativeOutlinePlan, NativeStartupLayout, NativeStartupPlan, inc_cache, module};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use wtime_validate::DecodedModule;

mod baseline;
mod incremental;
mod link;
mod ops;
mod pipeline;
mod prepare;
mod tier_cache;
mod tiering;
pub use link::TierPatch;
pub use tiering::{TierSlots, TieringPlan};

use pipeline::compile_wasm_to_x64_so_inner;
pub use prepare::RodataConsts;
#[cfg(test)]
pub(super) use prepare::build_shared_rodata;

/// Typed error distinguishing clean Stage 1 admission rejections (CLI exit code `4`) from
/// usage/I/O/timeout/invalid-Wasm/internal errors (CLI exit code `1`).
#[derive(Clone, Debug)]
pub enum X64CompileError {
    AdmissionRejected(String),
    Failed(String),
}

impl std::fmt::Display for X64CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            X64CompileError::AdmissionRejected(s) | X64CompileError::Failed(s) => f.write_str(s),
        }
    }
}

/// Opt-in cross-module pure leaf function body supplied by an embedding host/linker to inline
/// side-effect-free imported Wasm functions directly into x86-64 callers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossModuleInline {
    /// Imported function index in the caller module (`0..caller.imports.len()`).
    pub import_idx: u32,
    /// Validated Wasm module binary containing the pure leaf implementation.
    pub wasm_body_module_bytes: Vec<u8>,
    /// Function index inside `wasm_body_module_bytes` to inline (must be a defined function).
    pub export_func_idx: u32,
}

impl CrossModuleInline {
    /// Constructs a new cross-module pure leaf inline specification.
    pub fn new(import_idx: u32, wasm_body_module_bytes: Vec<u8>, export_func_idx: u32) -> Self {
        Self {
            import_idx,
            wasm_body_module_bytes,
            export_func_idx,
        }
    }
}

/// Compilation options for `compile_wasm_to_x64_so`.
#[derive(Clone, Debug)]
pub struct X64CompileOptions {
    pub target: X64Target,
    /// Selects x86-64 Store context restoration. Applies only to StoreCdylib.
    pub store_context_restore: StoreContextRestore,
    pub isa: TargetIsa,
    /// Worker count: `0` = auto (`available_parallelism().min(64)`), explicit clamped `1..=64`.
    pub jobs: usize,
    pub deadline: Option<Instant>,
    /// Opt-in `8 GiB + 64 KiB` `PROT_NONE` guard pages + chained `SIGSEGV` handler for
    /// `--cdylib` `memory32` modules (mutually exclusive with `spectre_mitigations`).
    pub guard_pages: bool,
    /// Emit speculation barriers and keep software bounds checks through lowering.
    pub spectre_mitigations: bool,
    /// Enable SSA IR optimizations (`false` exercises `lower_wasm_to_ir_unopt` for differential tests).
    pub opt: bool,
    /// Favor smaller machine code when SSA optimization is enabled.
    pub optimize_for_size: bool,
    /// Run `verify_ir` and `verify_alloc` for every function compiled through SSA.
    pub verify: bool,
    /// Optional private cache directory enabling content-addressed per-function incremental reuse.
    pub inc_cache_dir: Option<PathBuf>,
    /// Cryptographic salt (e.g. compiler binary SHA-256) bound into incremental cache keys.
    pub cache_key_salt: Option<[u8; 32]>,
    /// Optional `--pgo-gen` profile output path (mutually exclusive with `pgo_use`/`pgo_profile`).
    pub pgo_gen_path: Option<PathBuf>,
    /// Optional verified `WTPGO1`/`WTPGO2` profile (`--pgo-use`) driving devirt, inlining, and `.text` layout.
    pub pgo_use: Option<crate::pgo::PgoProfile>,
    /// Optional shared verified `WTPGO1`/`WTPGO2` profile (mutually exclusive with `pgo_use`/`pgo_gen_path`).
    pub pgo_profile: Option<Arc<crate::pgo::PgoProfile>>,
    /// Initial GC semi-space heap size in bytes (rounded up to 4 KiB; defaults to 4 MiB).
    pub gc_initial_heap_bytes: u64,
    /// Maximum GC semi-space heap size in bytes before trapping `TRAP_ALLOC_FAILED` (defaults to 256 MiB).
    pub gc_max_heap_bytes: u64,
    /// Emit opt-in DWARF `.eh_frame` unwind tables and `.debug_line` PC-to-Wasm-offset mappings (default `false`).
    pub debug_info: bool,
    /// Opt-in native backedge fuel metering on `StoreCdylib` (default `false` — zero overhead when disabled).
    pub consume_fuel: bool,
    /// Opt-in cross-module pure leaf function bodies for imported functions (default empty).
    pub cross_module_inlines: Vec<CrossModuleInline>,
    /// Per-function IR lowering and regalloc compilation caps.
    pub fn_limits: module::X64FunctionLimits,
    pub hooks: RuntimeTestHooks,
}

impl Default for X64CompileOptions {
    fn default() -> Self {
        Self {
            target: X64Target::Cdylib,
            store_context_restore: StoreContextRestore::Inline,
            isa: TargetIsa {
                has_abm_bmi1: false,
                has_bmi2: false,
                has_avx2: false,
                has_avx512: false,
            },
            jobs: 0,
            deadline: None,
            guard_pages: false,
            spectre_mitigations: false,
            opt: true,
            optimize_for_size: false,
            verify: true,
            inc_cache_dir: None,
            cache_key_salt: None,
            pgo_gen_path: None,
            pgo_use: None,
            pgo_profile: None,
            gc_initial_heap_bytes: module::DEFAULT_GC_INIT_HEAP_BYTES,
            gc_max_heap_bytes: module::DEFAULT_GC_MAX_HEAP_BYTES,
            debug_info: false,
            consume_fuel: false,
            cross_module_inlines: Vec::new(),
            fn_limits: module::X64FunctionLimits::default(),
            hooks: RuntimeTestHooks::default(),
        }
    }
}

impl X64CompileOptions {
    /// Returns the active PGO profile supplied via `pgo_profile` or `pgo_use`.
    pub fn effective_pgo_profile(&self) -> Option<&crate::pgo::PgoProfile> {
        self.pgo_profile.as_deref().or(self.pgo_use.as_ref())
    }
}

/// Validates `--target-cpu` syntax independently of host OS/architecture.
pub fn parse_x64_target_cpu_syntax(target_cpu: &str) -> Result<Option<&'static str>, String> {
    match target_cpu {
        "native" => Ok(None),
        "x86-64-v2" | "generic" => Ok(Some("x64-v2")),
        "x86-64-v3" | "haswell" | "broadwell" | "skylake" | "alderlake" | "raptorlake" => {
            Ok(Some("x64-v3"))
        }
        "x86-64-v4" | "skylake-avx512" | "cascadelake" | "cooperlake" | "cannonlake"
        | "icelake-client" | "icelake-server" | "tigerlake" | "rocketlake" | "sapphirerapids"
        | "emeraldrapids" | "graniterapids" => Ok(Some("x64-v4")),
        other
            if other
                .strip_prefix("znver")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) =>
        {
            let ver = other["znver".len()..].parse::<u32>().unwrap_or(0);
            if ver >= 4 {
                Ok(Some("x64-v4"))
            } else {
                Ok(Some("x64-v3"))
            }
        }
        other => Err(format!(
            "unsupported --target-cpu {other:?} for --backend x64 (expected native, x86-64-v2, generic, x86-64-v3, x86-64-v4, znver<N>, or haswell+)"
        )),
    }
}

/// Resolves `--target-cpu` to the canonical internal ISA profile tag (`"x64-v2"`, `"x64-v3"`, or `"x64-v4"`)
/// and `TargetIsa`, enforcing Linux x86-64 LP64 host support after syntax validation.
pub fn resolve_x64_isa(target_cpu: &str) -> Result<(&'static str, TargetIsa), String> {
    let explicit = parse_x64_target_cpu_syntax(target_cpu)?;
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        let _ = explicit;
        Err("wtime-aot --backend x64 is only supported on Linux x86_64 LP64 hosts".into())
    }
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        let tag = match explicit {
            Some(t) => t,
            None => {
                if std::is_x86_feature_detected!("lzcnt")
                    && std::is_x86_feature_detected!("bmi1")
                    && std::is_x86_feature_detected!("bmi2")
                    && std::is_x86_feature_detected!("avx2")
                {
                    if std::is_x86_feature_detected!("avx512f")
                        && std::is_x86_feature_detected!("avx512dq")
                        && std::is_x86_feature_detected!("avx512bw")
                        && std::is_x86_feature_detected!("avx512vl")
                    {
                        "x64-v4"
                    } else {
                        "x64-v3"
                    }
                } else {
                    "x64-v2"
                }
            }
        };
        let is_v3_plus = tag == "x64-v3" || tag == "x64-v4";
        Ok((
            tag,
            TargetIsa {
                has_abm_bmi1: is_v3_plus,
                has_bmi2: is_v3_plus,
                has_avx2: is_v3_plus,
                has_avx512: tag == "x64-v4",
            },
        ))
    }
}

pub fn resolve_jobs(jobs: usize) -> usize {
    if jobs == 0 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 64)
    } else {
        jobs.clamp(1, 64)
    }
}

/// Completion handle for a best-effort background incremental cache write started before linking.
pub(crate) type PendingIncCacheSave = std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>;

/// Best-effort bounded wait for a background incremental cache write.
pub(crate) fn wait_pending_inc_cache_save(done: PendingIncCacheSave, deadline: Option<Instant>) {
    let (lk, cv) = &*done;
    let guard = lk.lock().unwrap_or_else(|g| g.into_inner());
    if !*guard {
        match deadline {
            None => {
                drop(cv.wait_while(guard, |d| !*d));
            }
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                let wait = rem
                    .saturating_sub(std::time::Duration::from_millis(150))
                    .min(std::time::Duration::from_millis(250));
                if !wait.is_zero() {
                    drop(cv.wait_timeout_while(guard, wait, |d| !*d));
                }
            }
        }
    }
}

/// Maximum resident snapshots retained per cache table in [`WtimeAotSession`].
const MAX_SESSION_SNAPSHOTS: usize = 16;

#[derive(Default)]
struct SessionState {
    /// Warm `.vidx` validation/admission snapshots keyed by `shell_hash` (MRU at back).
    vidx_entries: Vec<([u8; 32], Arc<inc_cache::X64ValIndexData>)>,
    /// Warm compacted CSR `IncCacheData` snapshots keyed by `abi_hash` (MRU at back).
    inc_entries: Vec<([u8; 32], Arc<inc_cache::IncCacheData>)>,
}

/// Thread-safe resident in-memory incremental AOT compilation session (`#![forbid(unsafe_code)]`).
///
/// Holds warm CSR `IncCacheData` and `.vidx` snapshots in RAM keyed by cache hash so embedding
/// hosts can perform 1-function incremental x86-64 rebuilds completely in memory with zero disk
/// `.bin`/`.vidx` reload I/O and 100% byte-identical ELF parity against fresh cold builds.
pub struct WtimeAotSession {
    state: RwLock<SessionState>,
    a64: crate::aarch64::A64AotSession,
    last_reused_funcs: AtomicUsize,
}

impl Default for WtimeAotSession {
    fn default() -> Self {
        Self::new()
    }
}

impl WtimeAotSession {
    /// Creates an empty resident compilation session.
    pub fn new() -> Self {
        Self {
            state: RwLock::new(SessionState::default()),
            a64: crate::aarch64::A64AotSession::new(),
            last_reused_funcs: AtomicUsize::new(0),
        }
    }

    /// Compiles Wasm module bytes into a self-contained Linux x86-64 ELF64 `.so` image,
    /// reusing warm in-memory `.vidx` and CSR function snapshots whenever available and updating
    /// the session cache on completion.
    pub fn compile_x64(
        &self,
        wasm: &[u8],
        opts: &X64CompileOptions,
    ) -> Result<Vec<u8>, X64CompileError> {
        let (img, pending) = compile_with_pending_layout(
            wasm,
            opts,
            &[],
            &NativeOutlinePlan::default(),
            None,
            None,
            Mode::Optimizing(Some(self)),
        )?;
        if let Some(done) = pending {
            wait_pending_inc_cache_save(done, opts.deadline);
        }
        Ok(img)
    }

    /// Compiles Wasm module bytes into a self-contained Linux AArch64 ELF64 image
    /// (`Cdylib`, `StoreCdylib`, or `StandaloneExec`), reusing warm in-memory `.vidx` and
    /// `a64-inc` function snapshots whenever available and updating the session cache on
    /// completion.
    pub fn compile_aarch64(
        &self,
        wasm: &[u8],
        opts: &crate::aarch64::A64CompileOptions,
    ) -> Result<Vec<u8>, X64CompileError> {
        let img = self.a64.compile_aarch64(wasm, opts)?;
        self.last_reused_funcs
            .store(self.a64.last_reused_funcs(), Ordering::Release);
        Ok(img)
    }

    /// Returns the number of defined functions reused from the resident cache on the most recent
    /// `compile_x64` or `compile_aarch64` call.
    pub fn last_reused_funcs(&self) -> usize {
        self.last_reused_funcs.load(Ordering::Acquire)
    }

    /// Evicts all resident snapshots held by this session.
    pub fn clear(&self) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        st.vidx_entries.clear();
        st.inc_entries.clear();
        self.a64.clear();
        self.last_reused_funcs.store(0, Ordering::Release);
    }

    pub(super) fn get_vidx(
        &self,
        shell_hash: &[u8; 32],
    ) -> Option<Arc<inc_cache::X64ValIndexData>> {
        let st = self.state.read().unwrap_or_else(|g| g.into_inner());
        st.vidx_entries
            .iter()
            .rev()
            .find(|(k, _)| k == shell_hash)
            .map(|(_, v)| Arc::clone(v))
    }

    pub(super) fn put_vidx(&self, shell_hash: [u8; 32], vidx: Arc<inc_cache::X64ValIndexData>) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        if let Some(pos) = st.vidx_entries.iter().position(|(k, _)| *k == shell_hash) {
            st.vidx_entries.remove(pos);
        } else if st.vidx_entries.len() >= MAX_SESSION_SNAPSHOTS {
            st.vidx_entries.remove(0);
        }
        st.vidx_entries.push((shell_hash, vidx));
    }

    pub(super) fn get_inc(&self, abi_hash: &[u8; 32]) -> Option<Arc<inc_cache::IncCacheData>> {
        let st = self.state.read().unwrap_or_else(|g| g.into_inner());
        st.inc_entries
            .iter()
            .rev()
            .find(|(k, _)| k == abi_hash)
            .map(|(_, v)| Arc::clone(v))
    }

    pub(super) fn put_inc(&self, abi_hash: [u8; 32], data: Arc<inc_cache::IncCacheData>) {
        let mut st = self.state.write().unwrap_or_else(|g| g.into_inner());
        if let Some(pos) = st.inc_entries.iter().position(|(k, _)| *k == abi_hash) {
            st.inc_entries.remove(pos);
        } else if st.inc_entries.len() >= MAX_SESSION_SNAPSHOTS {
            st.inc_entries.remove(0);
        }
        st.inc_entries.push((abi_hash, data));
    }

    pub(super) fn set_last_reused_funcs(&self, reused: usize) {
        self.last_reused_funcs.store(reused, Ordering::Release);
    }
}

/// Compiles Wasm module bytes directly into a self-contained Linux x86-64 ELF64 `.so` image.
///
/// Catches unexpected internal panics at the compiler boundary and converts them into
/// `X64CompileError::Failed` so callers always observe a typed error instead of process abort.
pub fn compile_wasm_to_x64_so(
    wasm: &[u8],
    opts: &X64CompileOptions,
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_x64_so_with_layout(wasm, opts, &[])
}

/// Places the listed zero-based defined function ordinals first in both .text and
/// function-local .rodata. Unlisted functions retain normal order. Only linker
/// placement changes; the profile is independent of PGO optimization decisions.
pub fn compile_wasm_to_x64_so_with_layout(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_x64_so_with_layout_and_outline(
        wasm,
        opts,
        defined_order,
        &NativeOutlinePlan::default(),
    )
}

/// Compile the checked cold-site plan into an x86-64 Store image. Incremental
/// object reuse is disabled for this compilation because cached functions do
/// not retain typed assembler records or module-wide outline groups.
pub fn compile_wasm_to_x64_so_with_layout_and_outline(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
) -> Result<Vec<u8>, X64CompileError> {
    compile_native_store_layout(wasm, opts, defined_order, outline, None)
}

/// Emit a native Store image and exact ELF file ranges for startup profiling.
/// Optional block hints change placement only. Always captures post-link ranges.
pub fn compile_wasm_to_x64_so_with_startup_layout(
    wasm: &[u8],
    opts: &X64CompileOptions,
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
    let mut map = NativeStartupLayout::default();
    let bytes = compile_native_store_layout(
        wasm,
        opts,
        defined_order,
        outline,
        Some((startup, &mut map)),
    )?;
    Ok((bytes, map))
}

type StartupBuild<'a> = (Option<&'a NativeStartupPlan>, &'a mut NativeStartupLayout);

fn compile_native_store_layout(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<StartupBuild<'_>>,
) -> Result<Vec<u8>, X64CompileError> {
    if !outline.is_empty() && !matches!(opts.target, X64Target::StoreCdylib) {
        return Err(X64CompileError::Failed(
            "native outlines require a StoreCdylib target".into(),
        ));
    }
    let mut uncached;
    let opts = if (!outline.is_empty() || startup.is_some()) && opts.inc_cache_dir.is_some() {
        uncached = opts.clone();
        uncached.inc_cache_dir = None;
        uncached.cache_key_salt = None;
        &uncached
    } else {
        opts
    };
    let (img, pending) = compile_with_pending_layout(
        wasm,
        opts,
        defined_order,
        outline,
        startup,
        None,
        Mode::Optimizing(None),
    )?;
    if let Some(done) = pending {
        wait_pending_inc_cache_save(done, opts.deadline);
    }
    Ok(img)
}

/// Same as `compile_wasm_to_x64_so`, returning any in-flight incremental cache save handle so
/// `build_x64` can overlap final `.so` staging and SHA-256 hashing with incremental cache I/O,
/// and optionally accepting a pre-scanned Wasm shell + body-hash set so `.wasm` is hashed once.
pub(crate) fn compile_wasm_to_x64_so_with_pending_save(
    wasm: &[u8],
    opts: &X64CompileOptions,
    precomputed: Option<inc_cache::PrecomputedWasmScan>,
    baseline: bool,
) -> Result<(Vec<u8>, Option<PendingIncCacheSave>), X64CompileError> {
    compile_with_pending_layout(
        wasm,
        opts,
        &[],
        &NativeOutlinePlan::default(),
        None,
        precomputed,
        if baseline {
            Mode::Baseline
        } else {
            Mode::Optimizing(None)
        },
    )
}

enum Mode<'a> {
    Optimizing(Option<&'a WtimeAotSession>),
    Baseline,
    Tiering(&'a mut Option<TieringPlan>),
}

/// Compatibility entry point for short-lived modules. Store modules use
/// per-function compilation where supported. Other targets use regular SSA.
#[deprecated(
    note = "use compile_wasm_to_x64_baseline for Store or compile_wasm_to_x64_so otherwise"
)]
pub fn compile_wasm_to_x64_short_run(
    wasm: &[u8],
    opts: &X64CompileOptions,
) -> Result<Vec<u8>, X64CompileError> {
    if opts.target == X64Target::StoreCdylib {
        compile_wasm_to_x64_baseline(wasm, opts)
    } else {
        compile_wasm_to_x64_so(wasm, opts)
    }
}

/// Compiles eligible scalar and SIMD functions directly after a local lifetime scan.
/// Eligible Store modules use full validation and per-function SSA lowering,
/// including for memory64. They never enter the direct memory32 emitter.
/// Large standalone builds use projected validation to bound instruction storage.
/// A matching PGO profile selects hot functions for SSA optimization. Unsupported
/// bodies use SSA too. Modules needing GC, special instrumentation or custom IR
/// limits use the regular pipeline. This entry point skips incremental IR caching.
/// `verify` applies to functions compiled through SSA and register allocation.
pub fn compile_wasm_to_x64_baseline(
    wasm: &[u8],
    opts: &X64CompileOptions,
) -> Result<Vec<u8>, X64CompileError> {
    let (image, _) = compile_with_pending_layout(
        wasm,
        opts,
        &[],
        &NativeOutlinePlan::default(),
        None,
        None,
        Mode::Baseline,
    )?;
    Ok(image)
}

fn compile_with_pending_layout(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<StartupBuild<'_>>,
    precomputed: Option<inc_cache::PrecomputedWasmScan>,
    mode: Mode<'_>,
) -> Result<(Vec<u8>, Option<PendingIncCacheSave>), X64CompileError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        compile_wasm_to_x64_so_inner(
            wasm,
            opts,
            defined_order,
            outline,
            startup,
            precomputed,
            mode,
        )
    })) {
        Ok(res) => res,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unexpected compiler panic".to_string()
            };
            Err(X64CompileError::Failed(format!(
                "x64 internal compiler error: {msg}"
            )))
        }
    }
}

/// Fallibly maps `0..n` in parallel across up to `n_workers.min(16)` threads when `n >= 256`,
/// with inline fallback if `spawn_scoped` fails and early abort on any `None` (OOM).
fn parallel_try_map<T: Send, F: Fn(usize) -> Option<T> + Sync>(
    n: usize,
    n_workers: usize,
    f: F,
) -> Option<Vec<T>> {
    if n < 256 || n_workers <= 1 {
        let mut out = inc_cache::try_vec_with_capacity::<T>(n)?;
        for i in 0..n {
            out.push(f(i)?);
        }
        return Some(out);
    }
    let mut slots = inc_cache::try_vec_with_capacity::<Option<T>>(n)?;
    for _ in 0..n {
        slots.push(None);
    }
    let workers = n_workers.min(16).min(n);
    let per_worker = n.div_ceil(workers);
    let failed = AtomicBool::new(false);
    let f_ref = &f;
    let run_range = |start_idx: usize, chunk: &mut [Option<T>]| {
        for (j, slot) in chunk.iter_mut().enumerate() {
            if failed.load(Ordering::Acquire) {
                return;
            }
            match f_ref(start_idx + j) {
                Some(v) => *slot = Some(v),
                None => {
                    failed.store(true, Ordering::Release);
                    return;
                }
            }
        }
    };
    let mut unspawned: [Option<(usize, usize)>; 16] = [None; 16];
    let mut n_unspawned = 0usize;
    std::thread::scope(|s| {
        let mut rem = slots.as_mut_slice();
        let mut idx = 0usize;
        while !rem.is_empty() {
            let take = per_worker.min(rem.len());
            let (chunk, rest) = rem.split_at_mut(take);
            let start_idx = idx;
            rem = rest;
            idx += take;
            if rem.is_empty() {
                run_range(start_idx, chunk);
            } else if std::thread::Builder::new()
                .spawn_scoped(s, move || run_range(start_idx, chunk))
                .is_err()
            {
                unspawned[n_unspawned] = Some((start_idx, take));
                n_unspawned += 1;
            }
        }
    });
    for &(start_idx, take) in unspawned[..n_unspawned].iter().flatten() {
        run_range(start_idx, &mut slots[start_idx..start_idx + take]);
    }
    if failed.load(Ordering::Acquire) {
        return None;
    }
    let mut out = inc_cache::try_vec_with_capacity::<T>(n)?;
    for slot in slots {
        out.push(slot?);
    }
    Some(out)
}

enum ValidatedBacking {
    Projected(wtime_validate::ProjectedModule),
    Full(wtime_validate::ValidatedModule),
    Incremental(wtime_validate::IncrementalModule),
}

impl ValidatedBacking {
    #[inline]
    fn decoded(&self) -> &DecodedModule {
        match self {
            ValidatedBacking::Full(v) => v.decoded(),
            ValidatedBacking::Projected(v) => v.projection(),
            ValidatedBacking::Incremental(v) => v.decoded(),
        }
    }

    fn ensure_body_validated(&mut self, bi: usize) -> Result<(), wtime_types::Error> {
        match self {
            ValidatedBacking::Full(_) => Ok(()),
            ValidatedBacking::Projected(..) => {
                unreachable!("incremental SSA requires complete bodies")
            }
            ValidatedBacking::Incremental(v) => v.ensure_body_validated(bi),
        }
    }
}

pub(super) fn hash_raw_spans_parallel(
    wasm: &[u8],
    spans: &[(usize, usize)],
    n_workers: usize,
) -> Option<Vec<[u8; 32]>> {
    let n_defs = spans.len();
    let mut body_hashes = inc_cache::try_vec_with_capacity::<[u8; 32]>(n_defs)?;
    body_hashes.resize(n_defs, [0u8; 32]);
    if n_defs == 0 {
        return Some(body_hashes);
    }
    let total_body_bytes: usize = spans.iter().map(|&(s, e)| e - s).sum();
    let workers = n_workers
        .min(16)
        .min(n_defs)
        .min((total_body_bytes / (128 << 10)).max(1));
    if workers <= 1 || n_defs < 64 || total_body_bytes < (256 << 10) {
        for (bi, &(s, e)) in spans.iter().enumerate() {
            body_hashes[bi] = crate::sha256::digest(&wasm[s..e]);
        }
        return Some(body_hashes);
    }
    // Dynamic work-stealing over contiguous slices directly into `body_hashes` (zero sorting,
    // zero intermediate result copying, balanced across giant and tiny function bodies).
    let n_tasks = (workers * 4).min(n_defs);
    let task_size = n_defs.div_ceil(n_tasks);
    let mut tasks: Vec<(usize, &mut [[u8; 32]])> = Vec::with_capacity(n_tasks);
    let mut rem = body_hashes.as_mut_slice();
    let mut bi = 0usize;
    while !rem.is_empty() {
        let take = task_size.min(rem.len());
        let (chunk, rest) = rem.split_at_mut(take);
        tasks.push((bi, chunk));
        rem = rest;
        bi += take;
    }
    let work_q = Mutex::new(tasks);
    std::thread::scope(|hs| {
        let q_ref = &work_q;
        let run = || loop {
            let item = q_ref.lock().unwrap_or_else(|g| g.into_inner()).pop();
            let Some((start_bi, dst)) = item else {
                break;
            };
            for (j, slot) in dst.iter_mut().enumerate() {
                let (s, e) = spans[start_bi + j];
                *slot = crate::sha256::digest(&wasm[s..e]);
            }
        };
        for _ in 1..workers {
            let _ = std::thread::Builder::new().spawn_scoped(hs, run);
        }
        run();
    });
    Some(body_hashes)
}
