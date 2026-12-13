//! `Config`, `Engine`, `EngineWeak`, feature reporting, and pooling/caching configuration.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use crate::error::{Error, PoolConcurrencyLimitError, Result};
use crate::types::{CanonTypeInfo, CanonicalTypeRegistry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Collector {
    Auto,
    DeferredReferenceCounting,
    Null,
    Copying,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OptLevel {
    /// Disable optimization.
    None,
    /// Default. Use per-function optimization for eligible uncached x64 Store
    /// modules and whole-module optimization for other configurations.
    Speed,
    /// Optimize for execution speed and code size.
    SpeedAndSize,
    /// Compatibility spelling for [`Self::Speed`].
    #[deprecated(note = "use OptLevel::Speed, the default")]
    ShortRun,
    /// Compatibility spelling for [`Self::Speed`].
    #[deprecated(note = "use OptLevel::Speed, the default")]
    FastCompile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegallocAlgorithm {
    Backtracking,
    SinglePass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Inlining {
    No,
    Yes,
    Intrinsics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enabled {
    No,
    Yes,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmBacktraceDetails {
    Disable,
    Enable,
    Environment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleVersionStrategy {
    WasmtimeVersion,
    Custom(String),
    None,
}

/// Trait matching `wasmtime::CacheStore` for optional incremental/artifact cache hooks.
pub trait CacheStore: Send + Sync + std::fmt::Debug {
    fn get(&self, key: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>>;
    fn insert(&self, key: &[u8], value: Vec<u8>) -> bool;
}

#[derive(Clone, Debug, Default)]
pub struct CacheConfig {
    directory: Option<std::path::PathBuf>,
}

impl CacheConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_directory(&mut self, path: impl AsRef<Path>) -> &mut Self {
        self.directory = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    pub fn with_files_total_size_soft_limit(&mut self, _bytes: u64) -> &mut Self {
        self
    }

    pub fn with_files_total_size_limit_percent_if_deleting(&mut self, _pct: u8) -> &mut Self {
        self
    }

    pub fn with_file_count_limit_percent_if_deleting(&mut self, _pct: u8) -> &mut Self {
        self
    }

    pub fn with_cleanup_interval(&mut self, _interval: std::time::Duration) -> &mut Self {
        self
    }

    pub fn from_file(_path: Option<&Path>) -> Result<Self> {
        Ok(Self::default())
    }
}

#[derive(Clone, Debug)]
pub struct Cache {
    config: CacheConfig,
    hits: Arc<AtomicUsize>,
    misses: Arc<AtomicUsize>,
}

impl Cache {
    pub fn new(config: CacheConfig) -> Result<Self> {
        Ok(Self {
            config,
            hits: Arc::new(AtomicUsize::new(0)),
            misses: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn from_file(path: Option<&Path>) -> Result<Self> {
        Self::new(CacheConfig::from_file(path)?)
    }

    pub fn config(&self) -> &CacheConfig {
        &self.config
    }

    pub fn cache_hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn cache_misses(&self) -> usize {
        self.misses.load(Ordering::Relaxed)
    }
}

/// Metrics handle returned by `Engine::pooling_allocator_metrics()`.
#[derive(Clone, Debug, Default)]
pub struct PoolingAllocatorMetrics {
    pub(crate) active_stores: usize,
    pub(crate) active_instances: usize,
    pub(crate) active_memories: usize,
    pub(crate) active_tables: usize,
    pub(crate) active_stacks: usize,
    pub(crate) warm_memory_slots: usize,
    pub(crate) warm_stack_slots: usize,
}

impl PoolingAllocatorMetrics {
    pub fn core_instances(&self) -> isize {
        self.active_instances as isize
    }

    pub fn stores(&self) -> isize {
        self.active_stores as isize
    }

    pub fn memories(&self) -> isize {
        self.active_memories as isize
    }

    pub fn tables(&self) -> isize {
        self.active_tables as isize
    }

    pub fn stacks(&self) -> isize {
        self.active_stacks as isize
    }

    pub fn warm_memory_slots(&self) -> usize {
        self.warm_memory_slots
    }

    pub fn warm_stack_slots(&self) -> usize {
        self.warm_stack_slots
    }
}

/// Cross-Store resource limits and warm virtual-memory reservation pooling configuration.
///
/// Pooled engines reuse scrubbed `4 GiB + 32 MiB` anonymous linear-memory reservations and
/// guarded guest fiber stacks across Stores without `mmap`/`munmap` churn and enforce
/// `total_gc_heaps`, `total_core_instances`, `total_memories`, `total_tables`, and
/// `total_stacks` concurrently across all Stores sharing the `Engine`.
#[derive(Clone, Debug)]
pub struct PoolingAllocationConfig {
    memory_protection_keys: Enabled,
    max_memory_protection_keys: usize,
    pub(crate) max_gc_heap_size: usize,
    pub(crate) total_gc_heaps: u32,
    pub(crate) total_core_instances: u32,
    pub(crate) total_memories: u32,
    pub(crate) total_tables: u32,
    pub(crate) total_stacks: u32,
    pub(crate) max_unused_warm_slots: u32,
    pub(crate) max_memory_size: Option<usize>,
    pub(crate) max_core_instance_size: usize,
    pub(crate) memory_keep_resident: usize,
    pub(crate) gc_heap_keep_resident: usize,
    pub(crate) async_stack_keep_resident: usize,
    pub(crate) table_elements: Option<usize>,
    pub(crate) max_memories_per_module: u32,
    pub(crate) max_tables_per_module: u32,
}

impl Default for PoolingAllocationConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolingAllocationConfig {
    pub fn new() -> Self {
        Self {
            memory_protection_keys: Enabled::No,
            max_memory_protection_keys: crate::mpk::MAX_HARDWARE_PKEYS,
            max_gc_heap_size: crate::gc::SEMI_SPACE_RESERVE_BYTES,
            total_gc_heaps: 1000,
            total_core_instances: 1000,
            total_memories: 1000,
            total_tables: 1000,
            total_stacks: 1000,
            max_unused_warm_slots: 100,
            max_memory_size: None,
            max_core_instance_size: 64 << 20,
            memory_keep_resident: 0,
            gc_heap_keep_resident: 0,
            async_stack_keep_resident: 0,
            table_elements: None,
            max_memories_per_module: 4,
            max_tables_per_module: 4,
        }
    }

    pub(crate) fn check_memory_max(&self, max_pages: Option<u64>, page_size: u64) -> Result<()> {
        let Some(limit) = self.max_memory_size else {
            return Ok(());
        };
        let pages = (limit as u64) / page_size.max(1);
        if max_pages.is_none_or(|max| max > pages) {
            return Err(Error::msg(
                "pool requires a declared memory maximum within max_memory_size",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_module_limits(
        &self,
        meta: &wtime_aot::x64::store_rt::StoreModuleMeta,
    ) -> Result<()> {
        if meta.ctx_total_bytes > self.max_core_instance_size as u64 {
            return Err(Error::msg("pool max_core_instance_size exceeded"));
        }
        if meta.imported_mems.len() + meta.defined_mems.len()
            > self.max_memories_per_module as usize
        {
            return Err(Error::msg("pool max_memories_per_module exceeded"));
        }
        for (mi, max) in meta
            .imported_mems
            .iter()
            .map(|m| m.4)
            .chain(meta.defined_mems.iter().map(|m| m.3))
            .enumerate()
        {
            let page_size = 1u64 << meta.mem_page_size_log2(mi);
            self.check_memory_max(max, page_size)?;
        }
        if meta.imported_tables.len() + meta.defined_tables.len()
            > self.max_tables_per_module as usize
        {
            return Err(Error::msg("pool max_tables_per_module exceeded"));
        }
        if let Some(cap) = self.table_elements {
            // The Store accepts table handles without checking their declared
            // maximum. A module declaration alone cannot bound an imported table.
            if !meta.imported_tables.is_empty() {
                return Err(Error::msg(
                    "pool table_elements cannot bound an imported table",
                ));
            }
            if meta
                .defined_tables
                .iter()
                .any(|t| t.6.limits.max.is_none_or(|max| max > cap as u64))
            {
                return Err(Error::msg(
                    "pool requires a declared table maximum within table_elements",
                ));
            }
        }
        Ok(())
    }

    pub fn is_pagemap_scan_available() -> bool {
        false
    }

    pub fn total_memories(&mut self, count: u32) -> &mut Self {
        self.total_memories = count;
        self
    }

    pub fn total_gc_heaps(&mut self, count: u32) -> &mut Self {
        self.total_gc_heaps = count;
        self
    }

    pub fn total_core_instances(&mut self, count: u32) -> &mut Self {
        self.total_core_instances = count;
        self
    }

    /// Largest declared memory maximum admitted for module imports, definitions
    /// and directly created shared memories. An explicit cap requires a bounded memory type.
    pub fn max_memory_size(&mut self, bytes: usize) -> &mut Self {
        self.max_memory_size = Some(bytes);
        self
    }

    pub fn max_core_instance_size(&mut self, bytes: usize) -> &mut Self {
        self.max_core_instance_size = bytes;
        self
    }

    pub fn linear_memory_keep_resident(&mut self, bytes: usize) -> &mut Self {
        self.memory_keep_resident = bytes;
        self
    }

    pub fn table_keep_resident(&mut self, _bytes: usize) -> &mut Self {
        self
    }

    pub fn total_tables(&mut self, count: u32) -> &mut Self {
        self.total_tables = count;
        self
    }

    /// Bounds each defined table by its declared maximum. An Engine with this
    /// cap rejects table imports, whose backing size it cannot enforce.
    pub fn table_elements(&mut self, count: usize) -> &mut Self {
        self.table_elements = Some(count);
        self
    }

    pub fn max_memories_per_module(&mut self, count: u32) -> &mut Self {
        self.max_memories_per_module = count;
        self
    }

    pub fn max_tables_per_module(&mut self, count: u32) -> &mut Self {
        self.max_tables_per_module = count;
        self
    }

    pub fn max_unused_warm_slots(&mut self, count: u32) -> &mut Self {
        self.max_unused_warm_slots = count;
        self
    }

    /// Maximum number of concurrent managed guest fiber stacks across all Stores sharing this
    /// pooled `Engine`. Exceeding this cap fails with [`PoolConcurrencyLimitError`].
    pub fn total_stacks(&mut self, count: u32) -> &mut Self {
        self.total_stacks = count;
        self
    }

    pub fn async_stack_keep_resident(&mut self, bytes: usize) -> &mut Self {
        self.async_stack_keep_resident = bytes;
        self
    }

    /// Caps the GC heap reservation and initial size in the Engine's Config.
    /// The heap requires at least 64 KiB. An explicit Store limiter subsequently
    /// applies its own heap policy.
    pub fn max_gc_heap_size(&mut self, bytes: usize) -> &mut Self {
        self.max_gc_heap_size = bytes;
        self
    }

    pub fn gc_heap_keep_resident(&mut self, bytes: usize) -> &mut Self {
        self.gc_heap_keep_resident = bytes;
        self
    }

    pub fn max_memory_protection_keys(&mut self, count: usize) -> &mut Self {
        self.max_memory_protection_keys = count.clamp(1, crate::mpk::MAX_HARDWARE_PKEYS);
        self
    }

    /// Configures x86-64 Linux hardware Memory Protection Keys (MPK / PKU) for private linear
    /// memory isolation.
    ///
    /// - `Enabled::Yes`: requires hardware MPK support; fails closed if unavailable.
    /// - `Enabled::Auto`: enables hardware MPK when supported, falling back silently otherwise.
    /// - `Enabled::No` (default): ordinary mappings without PKU tagging.
    pub fn memory_protection_keys(&mut self, enabled: Enabled) -> &mut Self {
        self.memory_protection_keys = enabled;
        self
    }

    pub fn pagemap_scan(&mut self, _enabled: Enabled) -> &mut Self {
        self
    }
}

#[derive(Clone, Debug)]
pub enum InstanceAllocationStrategy {
    OnDemand,
    Pooling(PoolingAllocationConfig),
}

/// Snapshot of enabled Wasm proposals returned by `Engine::get_wasm_features()`.
#[derive(Clone, Copy, Debug)]
pub struct WasmFeatures {
    pub reference_types: bool,
    pub function_references: bool,
    pub gc: bool,
    pub gc_types: bool,
    pub exceptions: bool,
    pub threads: bool,
    pub shared_memory: bool,
    pub multi_memory: bool,
    pub tail_call: bool,
    pub branch_hinting: bool,
    pub simd: bool,
    pub relaxed_simd: bool,
    pub memory64: bool,
    pub custom_page_sizes: bool,
    pub custom_descriptors: bool,
    pub stack_switching: bool,
}

impl WasmFeatures {
    pub fn reference_types(&self) -> bool {
        self.reference_types
    }
    pub fn function_references(&self) -> bool {
        self.function_references
    }
    pub fn gc(&self) -> bool {
        self.gc
    }
    pub fn gc_types(&self) -> bool {
        self.gc_types
    }
    pub fn exceptions(&self) -> bool {
        self.exceptions
    }
    pub fn threads(&self) -> bool {
        self.threads
    }
    pub fn multi_memory(&self) -> bool {
        self.multi_memory
    }
    pub fn tail_call(&self) -> bool {
        self.tail_call
    }
    pub fn branch_hinting(&self) -> bool {
        self.branch_hinting
    }
    pub fn simd(&self) -> bool {
        self.simd
    }
    pub fn custom_page_sizes(&self) -> bool {
        self.custom_page_sizes
    }
    pub fn custom_descriptors(&self) -> bool {
        self.custom_descriptors
    }
    pub fn stack_switching(&self) -> bool {
        self.stack_switching
    }
}

/// Default virtual stack size cap for WebAssembly `stack-switching` continuation fibers
/// when [`Config::cont_stack_size`] is not explicitly configured.
const DEFAULT_CONT_STACK_SIZE: usize = 2 << 20;

/// Configuration builder for `Engine`.
#[derive(Clone, Debug)]
pub struct Config {
    pub(crate) opt_level: OptLevel,
    pub(crate) compiler_enabled: bool,
    pub(crate) regalloc_algorithm: RegallocAlgorithm,
    pub(crate) inlining: Inlining,
    pub(crate) collector: Option<Collector>,
    pub(crate) gc_support: bool,
    pub(crate) wasm_reference_types: bool,
    pub(crate) wasm_function_references: bool,
    pub(crate) wasm_gc: bool,
    pub(crate) wasm_exceptions: bool,
    pub(crate) wasm_threads: bool,
    pub(crate) shared_memory: bool,
    pub(crate) wasm_memory_views: bool,
    pub(crate) wasm_multi_memory: bool,
    pub(crate) wasm_tail_call: bool,
    pub(crate) wasm_branch_hinting: bool,
    pub(crate) wasm_simd: bool,
    pub(crate) wasm_relaxed_simd: bool,
    pub(crate) wasm_memory64: bool,
    pub(crate) wasm_custom_page_sizes: bool,
    pub(crate) wasm_custom_descriptors: bool,
    pub(crate) wasm_stack_switching: bool,
    pub(crate) pgo_profile: Option<Arc<wtime_aot::pgo::PgoProfile>>,
    pub(crate) cross_module_inlines: Vec<wtime_aot::x64::CrossModuleInline>,
    pub(crate) gc_heap_initial_size: u64,
    pub(crate) gc_heap_reservation: u64,
    pub(crate) gc_heap_guard_size: u64,
    pub(crate) incremental_gc_marking: bool,
    pub(crate) incremental_gc_mark_slice_objects: usize,
    pub(crate) max_wasm_stack: usize,
    pub(crate) async_stack_size: usize,
    pub(crate) cont_stack_size: Option<usize>,
    pub(crate) memory_reservation: u64,
    pub(crate) memory_guard_size: u64,
    pub(crate) allocation_strategy: InstanceAllocationStrategy,
    pub(crate) module_version: ModuleVersionStrategy,
    pub(crate) parallel_compilation: bool,
    pub(crate) backtrace_details: WasmBacktraceDetails,
    pub(crate) debug_info: bool,
    pub(crate) profiler_perf_map: bool,
    pub(crate) profiler_jitdump: bool,
    pub(crate) resident_incremental_cache: bool,
    pub(crate) artifact_cache_dir: Option<std::path::PathBuf>,
    pub(crate) cache: Option<Cache>,
    pub(crate) consume_fuel: bool,
    pub(crate) epoch_interruption: bool,
    pub(crate) spectre_mitigations: bool,
    pub(crate) memory_protection_keys: Enabled,
    pub(crate) target_cpu: Option<String>,
    pub(crate) max_blocks_per_fn: Option<usize>,
    pub(crate) max_ir_vals_per_fn: Option<usize>,
    pub(crate) max_val_pool_per_fn: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    pub fn new() -> Self {
        Self {
            opt_level: OptLevel::Speed,
            compiler_enabled: true,
            regalloc_algorithm: RegallocAlgorithm::Backtracking,
            inlining: Inlining::No,
            collector: Some(Collector::Copying),
            gc_support: true,
            wasm_reference_types: true,
            wasm_function_references: true,
            wasm_gc: true,
            wasm_exceptions: true,
            wasm_threads: true,
            shared_memory: true,
            wasm_memory_views: false,
            wasm_multi_memory: true,
            wasm_tail_call: true,
            wasm_branch_hinting: true,
            wasm_simd: true,
            wasm_relaxed_simd: true,
            wasm_memory64: true,
            wasm_custom_page_sizes: true,
            wasm_custom_descriptors: true,
            wasm_stack_switching: true,
            pgo_profile: None,
            cross_module_inlines: Vec::new(),
            gc_heap_initial_size: 4 << 20,
            gc_heap_reservation: crate::gc::SEMI_SPACE_RESERVE_BYTES as u64,
            gc_heap_guard_size: 32 << 20,
            incremental_gc_marking: false,
            incremental_gc_mark_slice_objects: 256,
            max_wasm_stack: 32 << 20,
            async_stack_size: 64 << 20,
            cont_stack_size: None,
            memory_reservation: 1 << 32,
            memory_guard_size: 32 << 20,
            allocation_strategy: InstanceAllocationStrategy::OnDemand,
            module_version: ModuleVersionStrategy::WasmtimeVersion,
            parallel_compilation: true,
            backtrace_details: WasmBacktraceDetails::Disable,
            debug_info: false,
            profiler_perf_map: false,
            profiler_jitdump: false,
            resident_incremental_cache: false,
            artifact_cache_dir: None,
            cache: None,
            consume_fuel: false,
            epoch_interruption: false,
            spectre_mitigations: false,
            memory_protection_keys: Enabled::No,
            target_cpu: None,
            max_blocks_per_fn: None,
            max_ir_vals_per_fn: None,
            max_val_pool_per_fn: None,
        }
    }

    /// Selects the target CPU ISA profile used when compiling native code on x86-64
    /// (for example `"native"`, `"x86-64-v2"`, `"generic"`, `"x86-64-v3"`, or `"x86-64-v4"`).
    ///
    /// When unset, [`Engine::new`] falls back to the `WTIME_TARGET_CPU` environment variable
    /// and otherwise compiles for the host CPU (`"native"`). Artifacts compiled for a baseline
    /// ISA (such as `"x86-64-v3"`) can be deserialized on any x86-64 host that supports that
    /// baseline or a superset (such as AVX-512 hosts).
    pub fn target_cpu(&mut self, cpu: impl Into<String>) -> Result<&mut Self> {
        let cpu = cpu.into();
        crate::module::validate_target_cpu_syntax(&cpu)?;
        self.target_cpu = Some(cpu);
        Ok(self)
    }

    /// Configures the per-function basic-block limit enforced during x86-64 AOT compilation.
    ///
    /// Defaults to `262_144` (`WTIME_MAX_BLOCKS_PER_FN` env fallback when unset). Raising this
    /// cap above the default proportionally scales sibling per-function IR caps unless those
    /// are also overridden explicitly.
    pub fn max_blocks_per_fn(&mut self, max_blocks: usize) -> Result<&mut Self> {
        crate::module::validate_x64_fn_limits(Some(max_blocks), None, None)?;
        self.max_blocks_per_fn = Some(max_blocks);
        Ok(self)
    }

    /// Configures the per-function SSA IR value limit enforced during x86-64 AOT compilation
    /// (`WTIME_MAX_IR_VALS_PER_FN` env fallback when unset).
    pub fn max_ir_vals_per_fn(&mut self, max_vals: usize) -> Result<&mut Self> {
        crate::module::validate_x64_fn_limits(None, Some(max_vals), None)?;
        self.max_ir_vals_per_fn = Some(max_vals);
        Ok(self)
    }

    /// Configures the per-function SSA value-pool limit enforced during x86-64 AOT compilation
    /// (`WTIME_MAX_VAL_POOL_PER_FN` env fallback when unset).
    pub fn max_val_pool_per_fn(&mut self, max_pool: usize) -> Result<&mut Self> {
        crate::module::validate_x64_fn_limits(None, None, Some(max_pool))?;
        self.max_val_pool_per_fn = Some(max_pool);
        Ok(self)
    }

    /// Sets the native AOT optimization level. Defaults to [`OptLevel::Speed`].
    pub fn opt_level(&mut self, level: OptLevel) -> &mut Self {
        // Normalize before the engine reports the level or hashes it for caches.
        #[allow(deprecated)]
        let level = match level {
            OptLevel::ShortRun | OptLevel::FastCompile => OptLevel::Speed,
            other => other,
        };
        self.opt_level = level;
        self
    }

    /// Alias for [`Self::opt_level`].
    pub fn cranelift_opt_level(&mut self, level: OptLevel) -> &mut Self {
        self.opt_level(level)
    }

    /// Enables opt-in Spectre v1 hardening (explicit bounds-index clamping and hardware
    /// speculation barriers on linear memory, tables, `call_indirect`, `br_table`, GC arrays,
    /// and bulk memory/table helpers) for compiled `StoreCdylib` modules. Default is `false`.
    pub fn spectre_mitigations(&mut self, enable: bool) -> &mut Self {
        self.spectre_mitigations = enable;
        self
    }

    /// Opt-in x86-64 Linux hardware Memory Protection Keys (MPK / PKU) linear-memory isolation
    /// (`Enabled::Yes` fails closed when unavailable; `Enabled::Auto` enables opportunistically).
    pub fn memory_protection_keys(&mut self, enabled: Enabled) -> &mut Self {
        self.memory_protection_keys = enabled;
        self
    }

    pub fn enable_compiler(&mut self, enable: bool) -> &mut Self {
        self.compiler_enabled = enable;
        self
    }

    pub fn cranelift_regalloc_algorithm(&mut self, alg: RegallocAlgorithm) -> &mut Self {
        self.regalloc_algorithm = alg;
        self
    }

    /// # Safety
    /// Matches Wasmtime's unsafe flag-setting API.
    pub unsafe fn cranelift_flag_set(&mut self, _name: &str, _value: &str) -> &mut Self {
        self
    }

    /// # Safety
    /// Matches Wasmtime's unsafe flag-enabling API.
    pub unsafe fn cranelift_flag_enable(&mut self, _name: &str) -> &mut Self {
        self
    }

    pub fn compiler_inlining(&mut self, inlining: Inlining) -> &mut Self {
        self.inlining = inlining;
        self
    }

    pub fn collector(&mut self, collector: Collector) -> &mut Self {
        self.collector = Some(collector);
        self
    }

    pub fn gc_support(&mut self, enable: bool) -> &mut Self {
        self.gc_support = enable;
        self
    }

    pub fn wasm_reference_types(&mut self, enable: bool) -> &mut Self {
        self.wasm_reference_types = enable;
        self
    }

    pub fn wasm_function_references(&mut self, enable: bool) -> &mut Self {
        self.wasm_function_references = enable;
        self
    }

    pub fn wasm_gc(&mut self, enable: bool) -> &mut Self {
        self.wasm_gc = enable;
        self
    }

    pub fn wasm_exceptions(&mut self, enable: bool) -> &mut Self {
        self.wasm_exceptions = enable;
        self
    }

    pub fn wasm_threads(&mut self, enable: bool) -> &mut Self {
        self.wasm_threads = enable;
        self
    }

    pub fn shared_memory(&mut self, enable: bool) -> &mut Self {
        self.shared_memory = enable;
        self
    }

    /// Enable exporting fixed native views of Store-private linear memories.
    pub fn wasm_memory_views(&mut self, enable: bool) -> &mut Self {
        self.wasm_memory_views = enable;
        self
    }

    pub fn wasm_multi_memory(&mut self, enable: bool) -> &mut Self {
        self.wasm_multi_memory = enable;
        self
    }

    pub fn wasm_tail_call(&mut self, enable: bool) -> &mut Self {
        self.wasm_tail_call = enable;
        self
    }

    pub fn wasm_branch_hinting(&mut self, enable: bool) -> &mut Self {
        self.wasm_branch_hinting = enable;
        self
    }

    pub fn wasm_simd(&mut self, enable: bool) -> &mut Self {
        self.wasm_simd = enable;
        self
    }

    pub fn wasm_relaxed_simd(&mut self, enable: bool) -> &mut Self {
        self.wasm_relaxed_simd = enable;
        self
    }

    pub fn wasm_memory64(&mut self, enable: bool) -> &mut Self {
        self.wasm_memory64 = enable;
        self
    }

    /// Enables or disables the WebAssembly `custom-page-sizes` proposal (`pagesize 1` / `65536`).
    pub fn wasm_custom_page_sizes(&mut self, enable: bool) -> &mut Self {
        self.wasm_custom_page_sizes = enable;
        self
    }

    /// Enables or disables the WebAssembly `custom-descriptors` proposal (`struct.new_desc`,
    /// `ref.get_desc`, `ref.cast_desc_eq`, `br_on_cast_desc_eq`, exact heap types).
    pub fn wasm_custom_descriptors(&mut self, enable: bool) -> &mut Self {
        self.wasm_custom_descriptors = enable;
        self
    }

    /// Enables or disables the WebAssembly `stack-switching` proposal (`cont.new`, `cont.bind`,
    /// `suspend`, `resume`, `resume_throw`, `resume_throw_ref`, `switch`). Default is `true`.
    pub fn wasm_stack_switching(&mut self, enable: bool) -> &mut Self {
        self.wasm_stack_switching = enable;
        self
    }

    /// Attaches an optional `WTPGO1`/`WTPGO2` profile (`PgoProfile`) used by x86-64 and AArch64
    /// `StoreCdylib` compilation for polymorphic 2–3 target indirect-call inline caches, hot/cold
    /// inlining budgets, cold-loop unroll suppression, and branch block ordering.
    pub fn pgo_profile(&mut self, profile: Option<Arc<wtime_aot::pgo::PgoProfile>>) -> &mut Self {
        self.pgo_profile = profile;
        self
    }

    /// Configures opt-in cross-module pure leaf inlining specs for x86-64 and AArch64 `StoreCdylib` builds.
    ///
    /// Every callee is strictly validated against the imported function signature and a pure
    /// scalar/SIMD/control IR allowlist (`<= 48` ops; no memory, table, global, GC, call, EH, or
    /// atomic ops). Callers remain responsible for linking the matching module at instantiation.
    pub fn cross_module_inlines(
        &mut self,
        inlines: Vec<wtime_aot::x64::CrossModuleInline>,
    ) -> &mut Self {
        self.cross_module_inlines = inlines;
        self
    }

    pub fn gc_heap_initial_size(&mut self, bytes: u64) -> &mut Self {
        self.gc_heap_initial_size = bytes.max(64 * 1024);
        self
    }

    pub fn gc_heap_reservation(&mut self, bytes: u64) -> &mut Self {
        self.gc_heap_reservation = bytes;
        self
    }

    pub fn gc_heap_guard_size(&mut self, bytes: u64) -> &mut Self {
        self.gc_heap_guard_size = bytes;
        self
    }

    pub fn gc_heap_reservation_for_growth(&mut self, _bytes: u64) -> &mut Self {
        self
    }

    pub fn gc_heap_may_move(&mut self, _enable: bool) -> &mut Self {
        self
    }

    /// Enables opt-in incremental tri-color SATB Major GC marking (default `false`, zero
    /// overhead when disabled).
    ///
    /// When enabled, Minor GC promotions amortize Old-gen mark work across bounded incremental
    /// slices once Old-gen occupancy exceeds 50% of its capacity, and embedders can also drive
    /// explicit slices via [`crate::Store::gc_incremental_step`].
    pub fn incremental_gc_marking(&mut self, enable: bool) -> &mut Self {
        self.incremental_gc_marking = enable;
        self
    }

    /// Configures the maximum number of Old-gen objects marked per automatic incremental GC
    /// marking slice (default `256`, clamped to `>= 1`).
    pub fn incremental_gc_mark_slice_objects(&mut self, max_objects: usize) -> &mut Self {
        self.incremental_gc_mark_slice_objects = max_objects.max(1);
        self
    }

    pub fn max_wasm_stack(&mut self, bytes: usize) -> &mut Self {
        self.max_wasm_stack = bytes;
        self
    }

    pub fn async_stack_size(&mut self, bytes: usize) -> &mut Self {
        self.async_stack_size = bytes;
        self
    }

    /// Configures the virtual stack size in bytes for WebAssembly `stack-switching` continuation
    /// fibers (`cont.new` / `resume` / `suspend` / `switch`), independent of
    /// [`Self::async_stack_size`].
    ///
    /// When unset, defaults to `min(async_stack_size, 2 MiB)` so paused continuations and
    /// generators do not reserve 64 MiB virtual stacks each. Minimum usable size is clamped to
    /// `max(64 KiB, 4 * page_size)`.
    pub fn cont_stack_size(&mut self, bytes: usize) -> &mut Self {
        self.cont_stack_size = Some(bytes);
        self
    }

    #[inline]
    pub(crate) fn effective_cont_stack_size(&self) -> usize {
        self.cont_stack_size
            .unwrap_or_else(|| self.async_stack_size.min(DEFAULT_CONT_STACK_SIZE))
    }

    pub fn memory_reservation(&mut self, bytes: u64) -> &mut Self {
        self.memory_reservation = bytes;
        self
    }

    pub fn memory_reservation_for_growth(&mut self, _bytes: u64) -> &mut Self {
        self
    }

    pub fn memory_may_move(&mut self, _enable: bool) -> &mut Self {
        self
    }

    pub fn memory_guard_size(&mut self, bytes: u64) -> &mut Self {
        self.memory_guard_size = bytes;
        self
    }

    pub fn guard_before_linear_memory(&mut self, _enable: bool) -> &mut Self {
        self
    }

    /// Enables Engine-wide epoch interruption (`Engine::increment_epoch` +
    /// `Store::set_epoch_deadline`). Reuses the native loop interrupt poll word with zero extra
    /// instructions inside guest loops.
    pub fn epoch_interruption(&mut self, enable: bool) -> &mut Self {
        self.epoch_interruption = enable;
        self
    }

    pub fn wasm_backtrace_details(&mut self, details: WasmBacktraceDetails) -> &mut Self {
        self.backtrace_details = details;
        self
    }

    pub fn parallel_compilation(&mut self, enable: bool) -> &mut Self {
        self.parallel_compilation = enable;
        self
    }

    pub fn allocation_strategy(&mut self, strategy: InstanceAllocationStrategy) -> &mut Self {
        self.allocation_strategy = strategy;
        self
    }

    pub fn module_version(&mut self, strategy: ModuleVersionStrategy) -> Result<&mut Self> {
        if let ModuleVersionStrategy::Custom(ref s) = strategy
            && s.len() > 255
        {
            return Err(Error::msg("custom module version exceeds 255 bytes"));
        }
        self.module_version = strategy;
        Ok(self)
    }

    /// Configures an opt-in hardened on-disk precompiled native artifact cache directory
    /// (default `None`).
    ///
    /// On Unix, [`crate::Module::new`] computes a deterministic SHA-256 cache key over the full
    /// Engine configuration fingerprint (including full `WTPGO2` PGO profiles), ABI version,
    /// target triple, and Wasm module bytes, hardens the directory (`0o700` owner-only
    /// permissions, rejecting symlinks including trailing-slash/dot aliases), verifies embedded
    /// SHA-256 integrity headers on bounded cache hits, and atomically publishes read-only
    /// (`0o444`) `.wtaot` artifacts on misses.
    ///
    /// On non-Unix platforms (including Windows), on-disk cache loading and publication are
    /// currently disabled/bypassed cleanly (compiling fresh in memory) until private directory
    /// ACL verification, handle-relative reparse-point-free open, and atomic replacement are
    /// implemented.
    pub fn artifact_cache_dir(&mut self, dir: impl Into<std::path::PathBuf>) -> &mut Self {
        self.artifact_cache_dir = Some(dir.into());
        self
    }

    /// Returns the configured on-disk precompiled artifact cache directory, if any.
    pub fn get_artifact_cache_dir(&self) -> Option<&Path> {
        self.artifact_cache_dir.as_deref()
    }

    pub fn cache(&mut self, cache: Option<Cache>) -> &mut Self {
        self.cache = cache;
        self
    }

    pub fn enable_incremental_compilation(
        &mut self,
        _cache: Arc<dyn CacheStore>,
    ) -> Result<&mut Self> {
        Ok(self)
    }

    /// Emits DWARF `.eh_frame` (CIE/FDE unwind records) and `.debug_line` (Wasm byte-offset
    /// line tables) in compiled `StoreCdylib` ELF images for native debuggers and profilers.
    pub fn debug_info(&mut self, enable: bool) -> &mut Self {
        self.debug_info = enable;
        self
    }

    pub fn profiler(&mut self, _profiler: ()) -> &mut Self {
        self
    }

    /// When enabled on Unix hosts, appends Linux `perf` symbol map entries to
    /// `/tmp/perf-<pid>.map` for each compiled Wasm function when a [`crate::Module`] is loaded.
    pub fn profiler_perf_map(&mut self, enable: bool) -> &mut Self {
        self.profiler_perf_map = enable;
        self
    }

    /// When enabled on Unix hosts, writes hardened Linux `perf` `jitdump` (`JITD` header +
    /// `JIT_CODE_LOAD` records) to `/tmp/jit-<pid>.dump` when a [`crate::Module`] is loaded.
    pub fn profiler_jitdump(&mut self, enable: bool) -> &mut Self {
        self.profiler_jitdump = enable;
        self
    }

    /// Attaches a resident in-RAM incremental compilation session (`WtimeAotSession` on x86-64,
    /// `A64AotSession` on AArch64) to the [`Engine`] so repeated `Module::new` rebuilds reuse
    /// unchanged compiled functions directly from memory without disk cache reload I/O.
    pub fn enable_resident_incremental_cache(&mut self, enable: bool) -> &mut Self {
        self.resident_incremental_cache = enable;
        self
    }

    /// Enables native backedge and entry fuel metering (`[store_ptr + STORE_OFF_FUEL]`) on compiled
    /// `StoreCdylib` modules. Exhausting fuel traps with [`crate::Trap::OutOfFuel`] while leaving
    /// remaining fuel intact; combine with [`crate::Store::fuel_async_yield_interval`] for
    /// cooperative async slicing on guest fibers.
    pub fn consume_fuel(&mut self, enable: bool) -> &mut Self {
        self.consume_fuel = enable;
        self
    }

    pub fn target(&mut self, _triple: &str) -> Result<&mut Self> {
        Ok(self)
    }
}

/// Global code range entry for return-address safepoint lookup and signal classification.
#[derive(Clone, Copy, Debug)]
pub struct RegisteredCodeRange {
    pub code_start: usize,
    pub code_end: usize,
    pub safepoint_header: *const crate::abi::SafepointHeader,
}

// SAFETY: `safepoint_header` points into immutable `.rodata` of a loaded ELF `.so` that stays
// mapped while registered.
unsafe impl Send for RegisteredCodeRange {}
unsafe impl Sync for RegisteredCodeRange {}

/// Reusable anonymous linear memory virtual reservation (with optional zeroed resident RW prefix).
pub(crate) struct PooledMemoryReservation {
    pub(crate) base: *mut u8,
    pub(crate) reserve_bytes: usize,
    /// Leading prefix `[0..resident_rw_bytes)` already mapped `PROT_READ | PROT_WRITE` and zeroed.
    pub(crate) resident_rw_bytes: usize,
}

// SAFETY: Owns an exclusive, scrubbed `PROT_NONE` anonymous mapping with no live aliases.
unsafe impl Send for PooledMemoryReservation {}

impl Drop for PooledMemoryReservation {
    fn drop(&mut self) {
        if !self.base.is_null() && self.reserve_bytes > 0 {
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.base.cast(), self.reserve_bytes);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(self.base.cast());
            }
        }
    }
}

/// Thread-safe cross-Store resource pool attached to a pooled `Engine`.
pub(crate) struct EnginePool {
    pub(crate) max_stores: usize,
    pub(crate) max_instances: usize,
    pub(crate) max_memories: usize,
    pub(crate) max_tables: usize,
    pub(crate) max_stacks: usize,
    pub(crate) max_unused_warm_slots: usize,
    #[cfg(unix)]
    pub(crate) memory_keep_resident: usize,
    pub(crate) async_stack_keep_resident: usize,
    pub(crate) active_stores: AtomicUsize,
    pub(crate) active_instances: AtomicUsize,
    pub(crate) active_memories: AtomicUsize,
    pub(crate) active_tables: AtomicUsize,
    pub(crate) active_stacks: AtomicUsize,
    pub(crate) warm_stacks_reserved: AtomicUsize,
    pub(crate) free_memories: Mutex<Vec<PooledMemoryReservation>>,
    pub(crate) free_stacks: Mutex<Vec<crate::fiber::FiberStack>>,
    pub(crate) free_cont_stacks: Mutex<Vec<crate::fiber::FiberStack>>,
    pub(crate) async_slabs: crate::fiber::StackSlabPool,
    pub(crate) cont_slabs: crate::fiber::StackSlabPool,
}

impl EnginePool {
    fn new(p: &PoolingAllocationConfig) -> Self {
        let max_stacks = p.total_stacks as usize;
        Self {
            max_stores: p.total_gc_heaps as usize,
            max_instances: p.total_core_instances as usize,
            max_memories: p.total_memories as usize,
            max_tables: p.total_tables as usize,
            max_stacks,
            max_unused_warm_slots: p.max_unused_warm_slots as usize,
            #[cfg(unix)]
            memory_keep_resident: p.memory_keep_resident,
            async_stack_keep_resident: p.async_stack_keep_resident,
            active_stores: AtomicUsize::new(0),
            active_instances: AtomicUsize::new(0),
            active_memories: AtomicUsize::new(0),
            active_tables: AtomicUsize::new(0),
            active_stacks: AtomicUsize::new(0),
            warm_stacks_reserved: AtomicUsize::new(0),
            free_memories: Mutex::new(Vec::new()),
            free_stacks: Mutex::new(Vec::new()),
            free_cont_stacks: Mutex::new(Vec::new()),
            async_slabs: crate::fiber::StackSlabPool::new(max_stacks),
            cont_slabs: crate::fiber::StackSlabPool::new(max_stacks),
        }
    }

    pub(crate) fn try_acquire(
        counter: &AtomicUsize,
        limit: usize,
        name: &'static str,
    ) -> Result<()> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= limit {
                return Err(PoolConcurrencyLimitError::new(limit, name).into());
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn pop_warm_memory(&self, reserve_bytes: usize) -> Option<PooledMemoryReservation> {
        let mut free = self.free_memories.lock().unwrap_or_else(|e| e.into_inner());
        let pos = free
            .iter()
            .rposition(|slot| slot.reserve_bytes == reserve_bytes)?;
        Some(free.swap_remove(pos))
    }

    pub(crate) fn push_warm_memory(&self, slot: PooledMemoryReservation) {
        if self.max_unused_warm_slots == 0 {
            return;
        }
        let mut free = self.free_memories.lock().unwrap_or_else(|e| e.into_inner());
        if free.len() < self.max_unused_warm_slots {
            free.push(slot);
        }
        // Otherwise `slot` drops here and calls `munmap`.
    }

    pub(crate) fn pop_warm_stack(
        &self,
        kind: crate::fiber::FiberStackKind,
        usable_bytes: usize,
    ) -> Option<crate::fiber::FiberStack> {
        if self.warm_stacks_reserved.load(Ordering::Acquire) == 0 {
            return None;
        }
        let bucket = match kind {
            crate::fiber::FiberStackKind::Async => &self.free_stacks,
            crate::fiber::FiberStackKind::Cont => &self.free_cont_stacks,
        };
        let mut free = bucket.lock().unwrap_or_else(|e| e.into_inner());
        let pos = free
            .iter()
            .rposition(|slot| slot.usable_bytes == usable_bytes)?;
        let slot = free.swap_remove(pos);
        drop(free);
        self.warm_stacks_reserved.fetch_sub(1, Ordering::AcqRel);
        Some(slot)
    }

    pub(crate) fn try_reserve_warm_stack(&self) -> bool {
        if self.max_unused_warm_slots == 0 {
            return false;
        }
        let mut cur = self.warm_stacks_reserved.load(Ordering::Acquire);
        loop {
            if cur >= self.max_unused_warm_slots {
                return false;
            }
            match self.warm_stacks_reserved.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn push_reserved_warm_stack(
        &self,
        kind: crate::fiber::FiberStackKind,
        slot: crate::fiber::FiberStack,
    ) {
        let bucket = match kind {
            crate::fiber::FiberStackKind::Async => &self.free_stacks,
            crate::fiber::FiberStackKind::Cont => &self.free_cont_stacks,
        };
        let mut free = bucket.lock().unwrap_or_else(|e| e.into_inner());
        free.push(slot);
    }
}

pub(crate) struct EpochStoreEntry {
    pub(crate) store_id: u64,
    pub(crate) interrupt: crate::signal::InterruptHandle,
    pub(crate) deadline: Option<u64>,
}

pub(crate) struct EngineInner {
    pub(crate) id: u64,
    pub(crate) config: Config,
    /// Resolved compile-time optional ISA feature mask (from `Config::target_cpu`,
    /// `WTIME_TARGET_CPU`, or native host feature detection).
    pub(crate) compile_isa_mask: u32,
    /// Resolved per-function x86-64 compilation limits (from `Config` or `WTIME_MAX_*` env).
    #[cfg(target_arch = "x86_64")]
    pub(crate) x64_fn_limits: wtime_aot::x64::module::X64FunctionLimits,
    pub(crate) types: RwLock<CanonicalTypeRegistry>,
    /// Lock-free-to-read per-Store snapshot of `CanonicalTypeRegistry::infos` updated on type writes.
    pub(crate) types_snapshot: RwLock<Arc<[CanonTypeInfo]>>,
    pub(crate) published_types_len: AtomicUsize,
    pub(crate) types_version: AtomicU64,
    /// Lock-free cache of canonical type IDs for common all-`i32` signatures
    /// (`n_params in 0..=4`, `n_results in 0..=1`, indexed by `n_params * 2 + n_results`).
    pub(crate) common_i32_func_cids: [std::sync::OnceLock<u32>; 10],
    /// Cross-Store pooling state (`None` for OnDemand).
    pub(crate) pool: Option<Arc<EnginePool>>,
    /// Opt-in x86-64 Linux hardware Memory Protection Key pool (`None` when disabled/unsupported).
    pub(crate) mpk_pool: Option<Arc<crate::mpk::MpkPool>>,
    /// Monotonic Engine epoch counter incremented via `Engine::increment_epoch`.
    pub(crate) epoch: AtomicU64,
    /// Active Stores registered for epoch interruption (removed automatically on `Store::drop`).
    pub(crate) epoch_stores: Mutex<Vec<EpochStoreEntry>>,
    /// Opt-in resident in-RAM incremental compilation session (`Config::enable_resident_incremental_cache`).
    #[cfg(target_arch = "x86_64")]
    pub(crate) aot_session: Option<wtime_aot::x64::WtimeAotSession>,
    /// Opt-in resident in-RAM AArch64 incremental compilation session (`Config::enable_resident_incremental_cache`).
    #[cfg(target_arch = "aarch64")]
    pub(crate) a64_session: Option<wtime_aot::A64AotSession>,
    /// Cached compiled `.so` modules keyed by blake/fnv/sha hash when needed.
    pub(crate) _extra: Mutex<HashMap<u64, ()>>,
}

impl EngineInner {
    pub(crate) fn publish_types_snapshot(&self, reg: &CanonicalTypeRegistry) {
        let len = reg.len();
        if self.published_types_len.load(Ordering::Acquire) == len {
            return;
        }
        let mut published = self
            .types_snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner());
        // Registry entries are append-only. Reusing an existing signature
        // does not invalidate Stores or require cloning their descriptors.
        if published.len() == len {
            self.published_types_len.store(len, Ordering::Release);
            return;
        }
        *published = Arc::from(reg.infos.as_slice());
        self.published_types_len.store(len, Ordering::Release);
        self.types_version.fetch_add(1, Ordering::Release);
    }
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").field("id", &self.id).finish()
    }
}

static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(1);

/// Compilation and type-canonicalization context shared by `Module`s, `Linker`s, and `Store`s.
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<EngineInner>,
}

/// Weak handle to an `Engine` (does not keep compiled resources alive).
#[derive(Clone)]
pub struct EngineWeak {
    inner: Weak<EngineInner>,
}

impl EngineWeak {
    pub fn upgrade(&self) -> Option<Engine> {
        self.inner.upgrade().map(|inner| Engine { inner })
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(&Config::default()).expect("default wtime-aot-host Engine")
    }
}

impl Engine {
    pub fn new(config: &Config) -> Result<Self> {
        let mut config = config.clone();
        config.wasm_function_references &= config.wasm_reference_types;
        config.wasm_gc &= config.gc_support && config.wasm_function_references;
        config.wasm_custom_descriptors &= config.wasm_gc;
        config.wasm_stack_switching &= config.wasm_function_references && config.wasm_exceptions;
        config.wasm_relaxed_simd &= config.wasm_simd;
        config.shared_memory &= config.wasm_threads;
        let (pool, mpk_mode, max_mpk_keys) = match &config.allocation_strategy {
            InstanceAllocationStrategy::OnDemand => (
                None,
                config.memory_protection_keys,
                crate::mpk::MAX_HARDWARE_PKEYS,
            ),
            InstanceAllocationStrategy::Pooling(p) => {
                if p.max_gc_heap_size < 64 * 1024 {
                    return Err(Error::msg("pool GC heap cap is below the 64 KiB minimum"));
                }
                config.gc_heap_reservation = config
                    .gc_heap_reservation
                    .min((p.max_gc_heap_size & !4095) as u64);
                config.gc_heap_initial_size =
                    config.gc_heap_initial_size.min(config.gc_heap_reservation);
                if let Some(limit) = p.max_memory_size {
                    config.memory_reservation = config.memory_reservation.min(limit as u64);
                }
                let effective_mpk = if p.memory_protection_keys != Enabled::No {
                    p.memory_protection_keys
                } else {
                    config.memory_protection_keys
                };
                (
                    Some(Arc::new(EnginePool::new(p))),
                    effective_mpk,
                    p.max_memory_protection_keys,
                )
            }
        };
        let mpk_pool = match mpk_mode {
            Enabled::No => None,
            Enabled::Yes => Some(crate::mpk::MpkPool::new(max_mpk_keys, true)?),
            Enabled::Auto => crate::mpk::MpkPool::new(max_mpk_keys, false).ok(),
        };
        let compile_isa_mask =
            crate::module::resolve_compile_isa_mask(config.target_cpu.as_deref())?;
        #[cfg(target_arch = "x86_64")]
        let x64_fn_limits = crate::module::resolve_x64_fn_limits(
            config.max_blocks_per_fn,
            config.max_ir_vals_per_fn,
            config.max_val_pool_per_fn,
        )?;
        #[cfg(not(target_arch = "x86_64"))]
        crate::module::validate_x64_fn_limits(
            config.max_blocks_per_fn,
            config.max_ir_vals_per_fn,
            config.max_val_pool_per_fn,
        )?;
        let id = NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_arch = "x86_64")]
        let aot_session = config
            .resident_incremental_cache
            .then(wtime_aot::x64::WtimeAotSession::new);
        #[cfg(target_arch = "aarch64")]
        let a64_session = config
            .resident_incremental_cache
            .then(wtime_aot::A64AotSession::new);
        Ok(Self {
            inner: Arc::new(EngineInner {
                id,
                config,
                compile_isa_mask,
                #[cfg(target_arch = "x86_64")]
                x64_fn_limits,
                types: RwLock::new(CanonicalTypeRegistry::new()),
                types_snapshot: RwLock::new(Arc::from([])),
                published_types_len: AtomicUsize::new(0),
                types_version: AtomicU64::new(0),
                common_i32_func_cids: std::array::from_fn(|_| std::sync::OnceLock::new()),
                pool,
                mpk_pool,
                epoch: AtomicU64::new(0),
                epoch_stores: Mutex::new(Vec::new()),
                #[cfg(target_arch = "x86_64")]
                aot_session,
                #[cfg(target_arch = "aarch64")]
                a64_session,
                _extra: Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn same(a: &Engine, b: &Engine) -> bool {
        a.inner.id == b.inner.id
    }

    /// Returns `true` if x86-64 Linux hardware Memory Protection Keys (MPK / PKU) isolation is
    /// active on this `Engine`.
    pub fn is_mpk_active(&self) -> bool {
        self.inner.mpk_pool.is_some()
    }

    pub fn weak(&self) -> EngineWeak {
        EngineWeak {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub fn get_collector(&self) -> Option<Collector> {
        self.inner.config.collector
    }

    pub fn get_shared_memory(&self) -> bool {
        self.inner.config.shared_memory
    }

    pub fn get_opt_level(&self) -> Option<OptLevel> {
        self.get_cranelift_opt_level()
    }

    pub fn get_cranelift_opt_level(&self) -> Option<OptLevel> {
        self.inner
            .config
            .compiler_enabled
            .then_some(self.inner.config.opt_level)
    }

    pub fn get_spectre_mitigations(&self) -> bool {
        self.inner.config.spectre_mitigations
    }

    /// Returns the resolved compile-time optional ISA feature bitmask for this `Engine`
    /// (so external native-module compilation caches can key by the exact target ISA profile).
    pub fn compile_isa_mask(&self) -> u32 {
        self.inner.compile_isa_mask
    }

    /// Returns the number of defined functions reused from the resident in-RAM incremental
    /// compilation session on the most recent `Module::new` build (`0` when disabled or cold).
    pub fn last_incremental_reused_funcs(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        if let Some(ref session) = self.inner.aot_session {
            return session.last_reused_funcs();
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(ref session) = self.inner.a64_session {
            return session.last_reused_funcs();
        }
        0
    }

    /// Evicts all cached snapshots held by this `Engine`'s resident incremental compilation session.
    pub fn clear_resident_incremental_cache(&self) {
        #[cfg(target_arch = "x86_64")]
        if let Some(ref session) = self.inner.aot_session {
            session.clear();
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(ref session) = self.inner.a64_session {
            session.clear();
        }
    }

    pub fn get_epoch_interruption(&self) -> bool {
        self.inner.config.epoch_interruption
    }

    /// Advances this `Engine`'s atomic epoch counter by 1 and immediately signals every active
    /// `Store` whose epoch deadline has been reached or passed via its polled interrupt word.
    pub fn increment_epoch(&self) {
        let stores = self
            .inner
            .epoch_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.epoch.load(Ordering::Acquire);
        let new_epoch = cur.saturating_add(1);
        self.inner.epoch.store(new_epoch, Ordering::Release);
        for entry in stores.iter() {
            if entry.deadline.is_some_and(|d| d <= new_epoch) {
                entry.interrupt.trigger_epoch_interrupt();
            }
        }
    }

    #[inline]
    pub(crate) fn current_epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::Acquire)
    }

    pub(crate) fn register_epoch_store(
        &self,
        store_id: u64,
        interrupt: crate::signal::InterruptHandle,
    ) -> EpochStoreGuard {
        let mut stores = self
            .inner
            .epoch_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        stores.push(EpochStoreEntry {
            store_id,
            interrupt,
            deadline: None,
        });
        EpochStoreGuard {
            engine: Arc::clone(&self.inner),
            store_id,
        }
    }

    pub(crate) fn update_epoch_deadline(
        &self,
        store_id: u64,
        interrupt: &crate::signal::InterruptHandle,
        ticks_beyond_current: u64,
    ) -> u64 {
        let mut stores = self
            .inner
            .epoch_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.epoch.load(Ordering::Acquire);
        let deadline = cur.saturating_add(ticks_beyond_current);
        if let Some(entry) = stores.iter_mut().find(|e| e.store_id == store_id) {
            entry.deadline = Some(deadline);
        } else {
            stores.push(EpochStoreEntry {
                store_id,
                interrupt: interrupt.clone(),
                deadline: Some(deadline),
            });
        }
        if deadline <= cur {
            interrupt.trigger_epoch_interrupt();
        } else {
            interrupt.clear_epoch_interrupt();
        }
        deadline
    }

    #[doc(hidden)]
    pub fn registered_epoch_store_count(&self) -> usize {
        self.inner
            .epoch_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn get_cranelift_regalloc_algorithm(&self) -> Option<RegallocAlgorithm> {
        self.inner
            .config
            .compiler_enabled
            .then_some(self.inner.config.regalloc_algorithm)
    }

    pub fn get_compiler_inlining(&self) -> Inlining {
        self.inner.config.inlining
    }

    pub fn get_gc_heap_initial_size(&self) -> u64 {
        self.inner.config.gc_heap_initial_size
    }

    pub fn get_parallel_compilation(&self) -> bool {
        self.inner.config.parallel_compilation
    }

    pub fn get_max_wasm_stack(&self) -> usize {
        self.inner.config.max_wasm_stack
    }

    pub fn get_async_stack_size(&self) -> usize {
        self.inner.config.async_stack_size
    }

    /// Returns the effective virtual stack size in bytes for `stack-switching` continuation fibers.
    pub fn get_cont_stack_size(&self) -> usize {
        self.inner.config.effective_cont_stack_size()
    }

    pub(crate) fn validation_features(&self) -> wtime_types::FeatureSet {
        let c = self.config();
        wtime_types::FeatureSet {
            reference_types: c.wasm_reference_types,
            function_references: c.wasm_function_references,
            gc: c.wasm_gc,
            exception_handling: c.wasm_exceptions,
            threads: c.wasm_threads && c.shared_memory,
            multi_memory: c.wasm_multi_memory,
            tail_call: c.wasm_tail_call,
            branch_hinting: c.wasm_branch_hinting,
            simd: c.wasm_simd,
            relaxed_simd: c.wasm_relaxed_simd,
            memory64: c.wasm_memory64,
            custom_page_sizes: c.wasm_custom_page_sizes,
            custom_descriptors: c.wasm_custom_descriptors,
            compact_imports: true,
            stack_switching: c.wasm_stack_switching,
            ..wtime_aot::x64::module::x64_validate_features()
        }
    }

    pub fn get_wasm_features(&self) -> WasmFeatures {
        let c = &self.inner.config;
        WasmFeatures {
            reference_types: c.wasm_reference_types,
            function_references: c.wasm_function_references,
            gc: c.wasm_gc,
            gc_types: c.gc_support,
            exceptions: c.wasm_exceptions,
            threads: c.wasm_threads,
            shared_memory: c.shared_memory,
            multi_memory: c.wasm_multi_memory,
            tail_call: c.wasm_tail_call,
            branch_hinting: c.wasm_branch_hinting,
            simd: c.wasm_simd,
            relaxed_simd: c.wasm_relaxed_simd,
            memory64: c.wasm_memory64,
            custom_page_sizes: c.wasm_custom_page_sizes,
            custom_descriptors: c.wasm_custom_descriptors,
            stack_switching: c.wasm_stack_switching,
        }
    }

    /// Deterministic hash covering target ABI, runtime features, and module version.
    ///
    /// Optimization level (`cranelift_opt_level`) affects only compilation, not the runtime ABI
    /// of deserialized modules, so engines with different optimization levels (or with compilation
    /// disabled) remain compatible with precompiled artifacts.
    pub fn precompile_compatibility_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        // Stable FNV-1a 64-bit hash so identical configs across processes produce the exact same key.
        struct Fnv(u64);
        impl Hasher for Fnv {
            fn write(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 ^= u64::from(b);
                    self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
            fn finish(&self) -> u64 {
                self.0
            }
        }
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        // Existing artifacts use the Linux hash. Other hosts extend that key
        // even for custom versions and ModuleVersionStrategy::None.
        #[cfg(not(target_os = "linux"))]
        std::env::consts::OS.as_bytes().hash(&mut h);
        std::env::consts::ARCH.as_bytes().hash(&mut h);
        wtime_aot::x64::store_rt::STORE_ABI_VERSION.hash(&mut h);
        let c = &self.inner.config;
        c.collector.map(|v| v as u8).hash(&mut h);
        c.gc_support.hash(&mut h);
        c.wasm_reference_types.hash(&mut h);
        c.wasm_function_references.hash(&mut h);
        c.wasm_gc.hash(&mut h);
        c.wasm_exceptions.hash(&mut h);
        c.wasm_threads.hash(&mut h);
        c.shared_memory.hash(&mut h);
        c.wasm_multi_memory.hash(&mut h);
        c.wasm_tail_call.hash(&mut h);
        c.wasm_branch_hinting.hash(&mut h);
        c.wasm_simd.hash(&mut h);
        c.wasm_relaxed_simd.hash(&mut h);
        c.wasm_memory64.hash(&mut h);
        // Older producers accepted the full backend profile even with features disabled.
        if self.validation_features() != wtime_aot::x64::module::x64_validate_features() {
            b"validated-feature-policy-v1".hash(&mut h);
        }
        c.consume_fuel.hash(&mut h);
        if c.consume_fuel {
            b"store-fuel-v2".hash(&mut h);
        }
        if c.debug_info {
            b"debug-info-v1".hash(&mut h);
        }
        if !c.wasm_custom_page_sizes {
            b"no-custom-page-sizes-v1".hash(&mut h);
        }
        if !c.wasm_custom_descriptors {
            b"no-custom-descriptors-v1".hash(&mut h);
        }
        if !c.wasm_stack_switching {
            b"no-stack-switching-v1".hash(&mut h);
        }
        if c.spectre_mitigations {
            b"spectre-mitigations-v1".hash(&mut h);
        }
        if !c.cross_module_inlines.is_empty() {
            b"cross-module-inlines-v1".hash(&mut h);
            (c.cross_module_inlines.len() as u32).hash(&mut h);
            for cm in &c.cross_module_inlines {
                cm.import_idx.hash(&mut h);
                cm.export_func_idx.hash(&mut h);
                (cm.wasm_body_module_bytes.len() as u64).hash(&mut h);
                wtime_aot::sha256::digest(&cm.wasm_body_module_bytes).hash(&mut h);
            }
        }
        match &c.module_version {
            ModuleVersionStrategy::WasmtimeVersion => {
                0u8.hash(&mut h);
            }
            ModuleVersionStrategy::Custom(s) => {
                1u8.hash(&mut h);
                s.as_bytes().hash(&mut h);
            }
            ModuleVersionStrategy::None => {
                2u8.hash(&mut h);
            }
        }
        h.finish()
    }

    /// Precompiles Wasm bytes into a serialized `wtime-aot-host` native image without loading it.
    pub fn precompile_module(&self, wasm: &[u8]) -> Result<Vec<u8>> {
        let so_bytes = crate::module::compile_wasm_so(
            self,
            wasm,
            crate::StoreContextRestore::Inline,
            &[],
            &crate::NativeOutlinePlan::default(),
        )?;
        Ok(crate::module::serialize_so_bytes(
            self,
            &so_bytes,
            Some(crate::bundle::sha256_digest(wasm)),
            self.inner.compile_isa_mask,
        ))
    }

    pub fn pooling_allocator_metrics(&self) -> Option<PoolingAllocatorMetrics> {
        self.inner.pool.as_ref().map(|pool| {
            let warm_memory_slots = pool
                .free_memories
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let warm_stack_slots = pool
                .free_stacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
                + pool
                    .free_cont_stacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len();
            PoolingAllocatorMetrics {
                active_stores: pool.active_stores.load(Ordering::Relaxed),
                active_instances: pool.active_instances.load(Ordering::Relaxed),
                active_memories: pool.active_memories.load(Ordering::Relaxed),
                active_tables: pool.active_tables.load(Ordering::Relaxed),
                active_stacks: pool.active_stacks.load(Ordering::Relaxed),
                warm_memory_slots,
                warm_stack_slots,
            }
        })
    }

    /// Acquires a guarded guest async fiber stack (`Config::async_stack_size`), enforcing
    /// `total_stacks` and reusing warm scrubbed stacks when this Engine uses
    /// `InstanceAllocationStrategy::Pooling`.
    pub(crate) fn acquire_fiber_stack(&self) -> Result<crate::fiber::PooledFiberStack> {
        self.acquire_fiber_stack_inner(
            crate::fiber::FiberStackKind::Async,
            self.inner.config.async_stack_size,
        )
    }

    /// Acquires a guarded `stack-switching` continuation fiber stack (`Config::cont_stack_size`),
    /// enforcing `total_stacks` and pooling continuation stacks separately from async stacks.
    pub(crate) fn acquire_cont_fiber_stack(&self) -> Result<crate::fiber::PooledFiberStack> {
        self.acquire_fiber_stack_inner(
            crate::fiber::FiberStackKind::Cont,
            self.inner.config.effective_cont_stack_size(),
        )
    }

    fn acquire_fiber_stack_inner(
        &self,
        kind: crate::fiber::FiberStackKind,
        req_bytes: usize,
    ) -> Result<crate::fiber::PooledFiberStack> {
        let Some(pool) = &self.inner.pool else {
            let stack = crate::fiber::FiberStack::allocate(req_bytes)?;
            return Ok(crate::fiber::PooledFiberStack::new(stack, None, kind));
        };
        EnginePool::try_acquire(&pool.active_stacks, pool.max_stacks, "stacks")?;
        let page = crate::memory::host_page_size();
        let min_usable = (64 * 1024).max(page * 4);
        let aligned_req = req_bytes.max(min_usable).saturating_add(page - 1) & !(page - 1);
        let stack = if let Some(warm) = pool.pop_warm_stack(kind, aligned_req) {
            warm
        } else {
            let slab_pool = match kind {
                crate::fiber::FiberStackKind::Async => &pool.async_slabs,
                crate::fiber::FiberStackKind::Cont => &pool.cont_slabs,
            };
            match slab_pool.acquire(aligned_req) {
                Ok(s) => s,
                Err(err) => {
                    pool.active_stacks.fetch_sub(1, Ordering::AcqRel);
                    return Err(err);
                }
            }
        };
        Ok(crate::fiber::PooledFiberStack::new(
            stack,
            Some(Arc::clone(pool)),
            kind,
        ))
    }

    /// Acquires a pooled Store slot (`total_gc_heaps`) if pooling is configured.
    pub(crate) fn acquire_store_slot(&self) -> Result<Option<PoolStoreGuard>> {
        let Some(pool) = &self.inner.pool else {
            return Ok(None);
        };
        EnginePool::try_acquire(&pool.active_stores, pool.max_stores, "stores")?;
        Ok(Some(PoolStoreGuard {
            pool: Arc::clone(pool),
        }))
    }

    /// Acquires a pooled core instance slot (`total_core_instances`) if pooling is configured.
    pub(crate) fn acquire_instance_slot(&self) -> Result<Option<PoolInstanceGuard>> {
        let Some(pool) = &self.inner.pool else {
            return Ok(None);
        };
        EnginePool::try_acquire(&pool.active_instances, pool.max_instances, "core instances")?;
        Ok(Some(PoolInstanceGuard {
            pool: Arc::clone(pool),
        }))
    }

    /// Acquires a pooled linear memory slot (`total_memories`) if pooling is configured.
    pub(crate) fn acquire_memory_slot(&self) -> Result<Option<PoolMemoryPermit>> {
        let Some(pool) = &self.inner.pool else {
            return Ok(None);
        };
        EnginePool::try_acquire(&pool.active_memories, pool.max_memories, "memories")?;
        Ok(Some(PoolMemoryPermit {
            pool: Arc::clone(pool),
        }))
    }

    /// Acquires a pooled table slot (`total_tables`) if pooling is configured.
    pub(crate) fn acquire_table_slot(&self) -> Result<Option<PoolTableGuard>> {
        let Some(pool) = &self.inner.pool else {
            return Ok(None);
        };
        EnginePool::try_acquire(&pool.active_tables, pool.max_tables, "tables")?;
        Ok(Some(PoolTableGuard {
            pool: Arc::clone(pool),
        }))
    }

    pub(crate) fn register_code_range(&self, range: RegisteredCodeRange) -> Result<usize> {
        crate::signal::register_global_code_range(range.code_start, range.code_end)
    }

    pub(crate) fn unregister_code_range(&self, slot: usize, _code_start: usize, _code_end: usize) {
        crate::signal::unregister_global_code_range(slot);
    }
}

pub(crate) struct PoolStoreGuard {
    pool: Arc<EnginePool>,
}

impl Drop for PoolStoreGuard {
    fn drop(&mut self) {
        self.pool.active_stores.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PoolInstanceGuard {
    pool: Arc<EnginePool>,
}

impl Drop for PoolInstanceGuard {
    fn drop(&mut self) {
        self.pool.active_instances.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PoolTableGuard {
    pool: Arc<EnginePool>,
}

impl Drop for PoolTableGuard {
    fn drop(&mut self) {
        self.pool.active_tables.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct PoolMemoryPermit {
    pub(crate) pool: Arc<EnginePool>,
}

impl PoolMemoryPermit {
    pub(crate) fn pop_warm(&self, reserve_bytes: usize) -> Option<PooledMemoryReservation> {
        self.pool.pop_warm_memory(reserve_bytes)
    }

    pub(crate) fn push_warm(&self, slot: PooledMemoryReservation) {
        self.pool.push_warm_memory(slot);
    }

    #[cfg(unix)]
    pub(crate) fn memory_keep_resident(&self) -> usize {
        self.pool.memory_keep_resident
    }

    pub(crate) fn has_warm_room(&self) -> bool {
        if self.pool.max_unused_warm_slots == 0 {
            return false;
        }
        let free = self
            .pool
            .free_memories
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        free.len() < self.pool.max_unused_warm_slots
    }
}

impl Drop for PoolMemoryPermit {
    fn drop(&mut self) {
        self.pool.active_memories.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct EpochStoreGuard {
    engine: Arc<EngineInner>,
    store_id: u64,
}

impl Drop for EpochStoreGuard {
    fn drop(&mut self) {
        let mut stores = self
            .engine
            .epoch_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = stores.iter().position(|e| e.store_id == self.store_id) {
            stores.swap_remove(pos);
        }
    }
}
