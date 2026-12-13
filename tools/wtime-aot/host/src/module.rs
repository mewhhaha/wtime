//! `Module`: compiles Wasm to `StoreCdylib` ELF64 `.so` (or deserializes precompiled `.so` bytes),
//! maps it zero-copy via `mmap` (or `dlopen` fallback), decodes `WTST0001` metadata, and registers
//! canonical types.

use std::collections::HashMap;
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(target_arch = "aarch64")]
use wtime_aot::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_so_with_layout_and_outline};
#[cfg(target_arch = "x86_64")]
use wtime_aot::x64::X64CompileOptions;
#[cfg(target_arch = "x86_64")]
use wtime_aot::x64::lower::TargetIsa;
use wtime_aot::x64::module::{GC_HDR_KIND_ARRAY, GC_HDR_KIND_STRUCT, X64Target};
use wtime_aot::x64::store_rt::{
    STORE_ABI_VERSION, STORE_CALLEE_SAFEPOINT_BIT, STORE_COMPACT_MAP_DESC, STORE_CONT_SUPPORT_BIT,
    STORE_HEADER_TABLE_BIT, StoreModuleMeta, decode_store_metadata, ty_to_code,
    val_type_to_machine_ty,
};

#[inline]
fn is_supported_store_abi(desc_version: u32) -> bool {
    const ALLOWED_CAPS: u32 = (STORE_COMPACT_MAP_DESC ^ STORE_ABI_VERSION)
        | STORE_HEADER_TABLE_BIT
        | STORE_CALLEE_SAFEPOINT_BIT
        | STORE_CONT_SUPPORT_BIT;
    (desc_version & !ALLOWED_CAPS) == STORE_ABI_VERSION
}

use crate::abi::{StoreModuleDesc, WtStoreExportTrampFn, WtStoreGetDescFn, WtStoreInitInstanceFn};
use crate::config::{Engine, OptLevel, RegisteredCodeRange};
use crate::error::{Error, Result};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::jit_arena::JitArenaLease as MmapRegion;
use crate::memory::host_page_size;
use crate::types::{
    ExportKind, ExportType, ExternType, FuncType, GlobalType, ImportType, MemoryType, ModuleExport,
    Mutability, TableType, TagType, ValType,
};

static NEXT_MODULE_ID: AtomicU64 = AtomicU64::new(1);

/// Legacy precompiled artifact envelope magic (`"WTMS0001"`, leading header before ELF `.so`).
const SERIALIZED_MAGIC_V1: [u8; 8] = *b"WTMS0001";
/// Page-aligned precompiled artifact envelope magic (`"WTMS0002"`, raw ELF64 `.so` at offset `0`
/// followed by a compact trailer so embedded/file-backed images map zero-copy via `mmap`).
const SERIALIZED_MAGIC_V2: [u8; 8] = *b"WTMS0002";
/// Page-aligned precompiled artifact envelope magic (`"WTMS0003"`, raw ELF64 `.so` at offset `0`
/// followed by `ver`, `required_isa: u32`, `ver_len: u32`, `so_len: u64`, magic) so baseline-ISA
/// artifacts load on any host supporting a superset of `required_isa` while rejecting missing CPU
/// features before execution.
const SERIALIZED_MAGIC_V3: [u8; 8] = *b"WTMS0003";
/// Optional tagged suffix appended after `engine_version_bytes(engine)` inside the `WTMS0003` /
/// `WTMS0002` / `WTMS0001` version slice to bind a serialized `Module` to the exact SHA-256 digest
/// of its source core WebAssembly binary.
const SERIALIZED_SOURCE_SHA_TAG: [u8; 8] = *b"\0WTSRC32";
/// Byte length of the optional source-Wasm SHA-256 extension (`tag(8) + sha256(32)`).
const SERIALIZED_SOURCE_SHA_EXT_LEN: usize = 8 + 32;
/// Maximum allowed byte length of the `ver` field in a `WTMS0001` / `WTMS0002` / `WTMS0003`
/// envelope (1024-byte engine version prefix + optional 40-byte source-Wasm SHA-256 suffix).
pub(crate) const MAX_SERIALIZED_MODULE_VER_LEN: usize = 1024 + SERIALIZED_SOURCE_SHA_EXT_LEN;

#[cfg(target_arch = "x86_64")]
pub(crate) const X64_ISA_ABM_BMI1: u32 = 1 << 0;
#[cfg(target_arch = "x86_64")]
pub(crate) const X64_ISA_BMI2: u32 = 1 << 1;
#[cfg(target_arch = "x86_64")]
pub(crate) const X64_ISA_AVX2: u32 = 1 << 2;
#[cfg(target_arch = "x86_64")]
pub(crate) const X64_ISA_AVX512: u32 = 1 << 3;

pub(crate) enum SoMapping {
    Mmap {
        region: MmapRegion,
        /// Reported byte length for `Module::image_range()` (matches serialized artifact length
        /// when loaded via `deserialize*`, or `map_len` for in-memory compiled modules).
        image_len: usize,
        /// Optional file range holding the raw ELF64 `.so` bytes (`(file, so_file_offset, so_len)`)
        /// so `Module::serialize()` works without retaining a duplicate heap `Vec<u8>`.
        backing: Option<(Arc<File>, u64, usize)>,
    },
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    Dlopen {
        dl_handle: *mut libc::c_void,
        /// Optional temp file path if `memfd_create` was unavailable.
        temp_path: Option<std::path::PathBuf>,
        backing: Option<(Arc<File>, u64, usize)>,
    },
}

pub(crate) struct LoadedSo {
    code_slot: usize,
    mapping: SoMapping,
    pub(crate) desc: StoreModuleDesc,
    pub(crate) engine: Engine,
}

impl LoadedSo {
    fn backing(&self) -> Option<&(Arc<File>, u64, usize)> {
        match &self.mapping {
            SoMapping::Mmap { backing, .. } => backing.as_ref(),
            #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
            SoMapping::Dlopen { backing, .. } => backing.as_ref(),
        }
    }
}

// SAFETY: Loaded ELF `.so` code and `.rodata` are immutable once mapped; unmap/`dlclose` runs on final drop.
unsafe impl Send for LoadedSo {}
unsafe impl Sync for LoadedSo {}

impl Drop for LoadedSo {
    fn drop(&mut self) {
        self.engine
            .unregister_code_range(self.code_slot, self.desc.code_start, self.desc.code_end);
        match &mut self.mapping {
            // The region is released after the code range is unregistered.
            SoMapping::Mmap { .. } => {}
            #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
            SoMapping::Dlopen {
                dl_handle,
                temp_path,
                ..
            } => {
                if !dl_handle.is_null() {
                    // SAFETY: `dl_handle` was opened by `libc::dlopen` and no live `Store` retains a
                    // reference because every `Instance` holds an `Arc<ModuleInner>`.
                    unsafe {
                        let _ = libc::dlclose(*dl_handle);
                    }
                }
                if let Some(path) = temp_path {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

struct OwnedElf {
    bytes: Arc<Vec<u8>>,
    range: Range<usize>,
}

impl From<Vec<u8>> for OwnedElf {
    fn from(bytes: Vec<u8>) -> Self {
        let range = 0..bytes.len();
        Self {
            bytes: Arc::new(bytes),
            range,
        }
    }
}

/// Sorted compiled native function symbol record used for backtraces and `perf` maps.
#[derive(Clone, Debug)]
pub(crate) struct CompiledFuncSym {
    pub(crate) start_addr: usize,
    pub(crate) end_addr: usize,
    pub(crate) func_index: u32,
    pub(crate) name: Option<String>,
}

pub(crate) struct ModuleInner {
    pub(crate) id: u64,
    fingerprint: OnceLock<[u8; 32]>,
    symtab: OnceLock<Vec<CompiledFuncSym>>,
    pub(crate) engine: Engine,
    pub(crate) so: LoadedSo,
    /// Retained raw ELF64 `.so` image for in-memory compiled modules (`None` for file-backed
    /// deserialized modules, which read from `LoadedSo::backing` on demand in `Module::serialize`).
    so_bytes: Option<OwnedElf>,
    /// Optional SHA-256 digest of the source core WebAssembly binary this module was compiled from.
    source_wasm_sha256: Option<[u8; 32]>,
    /// Optional target ISA bitmask required to execute this module's native code.
    required_isa: u32,
    pub(crate) meta: StoreModuleMeta,
    pub(crate) tail_arg_slots: usize,
    /// Maps module-local `type_idx` -> global `Engine` canonical type ID.
    pub(crate) local_type_to_global_canon: Box<[u32]>,
    /// Maps module-local `canon_id` (`0..meta.n_local_canon`) -> global `Engine` canonical type ID.
    pub(crate) local_canon_to_global: Box<[u32]>,
    /// Pointed to directly by `Ctx + OFF_STORE_CANON_MAP` (length `2 * n_local_canon`):
    /// - `[0 .. n_local_canon]`: global canonical type IDs
    /// - `[n_local_canon .. 2 * n_local_canon]`: pre-shifted GC header words `(global_cid << 3) | kind_bits`
    pub(crate) local_canon_table: Box<[u32]>,
    /// Maps `(param_ty_codes, result_ty_codes)` -> index into `desc.host_tramp_table`.
    pub(crate) host_tramp_by_sig: HashMap<(Vec<u8>, Vec<u8>), usize>,
    /// Maps `(param_ty_codes, result_ty_codes)` -> index into `desc.export_tramp_table`.
    pub(crate) export_tramp_by_sig: HashMap<(Vec<u8>, Vec<u8>), usize>,
    /// Cached `canon_id -> host_tramp_idx` lookup avoiding repeated signature vector allocations.
    host_tramp_by_canon: std::sync::RwLock<HashMap<u32, Option<usize>>>,
    /// Cached `canon_id -> export_tramp_idx` lookup avoiding repeated signature vector allocations.
    export_tramp_by_canon: std::sync::RwLock<HashMap<u32, Option<usize>>>,
    /// Pre-materialized imports in exact Wasm declaration order.
    pub(crate) imports_cache: Vec<(String, String, ExternType)>,
}

/// Function index descriptor yielded by [`Module::functions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModuleFuncIndex(pub u32);

impl ModuleFuncIndex {
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

/// Native function entry yielded by [`Module::functions`].
#[derive(Clone, Debug)]
pub struct ModuleFunction {
    pub index: ModuleFuncIndex,
    pub name: Option<String>,
    pub offset: usize,
    pub len: usize,
}

/// Compiled WebAssembly module backed by a native `StoreCdylib` ELF64 `.so`.
#[derive(Clone)]
pub struct Module {
    pub(crate) inner: Arc<ModuleInner>,
}

impl std::fmt::Debug for Module {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Module")
            .field("id", &self.inner.id)
            .finish()
    }
}

impl Module {
    pub fn same(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.inner, &b.inner)
    }

    /// Returns a deterministic SHA-256 fingerprint of this compiled module's metadata,
    /// ABI version, target architecture, and native code image.
    pub fn fingerprint(&self) -> [u8; 32] {
        *self.inner.fingerprint.get_or_init(|| {
            use sha2::{Digest, Sha256};
            let so = &self.inner.so;
            // SAFETY: ModuleInner owns the immutable mapping for this entire call.
            let meta_slice =
                unsafe { std::slice::from_raw_parts(so.desc.metadata_ptr, so.desc.metadata_len) };
            let mut h = Sha256::new();
            h.update(b"WTMODFP1");
            h.update(STORE_ABI_VERSION.to_le_bytes());
            let arch = std::env::consts::ARCH.as_bytes();
            h.update((arch.len() as u32).to_le_bytes());
            h.update(arch);
            let code_len = so.desc.code_end.saturating_sub(so.desc.code_start);
            h.update((code_len as u64).to_le_bytes());
            if so.desc.code_start != 0 && code_len > 0 {
                // SAFETY: `code_start..code_end` is the immutable RX `.text` segment of `so`.
                let text = unsafe {
                    std::slice::from_raw_parts(so.desc.code_start as *const u8, code_len)
                };
                if text.len() <= 65536 {
                    h.update(text);
                } else {
                    const SAMPLE: usize = 16384;
                    let mid = (text.len() - SAMPLE) / 2;
                    h.update(&text[..SAMPLE]);
                    h.update(&text[mid..mid + SAMPLE]);
                    h.update(&text[text.len() - SAMPLE..]);
                }
            }
            h.update((meta_slice.len() as u64).to_le_bytes());
            h.update(meta_slice);
            h.finalize().into()
        })
    }

    /// Validates Wasm binary bytes against the Engine's feature set without compiling.
    pub fn validate(engine: &Engine, wasm_bytes: impl AsRef<[u8]>) -> Result<()> {
        let bytes = wasm_bytes.as_ref();
        let mut limits = wtime_aot::x64::module::x64_validate_limits();
        if engine.config().parallel_compilation && bytes.len() >= 256 * 1024 {
            limits.compile_threads = std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, 16);
        }
        let module = wtime_validate::validate(bytes, &engine.validation_features(), &limits)
            .map_err(|e| Error::msg(format!("wasm validation failed: {e}")))?;
        if !engine.config().wasm_branch_hinting
            && module
                .decoded()
                .customs
                .iter()
                .any(|s| s.name == "metadata.code.branch_hint")
        {
            return Err(Error::msg("branch hinting is disabled"));
        }
        Ok(())
    }

    /// Compiles Wasm binary bytes into a native `StoreCdylib` module and loads it.
    pub fn new(engine: &Engine, wasm_bytes: impl AsRef<[u8]>) -> Result<Self> {
        Self::new_with_store_context_restore(engine, wasm_bytes, crate::StoreContextRestore::Inline)
    }

    /// Compiles this module with the selected x86-64 Store context restore policy.
    /// Other architectures use their usual lowering. Both policies share the native
    /// execution ABI; embedders caching compilation results should key on the policy.
    pub fn new_with_store_context_restore(
        engine: &Engine,
        wasm_bytes: impl AsRef<[u8]>,
        policy: crate::StoreContextRestore,
    ) -> Result<Self> {
        Self::new_with_store_context_restore_and_layout(engine, wasm_bytes, policy, &[])
    }

    /// Places the listed defined functions and their local read-only data first on x86-64.
    /// Ordinals start at zero after imports. Unlisted functions retain their relative
    /// order. An empty list preserves the default layout on every supported target.
    pub fn new_with_store_context_restore_and_layout(
        engine: &Engine,
        wasm_bytes: impl AsRef<[u8]>,
        policy: crate::StoreContextRestore,
        defined_order: &[u32],
    ) -> Result<Self> {
        Self::new_with_store_context_restore_layout_and_outline(
            engine,
            wasm_bytes.as_ref(),
            policy,
            defined_order,
            &crate::NativeOutlinePlan::default(),
        )
    }

    /// Apply checked machine-code sharing to the supplied program only.
    /// Embedders that cache final images must key on the input plan as well as
    /// compiler version, ISA, Wasm bytes, context policy and placement.
    pub fn new_with_store_context_restore_layout_and_outline(
        engine: &Engine,
        wasm_bytes: &[u8],
        policy: crate::StoreContextRestore,
        defined_order: &[u32],
        outline: &crate::NativeOutlinePlan,
    ) -> Result<Self> {
        if !engine.config().compiler_enabled {
            return Err(Error::msg(
                "cannot compile Wasm module: compiler is disabled on this Engine",
            ));
        }
        if outline.is_empty()
            && let Some(cache_dir) = engine.config().artifact_cache_dir.as_deref()
        {
            return crate::cache::load_or_compile(
                engine,
                cache_dir,
                wasm_bytes,
                policy,
                defined_order,
            );
        }
        let so_bytes = compile_wasm_so(engine, wasm_bytes, policy, defined_order, outline)?;
        let source_sha = crate::bundle::sha256_digest(wasm_bytes);
        check_host_supports_isa(engine.inner.compile_isa_mask)?;
        // SAFETY: the trusted compiler just produced this image for this Engine and host ISA
        // compatibility was checked above.
        unsafe {
            Self::from_so_bytes_with_source_sha_and_isa(
                engine,
                so_bytes,
                Some(source_sha),
                engine.inner.compile_isa_mask,
            )
        }
    }

    /// Compile and return exact linked file ranges for profiling. An absent
    /// plan records ranges using normal layout. Store the receipt with the
    /// matching native image when profiling later in another process.
    /// On Linux and macOS x86-64 and AArch64, selected entry fragments precede unselected
    /// definitions in the supplied function order, with cold fragments at the end.
    /// This build bypasses cached function bodies because they lack block labels.
    /// Include the startup plan in any final image cache key.
    pub fn new_with_store_startup_layout(
        engine: &Engine,
        wasm: &[u8],
        policy: crate::StoreContextRestore,
        defined_order: &[u32],
        outline: &crate::NativeOutlinePlan,
        startup: Option<&crate::NativeStartupPlan>,
    ) -> Result<(Self, crate::NativeStartupLayout)> {
        if !engine.config().compiler_enabled {
            return Err(Error::msg(
                "cannot compile Wasm module: compiler is disabled on this Engine",
            ));
        }
        Self::validate(engine, wasm)?;
        #[cfg(all(
            any(target_os = "linux", target_os = "macos", target_os = "windows"),
            target_arch = "x86_64"
        ))]
        {
            let opts = x64_store_options(engine, policy);
            let (bytes, ranges) = wtime_aot::x64::compile_wasm_to_x64_so_with_startup_layout(
                wasm,
                &opts,
                defined_order,
                outline,
                startup,
            )
            .map_err(|e| Error::msg(format!("wtime-aot x64 layout failed: {e}")))?;
            let source_sha = crate::bundle::sha256_digest(wasm);
            check_host_supports_isa(engine.inner.compile_isa_mask)?;
            // SAFETY: the trusted compiler just produced this image for this Engine and host ISA
            // compatibility was checked above.
            Ok((
                unsafe {
                    Self::from_so_bytes_with_source_sha_and_isa(
                        engine,
                        bytes,
                        Some(source_sha),
                        engine.inner.compile_isa_mask,
                    )?
                },
                ranges,
            ))
        }
        #[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
        {
            let opts = aarch64_store_options(engine, policy);
            let (bytes, ranges) =
                wtime_aot::aarch64::compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
                    wasm,
                    &opts,
                    defined_order,
                    outline,
                    startup,
                )
                .map_err(|e| Error::msg(format!("wtime-aot aarch64 layout failed: {e}")))?;
            let source_sha = crate::bundle::sha256_digest(wasm);
            check_host_supports_isa(engine.inner.compile_isa_mask)?;
            // SAFETY: the trusted compiler just produced this image for this Engine.
            Ok((
                unsafe {
                    Self::from_so_bytes_with_source_sha_and_isa(
                        engine,
                        bytes,
                        Some(source_sha),
                        engine.inner.compile_isa_mask,
                    )?
                },
                ranges,
            ))
        }
        #[cfg(not(any(
            all(
                any(target_os = "linux", target_os = "macos", target_os = "windows"),
                target_arch = "x86_64"
            ),
            all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64")
        )))]
        {
            let _ = (wasm, policy, defined_order, outline, startup);
            Err(Error::msg(
                "native startup layout requires x86-64 (Linux/macOS/Windows) or AArch64 (Linux/macOS)",
            ))
        }
    }

    /// Loads a raw `StoreCdylib` ELF64 `.so` image into `engine`.
    ///
    /// # Safety
    /// The caller must guarantee these bytes are a trusted `wtime-aot` `StoreCdylib`
    /// ELF image compiled for this Engine's ABI, target and enabled features.
    ///
    /// ```compile_fail,E0133
    /// use wtime_aot_host::{Engine, Module};
    /// fn load(engine: &Engine, bytes: Vec<u8>) {
    ///     let _ = Module::from_so_bytes(engine, bytes);
    /// }
    /// ```
    pub unsafe fn from_so_bytes(engine: &Engine, so_bytes: Vec<u8>) -> Result<Self> {
        unsafe {
            Self::from_so_bytes_with_source_sha_and_isa(engine, so_bytes, None, host_isa_mask())
        }
    }

    pub(crate) unsafe fn from_so_bytes_with_source_sha_and_isa(
        engine: &Engine,
        so_bytes: Vec<u8>,
        source_wasm_sha256: Option<[u8; 32]>,
        required_isa: u32,
    ) -> Result<Self> {
        let so = load_so_from_slice(engine, &so_bytes, None, None)?;
        Self::from_loaded_so(
            engine,
            so,
            Some(so_bytes.into()),
            source_wasm_sha256,
            required_isa,
        )
    }

    fn from_loaded_so(
        engine: &Engine,
        so: LoadedSo,
        so_bytes: Option<OwnedElf>,
        source_wasm_sha256: Option<[u8; 32]>,
        required_isa: u32,
    ) -> Result<Self> {
        // SAFETY: `metadata_ptr..metadata_ptr + metadata_len` lives inside the loaded ELF `.rodata`.
        let meta_slice =
            unsafe { std::slice::from_raw_parts(so.desc.metadata_ptr, so.desc.metadata_len) };
        let meta = decode_store_metadata(meta_slice)
            .map_err(|e| Error::msg(format!("StoreCdylib metadata decode failed: {e}")))?;
        if meta.abi_version != STORE_ABI_VERSION {
            return Err(Error::msg(format!(
                "StoreCdylib ABI version mismatch: got {}, expected {STORE_ABI_VERSION}",
                meta.abi_version
            )));
        }

        if meta.uses_continuations && !engine.config().wasm_stack_switching {
            return Err(Error::msg(
                "Wasm stack-switching continuations are disabled on this Engine",
            ));
        }

        if let crate::InstanceAllocationStrategy::Pooling(pool) =
            &engine.config().allocation_strategy
        {
            pool.check_module_limits(&meta)?;
        }

        // Older native Store artifacts could have treated this reserved export as
        // ordinary Wasm memory. Apply the same role check on deserialization.
        if meta
            .exported_mems
            .iter()
            .any(|(name, _)| wtime_aot::x64::module::is_host_rw_export_name(name))
        {
            return Err(Error::msg("squid:host_rw requires a cdylib"));
        }

        // Register module's iso-recursive type groups into the Engine's global `CanonicalTypeRegistry`.
        let local_type_to_global_canon: Box<[u32]> = {
            let mut reg = engine
                .inner
                .types
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let out = reg
                .register_groups(&meta.raw_type_groups)?
                .into_boxed_slice();
            engine.inner.publish_types_snapshot(&reg);
            out
        };

        let n_local = meta.n_local_canon as usize;
        let mut local_canon_to_global = vec![0u32; n_local];
        for (ti, &local_cid) in meta.type_canon.iter().enumerate() {
            if (local_cid as usize) < local_canon_to_global.len() {
                local_canon_to_global[local_cid as usize] = local_type_to_global_canon[ti];
            }
        }
        let mut local_canon_table = vec![0u32; n_local * 2];
        local_canon_table[..n_local].copy_from_slice(&local_canon_to_global);
        {
            let types_snap = engine
                .inner
                .types_snapshot
                .read()
                .unwrap_or_else(|e| e.into_inner());
            for (local_cid, &global_cid) in local_canon_to_global.iter().enumerate() {
                let kind_bits = match types_snap
                    .get(global_cid as usize)
                    .map(|info| &info.composite)
                {
                    Some(crate::types::CanonComposite::Struct { .. }) => GC_HDR_KIND_STRUCT,
                    Some(crate::types::CanonComposite::Array { .. }) => GC_HDR_KIND_ARRAY,
                    _ => 0,
                };
                local_canon_table[n_local + local_cid] = (global_cid << 3) | kind_bits;
            }
        }
        let local_canon_to_global = local_canon_to_global.into_boxed_slice();
        let local_canon_table = local_canon_table.into_boxed_slice();

        let mut host_tramp_by_sig = HashMap::with_capacity(meta.host_tramp_sigs.len());
        for (i, sig) in meta.host_tramp_sigs.iter().enumerate() {
            host_tramp_by_sig.insert(sig.clone(), i);
        }
        let mut export_tramp_by_sig = HashMap::with_capacity(meta.export_tramp_sigs.len());
        for (i, sig) in meta.export_tramp_sigs.iter().enumerate() {
            export_tramp_by_sig.insert(sig.clone(), i);
        }

        // Pre-materialize imports in exact Wasm declaration order.
        let mut imports_cache = Vec::with_capacity(meta.import_order.len());
        for &(kind, idx) in &meta.import_order {
            let idx = idx as usize;
            match kind {
                0 => {
                    let (ref m, ref n, ti) = meta.imported_funcs[idx];
                    let gcid = local_type_to_global_canon[ti as usize];
                    let ft = FuncType::from_canon(Arc::clone(&engine.inner), gcid);
                    imports_cache.push((m.clone(), n.clone(), ExternType::Func(ft)));
                }
                1 => {
                    let (ref m, ref n, tt) = meta.imported_tables[idx];
                    let table_ty =
                        TableType::from_module_wasm(&engine.inner, tt, &local_type_to_global_canon);
                    imports_cache.push((m.clone(), n.clone(), ExternType::Table(table_ty)));
                }
                2 => {
                    let (ref m, ref n, min_p, _eff_max, declared_max, is64, shared) =
                        meta.imported_mems[idx];
                    let ps_log2 = meta.mem_page_size_log2(idx);
                    let mem_ty = MemoryType::from_raw(min_p, declared_max, is64, shared, ps_log2);
                    imports_cache.push((m.clone(), n.clone(), ExternType::Memory(mem_ty)));
                }
                3 => {
                    let (ref m, ref n, vt, mutable, _off) = meta.imported_globals[idx];
                    let content =
                        ValType::from_module_wasm(&engine.inner, vt, &local_type_to_global_canon);
                    let gt = GlobalType::new(
                        content,
                        if mutable {
                            Mutability::Var
                        } else {
                            Mutability::Const
                        },
                    );
                    imports_cache.push((m.clone(), n.clone(), ExternType::Global(gt)));
                }
                4 => {
                    let (ref m, ref n, ti) = meta.imported_tags[idx];
                    let gcid = local_type_to_global_canon[ti as usize];
                    let ft = FuncType::from_canon(Arc::clone(&engine.inner), gcid);
                    imports_cache.push((m.clone(), n.clone(), ExternType::Tag(TagType::new(ft))));
                }
                other => {
                    return Err(Error::msg(format!(
                        "StoreCdylib metadata: invalid import_order kind {other}"
                    )));
                }
            }
        }

        let id = NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed);
        // Both native ABIs have at least six integer and eight FP argument registers.
        // Beyond the first six parameters, one 16-byte slot covers any scalar or v128,
        // including alignment padding for mixed signatures.
        let tail_arg_slots = meta
            .raw_type_groups
            .iter()
            .flat_map(|g| &g.types)
            .filter_map(|ty| match &ty.composite {
                wtime_types::CompositeType::Func(f) => Some(f.params.len().saturating_sub(6)),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let inner = Arc::new(ModuleInner {
            tail_arg_slots,
            id,
            fingerprint: OnceLock::new(),
            symtab: OnceLock::new(),
            engine: engine.clone(),
            so,
            so_bytes,
            source_wasm_sha256,
            required_isa,
            meta,
            local_type_to_global_canon,
            local_canon_to_global,
            local_canon_table,
            host_tramp_by_sig,
            export_tramp_by_sig,
            host_tramp_by_canon: std::sync::RwLock::new(HashMap::new()),
            export_tramp_by_canon: std::sync::RwLock::new(HashMap::new()),
            imports_cache,
        });
        inner
            .engine
            .inner
            .types
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .previous_module = Arc::downgrade(&inner);
        if engine.config().profiler_perf_map {
            write_perf_map_entries(&inner);
        }
        if engine.config().profiler_jitdump {
            write_jitdump_entries(&inner);
        }
        Ok(Self { inner })
    }

    /// Returns the SHA-256 digest of the source core WebAssembly binary this module was compiled
    /// from, if recorded.
    ///
    /// Populated for modules compiled via [`Module::new`] (including artifact cache hits) and
    /// preserved across [`Module::serialize`] / [`Module::deserialize`]. Returns `None` for
    /// modules loaded from raw `.so` bytes via [`Module::from_so_bytes`] or legacy serialized
    /// artifacts without a source digest record.
    pub fn source_wasm_sha256(&self) -> Option<[u8; 32]> {
        self.inner.source_wasm_sha256
    }

    /// Serializes this compiled module into a self-contained precompiled binary artifact.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        if let Some(ref bytes) = self.inner.so_bytes {
            return Ok(serialize_so_bytes(
                &self.inner.engine,
                &bytes.bytes[bytes.range.clone()],
                self.inner.source_wasm_sha256,
                self.inner.required_isa,
            ));
        }
        if let Some((file, offset, len)) = self.inner.so.backing() {
            let mut buf = vec![0u8; *len];
            file_read_exact_at(file, &mut buf, *offset)?;
            return Ok(serialize_so_bytes(
                &self.inner.engine,
                &buf,
                self.inner.source_wasm_sha256,
                self.inner.required_isa,
            ));
        }
        Err(Error::msg(
            "cannot serialize module: backing image unavailable",
        ))
    }

    /// Deserializes a precompiled artifact produced by `Module::serialize`.
    ///
    /// # Safety
    ///
    /// The caller guarantees `bytes` contains a trusted native `StoreCdylib` image produced by
    /// a compatible version of `wtime-aot-host`.
    pub unsafe fn deserialize(engine: &Engine, bytes: impl AsRef<[u8]>) -> Result<Self> {
        let bytes = bytes.as_ref();
        // Fast path: if `bytes` is a page-aligned static slice mapped read-only from `/proc/self/exe`
        // (e.g. `include_bytes!` embedded precompiled modules), map directly from the executable file
        // with zero heap copy and zero `/dev/shm` tmpfs duplication.
        #[cfg(target_os = "linux")]
        if let Some((exe_file, file_offset)) = locate_in_proc_self_exe(bytes) {
            return unsafe {
                Self::deserialize_open_file_range(engine, exe_file, file_offset, bytes.len())
            };
        }
        let (so_rel_off, so_len, source_sha, required_isa) =
            parse_serialized_envelope_slice(engine, bytes)?;
        let so_slice = &bytes[so_rel_off..so_rel_off + so_len];
        let so = load_so_from_slice(engine, so_slice, None, Some(bytes.len()))?;
        Self::from_loaded_so(
            engine,
            so,
            Some(so_slice.to_vec().into()),
            source_sha,
            required_isa,
        )
    }

    /// Deserializes a subrange of an immutable owned artifact. The module retains
    /// the same allocation for later serialization.
    ///
    /// # Safety
    /// The selected bytes must satisfy the native code trust contract of `deserialize`.
    pub unsafe fn deserialize_shared(
        engine: &Engine,
        bytes: Arc<Vec<u8>>,
        range: Range<usize>,
    ) -> Result<Self> {
        let artifact = bytes
            .get(range.clone())
            .ok_or_else(|| Error::msg("invalid module range"))?;
        let (offset, len, source_sha, required_isa) =
            parse_serialized_envelope_slice(engine, artifact)?;
        let so = load_so_from_slice(
            engine,
            &artifact[offset..offset + len],
            None,
            Some(artifact.len()),
        )?;
        let start = range.start + offset;
        Self::from_loaded_so(
            engine,
            so,
            Some(OwnedElf {
                bytes,
                range: start..start + len,
            }),
            source_sha,
            required_isa,
        )
    }

    /// Deserializes a precompiled artifact from an open file.
    ///
    /// # Safety
    ///
    /// Same trust contract as `Module::deserialize`.
    pub unsafe fn deserialize_open_file(engine: &Engine, mut file: File) -> Result<Self> {
        #[cfg(any(unix, windows))]
        {
            let file_len = file.metadata()?.len();
            if file_len == 0 {
                return Err(Error::msg("invalid serialized wtime-aot-host module magic"));
            }
            if let Ok(len) = usize::try_from(file_len) {
                return unsafe {
                    Self::deserialize_open_file_range(engine, Arc::new(file), 0, len)
                };
            }
        }
        file.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        unsafe { Self::deserialize(engine, buf) }
    }

    /// Deserializes a precompiled artifact from `[offset..offset+len]` of an open file.
    ///
    /// # Safety
    ///
    /// Same trust contract as `Module::deserialize`.
    pub unsafe fn deserialize_open_file_range(
        engine: &Engine,
        file: impl Into<Arc<File>>,
        offset: u64,
        len: usize,
    ) -> Result<Self> {
        let file: Arc<File> = file.into();
        let page_size = host_page_size();
        if !offset.is_multiple_of(page_size as u64) {
            return Err(Error::msg(
                "deserialize_open_file_range offset is not page-aligned",
            ));
        }
        if len == 0 {
            return Err(Error::msg("deserialize_open_file_range length is zero"));
        }
        let file_len = file.metadata()?.len();
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| Error::msg("deserialize_open_file_range offset overflow"))?;
        if end > file_len {
            return Err(Error::msg(
                "deserialize_open_file_range range exceeds file size",
            ));
        }
        let (so_rel_off, so_len, source_sha, required_isa) =
            parse_serialized_envelope_file(engine, &file, offset, len)?;
        let so_file_offset = offset
            .checked_add(so_rel_off as u64)
            .ok_or_else(|| Error::msg("serialized module payload offset overflow"))?;
        // Zero-copy direct `mmap` path when the ELF payload starts on a host page boundary
        // (always true for `WTMS0002` / `WTMS0003`, where `so_rel_off == 0`).
        #[cfg(target_os = "linux")]
        if so_file_offset.is_multiple_of(page_size as u64) {
            let so =
                load_so_mmap_file(engine, Arc::clone(&file), so_file_offset, so_len, Some(len))?;
            return Self::from_loaded_so(engine, so, None, source_sha, required_isa);
        }
        // Fallback (e.g. legacy `WTMS0001` whose payload starts after a variable-length header):
        // map via temporary buffer without retaining `so_bytes` because `file` backs `serialize()`.
        let mut buf = vec![0u8; so_len];
        file_read_exact_at(&file, &mut buf, so_file_offset)?;
        let so = load_so_from_slice(
            engine,
            &buf,
            Some((file, so_file_offset, so_len)),
            Some(len),
        )?;
        Self::from_loaded_so(engine, so, None, source_sha, required_isa)
    }

    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    pub fn imports(&self) -> impl ExactSizeIterator<Item = ImportType<'_>> + '_ {
        self.inner
            .imports_cache
            .iter()
            .map(|(m, n, ty)| ImportType {
                module: m.as_str(),
                name: n.as_str(),
                ty: ty.clone(),
            })
    }

    pub fn exports(&self) -> impl ExactSizeIterator<Item = ExportType<'_>> + '_ {
        let meta = &self.inner.meta;
        (0..meta.export_count()).map(|ordinal| {
            let (kind, i, name) = meta.export_at(ordinal).unwrap();
            ExportType {
                name,
                ty: self.export_type(kind, i),
            }
        })
    }

    fn export_type(&self, kind: ExportKind, i: usize) -> ExternType {
        let meta = &self.inner.meta;
        let engine = &self.inner.engine.inner;
        let ids = &self.inner.local_type_to_global_canon;
        let func = |ty: u32| FuncType::from_canon(Arc::clone(engine), ids[ty as usize]);
        match kind {
            ExportKind::Func => {
                let (_, f, _) = meta.exported_funcs[i];
                ExternType::Func(func(meta.func_type_idx[f as usize]))
            }
            ExportKind::Global => {
                let (_, _, vt, mutable, _) = meta.exported_globals[i];
                let content = ValType::from_module_wasm(engine, vt, ids);
                ExternType::Global(GlobalType::new(
                    content,
                    if mutable {
                        Mutability::Var
                    } else {
                        Mutability::Const
                    },
                ))
            }
            ExportKind::Memory => {
                let mi = meta.exported_mems[i].1 as usize;
                let ps_log2 = meta.mem_page_size_log2(mi);
                let ty = if let Some((_, _, min, _, max, is64, shared)) = meta.imported_mems.get(mi)
                {
                    MemoryType::from_raw(*min, *max, *is64, *shared, ps_log2)
                } else {
                    let (_, min, _, max, is64, shared) =
                        meta.defined_mems[mi - meta.imported_mems.len()];
                    MemoryType::from_raw(min, max, is64, shared, ps_log2)
                };
                ExternType::Memory(ty)
            }
            ExportKind::Table => {
                let ti = meta.exported_tables[i].1 as usize;
                let raw = if let Some((_, _, tt)) = meta.imported_tables.get(ti) {
                    *tt
                } else {
                    meta.defined_tables[ti - meta.imported_tables.len()].6
                };
                ExternType::Table(TableType::from_module_wasm(engine, raw, ids))
            }
            ExportKind::Tag => {
                let tag = meta.exported_tags[i].1 as usize;
                let ti = if let Some((_, _, ti)) = meta.imported_tags.get(tag) {
                    *ti
                } else {
                    meta.defined_tags[tag - meta.imported_tags.len()].1
                };
                ExternType::Tag(TagType::new(func(ti)))
            }
        }
    }

    pub fn get_export(&self, name: &str) -> Option<ExternType> {
        let export = self.get_export_index(name)?;
        Some(self.export_type(export.kind, export.index))
    }

    pub fn get_export_index(&self, name: &str) -> Option<ModuleExport> {
        let meta = &self.inner.meta;
        let pos = meta
            .exports_by_name
            .binary_search_by(|&i| meta.export_at(i as usize).unwrap().2.cmp(name))
            .ok()?;
        let (kind, index, _) = meta.export_at(meta.exports_by_name[pos] as usize)?;
        Some(ModuleExport {
            module_id: self.inner.id,
            kind,
            index,
        })
    }

    pub fn image_range(&self) -> std::ops::Range<*const u8> {
        match &self.inner.so.mapping {
            SoMapping::Mmap {
                region, image_len, ..
            } if !region.base().is_null() && *image_len > 0 => {
                let start = region.base().cast_const();
                // SAFETY: `start..start.wrapping_add(image_len)` describes the module's mapped image span.
                let end = start.wrapping_add(*image_len);
                start..end
            }
            _ => {
                (self.inner.so.desc.code_start as *const u8)
                    ..(self.inner.so.desc.code_end as *const u8)
            }
        }
    }

    pub fn text(&self) -> &[u8] {
        let start = self.inner.so.desc.code_start;
        let end = self.inner.so.desc.code_end;
        if start == 0 || end <= start {
            return &[];
        }
        // SAFETY: `code_start..code_end` is the immutable RX `.text` segment of the loaded `.so`.
        unsafe { std::slice::from_raw_parts(start as *const u8, end - start) }
    }

    /// Entry points and distances to the next physical entry point. For
    /// split functions the startup build receipt identifies cold fragments
    /// and the precise lengths of both regions.
    pub fn functions(&self) -> impl ExactSizeIterator<Item = ModuleFunction> + '_ {
        let n_imp = self.inner.meta.n_imports;
        let n_defs = self.inner.meta.n_defs as usize;
        let base = self.inner.so.desc.code_start;
        let end = self.inner.so.desc.code_end;
        let addrs: Vec<usize> = (0..n_defs).map(|i| self.def_fn_ptr(i) as usize).collect();
        let mut physical = addrs.clone();
        if !physical.is_sorted() {
            physical.sort_unstable();
        }
        let mut out = Vec::with_capacity(n_defs);
        for (i, &start) in addrs.iter().enumerate() {
            let next = physical
                .get(physical.partition_point(|&addr| addr <= start))
                .copied()
                .unwrap_or(end);
            out.push(ModuleFunction {
                index: ModuleFuncIndex(n_imp + i as u32),
                name: None,
                offset: start.saturating_sub(base),
                len: next.saturating_sub(start),
            });
        }
        out.into_iter()
    }

    // ---- Internal low-level accessors into the loaded ELF `.so` ----

    #[inline]
    pub(crate) fn def_fn_ptr(&self, def_idx: usize) -> *const u8 {
        debug_assert!(def_idx < self.inner.meta.n_defs as usize);
        let tbl = self.inner.so.desc.def_fn_table;
        // SAFETY: `def_idx < n_defs`; each table slot holds `rel32` from `tbl` base.
        let rel = unsafe { *tbl.add(def_idx) };
        unsafe { tbl.cast::<u8>().offset(rel as isize) }
    }

    #[inline]
    pub(crate) fn host_tramp_ptr(&self, tramp_idx: usize) -> *const u8 {
        debug_assert!(tramp_idx < self.inner.meta.host_tramp_sigs.len());
        let tbl = self.inner.so.desc.host_tramp_table;
        let rel = unsafe { *tbl.add(tramp_idx) };
        unsafe { tbl.cast::<u8>().offset(rel as isize) }
    }

    #[inline]
    pub(crate) fn export_tramp_fn(&self, tramp_idx: usize) -> WtStoreExportTrampFn {
        debug_assert!(tramp_idx < self.inner.meta.export_tramp_sigs.len());
        let tbl = self.inner.so.desc.export_tramp_table;
        let rel = unsafe { *tbl.add(tramp_idx) };
        let ptr = unsafe { tbl.cast::<u8>().offset(rel as isize) };
        // SAFETY: Compiled by `emit_store_export_entry` with SysV C ABI `WtStoreExportTrampFn`.
        unsafe { std::mem::transmute::<*const u8, WtStoreExportTrampFn>(ptr) }
    }

    #[inline]
    pub(crate) fn init_instance_fn(&self) -> WtStoreInitInstanceFn {
        // SAFETY: Compiled by `emit_store_init_instance` with SysV C ABI `WtStoreInitInstanceFn`.
        unsafe {
            std::mem::transmute::<*const u8, WtStoreInitInstanceFn>(
                self.inner.so.desc.init_instance_fn,
            )
        }
    }

    /// Finds the host trampoline code pointer matching a canonical `FuncType` in this module.
    pub(crate) fn host_tramp_for_func_type(&self, ft: &FuncType) -> Option<*const u8> {
        let cid = ft.canon_id;
        if let Some(&cached) = self
            .inner
            .host_tramp_by_canon
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cid)
        {
            return cached.map(|idx| self.host_tramp_ptr(idx));
        }
        let (ps, rs) = ft.wasm_params_results();
        let ps_c: Vec<u8> = ps
            .iter()
            .map(|&v| ty_to_code(val_type_to_machine_ty(v)))
            .collect();
        let rs_c: Vec<u8> = rs
            .iter()
            .map(|&v| ty_to_code(val_type_to_machine_ty(v)))
            .collect();
        let idx_opt = self.inner.host_tramp_by_sig.get(&(ps_c, rs_c)).copied();
        self.inner
            .host_tramp_by_canon
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cid, idx_opt);
        idx_opt.map(|idx| self.host_tramp_ptr(idx))
    }

    /// Finds the export-entry trampoline matching a canonical `FuncType` in this module.
    pub(crate) fn export_tramp_for_func_type(&self, ft: &FuncType) -> Option<WtStoreExportTrampFn> {
        let cid = ft.canon_id;
        if let Some(&cached) = self
            .inner
            .export_tramp_by_canon
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cid)
        {
            return cached.map(|idx| self.export_tramp_fn(idx));
        }
        let (ps, rs) = ft.wasm_params_results();
        let ps_c: Vec<u8> = ps
            .iter()
            .map(|&v| ty_to_code(val_type_to_machine_ty(v)))
            .collect();
        let rs_c: Vec<u8> = rs
            .iter()
            .map(|&v| ty_to_code(val_type_to_machine_ty(v)))
            .collect();
        let idx_opt = self.inner.export_tramp_by_sig.get(&(ps_c, rs_c)).copied();
        self.inner
            .export_tramp_by_canon
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cid, idx_opt);
        idx_opt.map(|idx| self.export_tramp_fn(idx))
    }
}

impl ModuleInner {
    /// Lazily builds the address-sorted compiled function symbol table for this module.
    pub(crate) fn symtab(&self) -> &[CompiledFuncSym] {
        self.symtab
            .get_or_init(|| {
                let n_imp = self.meta.n_imports;
                let n_defs = self.meta.n_defs as usize;
                let code_end = self.so.desc.code_end;
                let mut export_names: HashMap<u32, &str> =
                    HashMap::with_capacity(self.meta.exported_funcs.len());
                for (name, func_idx, _) in &self.meta.exported_funcs {
                    export_names.entry(*func_idx).or_insert(name.as_str());
                }
                let tbl = self.so.desc.def_fn_table;
                let mut entries: Vec<(usize, u32)> = Vec::with_capacity(n_defs);
                for i in 0..n_defs {
                    let rel = unsafe { *tbl.add(i) };
                    let addr = unsafe { tbl.cast::<u8>().offset(rel as isize) } as usize;
                    entries.push((addr, n_imp + i as u32));
                }
                entries.sort_unstable_by_key(|&(addr, _)| addr);
                let mut out = Vec::with_capacity(n_defs);
                for (i, &(start_addr, func_index)) in entries.iter().enumerate() {
                    let end_addr = entries
                        .get(i + 1)
                        .map(|&(next, _)| next)
                        .unwrap_or(code_end)
                        .max(start_addr);
                    out.push(CompiledFuncSym {
                        start_addr,
                        end_addr,
                        func_index,
                        name: export_names.get(&func_index).map(|s| (*s).to_string()),
                    });
                }
                out
            })
            .as_slice()
    }

    /// Resolves a runtime PC inside this module's `.text` to its enclosing compiled function.
    pub(crate) fn lookup_pc(&self, pc: usize) -> Option<&CompiledFuncSym> {
        let syms = self.symtab();
        let idx = syms.partition_point(|s| s.end_addr <= pc);
        let sym = syms.get(idx)?;
        if pc >= sym.start_addr && pc < sym.end_addr {
            Some(sym)
        } else {
            None
        }
    }
}

/// Sanitizes a Wasm export name for Linux `perf` map output by replacing `\n`, `\r`, `\0`,
/// and all ASCII control characters (`b < 0x20 || b == 0x7f`) with `_`.
#[cfg(unix)]
fn push_sanitized_perf_symbol(out: &mut String, name: &str) {
    for ch in name.chars() {
        if ch.is_ascii_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
}

/// Opens a `/tmp` profiler output file (`/tmp/perf-<pid>.map` or `/tmp/jit-<pid>.dump`)
/// without following symlinks or blocking on FIFOs, then verifies via `fstat` that the open
/// descriptor is a private regular file owned by the current EUID with link count 1.
#[cfg(unix)]
fn open_verified_tmp_profiler_file(path: &str) -> Option<File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: `geteuid` is always safe to call on Unix.
    let euid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != euid || meta.nlink() != 1 {
        return None;
    }
    Some(file)
}

#[cfg(unix)]
fn monotonic_timestamp_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime(CLOCK_MONOTONIC, &mut ts)` writes a valid `timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
fn current_tid() -> u32 {
    // SAFETY: `SYS_gettid` takes no arguments and returns the caller thread ID.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    if tid > 0 {
        tid as u32
    } else {
        std::process::id()
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_tid() -> u32 {
    std::process::id()
}

/// Appends Linux `perf` map entries (`<hex_addr> <hex_size> <symbol>\n`) to `/tmp/perf-<pid>.map`.
fn write_perf_map_entries(inner: &ModuleInner) {
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::io::Write as _;
        use std::sync::Mutex;

        static PERF_MAP_FILE: OnceLock<Mutex<(u32, Option<File>)>> = OnceLock::new();

        let syms = inner.symtab();
        if syms.is_empty() {
            return;
        }
        let mut buf = String::with_capacity(syms.len() * 48);
        for sym in syms {
            let size = sym.end_addr.saturating_sub(sym.start_addr);
            if size == 0 {
                continue;
            }
            if let Some(ref name) = sym.name {
                let _ = write!(
                    buf,
                    "{:x} {:x} wasm[mod{}]::func[{}]::",
                    sym.start_addr, size, inner.id, sym.func_index
                );
                push_sanitized_perf_symbol(&mut buf, name);
                buf.push('\n');
            } else {
                let _ = writeln!(
                    buf,
                    "{:x} {:x} wasm[mod{}]::func[{}]",
                    sym.start_addr, size, inner.id, sym.func_index
                );
            }
        }
        if buf.is_empty() {
            return;
        }
        let pid = std::process::id();
        let lock = PERF_MAP_FILE.get_or_init(|| {
            let path = format!("/tmp/perf-{pid}.map");
            Mutex::new((pid, open_verified_tmp_profiler_file(&path)))
        });
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 != pid {
            let path = format!("/tmp/perf-{pid}.map");
            *guard = (pid, open_verified_tmp_profiler_file(&path));
        }
        if let Some(ref mut f) = guard.1 {
            let _ = f.write_all(buf.as_bytes());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = inner;
    }
}

/// Appends hardened Linux `perf` `jitdump` (`JITD` header + `JIT_CODE_LOAD` records) to
/// `/tmp/jit-<pid>.dump` using the same `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `0o600`, EUID,
/// and link-count checks as `/tmp/perf-<pid>.map`.
fn write_jitdump_entries(inner: &ModuleInner) {
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::io::Write as _;
        use std::sync::Mutex;

        const JITHEADER_MAGIC: u32 = 0x4A69_5444;
        const JITHEADER_VERSION: u32 = 1;
        const JITHEADER_SIZE: u32 = 40;
        const JIT_CODE_LOAD: u32 = 0;
        #[cfg(target_arch = "x86_64")]
        const ELF_MACH: u32 = 62;
        #[cfg(target_arch = "aarch64")]
        const ELF_MACH: u32 = 183;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        const ELF_MACH: u32 = 0;

        static JITDUMP_FILE: OnceLock<Mutex<(u32, u64, Option<File>)>> = OnceLock::new();

        let syms = inner.symtab();
        if syms.is_empty() {
            return;
        }
        let pid = std::process::id();
        let tid = current_tid();
        let lock = JITDUMP_FILE.get_or_init(|| {
            let path = format!("/tmp/jit-{pid}.dump");
            Mutex::new((pid, 0, open_verified_tmp_profiler_file(&path)))
        });
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 != pid {
            let path = format!("/tmp/jit-{pid}.dump");
            *guard = (pid, 0, open_verified_tmp_profiler_file(&path));
        }
        let (_, ref mut next_code_idx, ref mut file_opt) = *guard;
        let Some(file) = file_opt.as_mut() else {
            return;
        };
        let need_header = file.metadata().map(|m| m.len() == 0).unwrap_or(false);
        let mut out = Vec::with_capacity(syms.len() * 128 + if need_header { 40 } else { 0 });
        if need_header {
            let ts = monotonic_timestamp_ns();
            out.extend_from_slice(&JITHEADER_MAGIC.to_le_bytes());
            out.extend_from_slice(&JITHEADER_VERSION.to_le_bytes());
            out.extend_from_slice(&JITHEADER_SIZE.to_le_bytes());
            out.extend_from_slice(&ELF_MACH.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&pid.to_le_bytes());
            out.extend_from_slice(&ts.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
        }
        let mut sym_name = String::with_capacity(64);
        for sym in syms {
            let size = sym.end_addr.saturating_sub(sym.start_addr);
            if size == 0 {
                continue;
            }
            sym_name.clear();
            if let Some(ref name) = sym.name {
                let _ = write!(
                    sym_name,
                    "wasm[mod{}]::func[{}]::",
                    inner.id, sym.func_index
                );
                push_sanitized_perf_symbol(&mut sym_name, name);
            } else {
                let _ = write!(sym_name, "wasm[mod{}]::func[{}]", inner.id, sym.func_index);
            }
            sym_name.push('\0');
            let Some(total_size) = 16usize
                .checked_add(40)
                .and_then(|v| v.checked_add(sym_name.len()))
                .and_then(|v| v.checked_add(size))
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let ts = monotonic_timestamp_ns();
            let code_index = *next_code_idx;
            *next_code_idx = next_code_idx.wrapping_add(1);
            // SAFETY: `sym.start_addr..sym.end_addr` is inside the immutable RX `.text` segment
            // owned by `inner.so` for the duration of this call.
            let code = unsafe { std::slice::from_raw_parts(sym.start_addr as *const u8, size) };
            out.extend_from_slice(&JIT_CODE_LOAD.to_le_bytes());
            out.extend_from_slice(&total_size.to_le_bytes());
            out.extend_from_slice(&ts.to_le_bytes());
            out.extend_from_slice(&pid.to_le_bytes());
            out.extend_from_slice(&tid.to_le_bytes());
            out.extend_from_slice(&(sym.start_addr as u64).to_le_bytes());
            out.extend_from_slice(&(sym.start_addr as u64).to_le_bytes());
            out.extend_from_slice(&(size as u64).to_le_bytes());
            out.extend_from_slice(&code_index.to_le_bytes());
            out.extend_from_slice(sym_name.as_bytes());
            out.extend_from_slice(code);
        }
        if !out.is_empty() {
            let _ = file.write_all(&out);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = inner;
    }
}

/// Parses an ELF64 `PT_NOTE` payload for an `NT_GNU_BUILD_ID` (`type == 3`, `name == b"GNU\0"`).
#[cfg(any(test, all(unix, any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn find_gnu_build_id_in_note_segment(note_bytes: &[u8], note_align: usize) -> Option<Vec<u8>> {
    const NT_GNU_BUILD_ID: u32 = 3;
    let align = if note_align == 8 { 8 } else { 4 };
    let mut off = 0usize;
    while off.checked_add(12)? <= note_bytes.len() {
        let namesz = read_u32_le(note_bytes, off)? as usize;
        let descsz = read_u32_le(note_bytes, off + 4)? as usize;
        let note_type = read_u32_le(note_bytes, off + 8)?;
        let name_start = off + 12;
        let name_end = name_start.checked_add(namesz)?;
        let desc_start = align_up(name_end, align)?;
        let desc_end = desc_start.checked_add(descsz)?;
        if desc_end > note_bytes.len() {
            return None;
        }
        if note_type == NT_GNU_BUILD_ID
            && descsz > 0
            && note_bytes.get(name_start..name_end) == Some(b"GNU\0")
        {
            return Some(note_bytes[desc_start..desc_end].to_vec());
        }
        off = align_up(desc_end, align)?;
    }
    None
}

#[cfg(unix)]
fn file_read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn file_read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads ELF64 `NT_GNU_BUILD_ID` directly from an executable's ELF header and `PT_NOTE`
/// program headers (a few KiB total, avoiding reading/hashing a multi-MB executable).
#[cfg(all(unix, any(target_arch = "x86_64", target_arch = "aarch64")))]
fn read_elf_gnu_build_id(file: &File) -> Option<Vec<u8>> {
    const PT_NOTE: u32 = 4;
    const MAX_PHNUM: usize = 128;
    const MAX_NOTE_BYTES: usize = 64 * 1024;

    let mut ehdr = [0u8; 64];
    file_read_exact_at(file, &mut ehdr, 0).ok()?;
    if &ehdr[0..4] != b"\x7fELF" || ehdr[4] != 2 || ehdr[5] != 1 {
        return None;
    }
    if read_u16_le(&ehdr, 54)? != 56 {
        return None;
    }
    let e_phoff = read_u64_le(&ehdr, 32)?;
    let e_phnum = usize::from(read_u16_le(&ehdr, 56)?);
    if e_phnum == 0 || e_phnum > MAX_PHNUM {
        return None;
    }
    let mut phdrs = vec![0u8; e_phnum * 56];
    file_read_exact_at(file, &mut phdrs, e_phoff).ok()?;
    for i in 0..e_phnum {
        let base = i * 56;
        if read_u32_le(&phdrs, base)? != PT_NOTE {
            continue;
        }
        let p_offset = read_u64_le(&phdrs, base + 8)?;
        let p_filesz = usize::try_from(read_u64_le(&phdrs, base + 32)?).ok()?;
        let p_align = usize::try_from(read_u64_le(&phdrs, base + 48)?).ok()?;
        if p_filesz == 0 || p_filesz > MAX_NOTE_BYTES {
            continue;
        }
        let mut note_buf = vec![0u8; p_filesz];
        if file_read_exact_at(file, &mut note_buf, p_offset).is_err() {
            continue;
        }
        if let Some(build_id) = find_gnu_build_id_in_note_segment(&note_buf, p_align) {
            return Some(build_id);
        }
    }
    None
}

pub(crate) fn host_cache_salt() -> [u8; 32] {
    static SALT: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    *SALT.get_or_init(|| {
        let mut h = wtime_aot::sha256::Sha256::new();
        h.update(b"WTIME-AOT-HOST-INC-V1\0");
        h.update(&STORE_ABI_VERSION.to_le_bytes());
        h.update(env!("CARGO_PKG_VERSION").as_bytes());
        #[cfg(all(unix, any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let exe_file = File::open("/proc/self/exe").ok().or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| File::open(p).ok())
            });
            if let Some(ref f) = exe_file
                && let Some(build_id) = read_elf_gnu_build_id(f)
            {
                h.update(b"GNU-BUILD-ID\0");
                h.update(&(build_id.len() as u32).to_le_bytes());
                h.update(&build_id);
                return h.finish();
            }
        }
        #[cfg(target_os = "linux")]
        if let Ok(exe_bytes) = std::fs::read("/proc/self/exe") {
            h.update(&(exe_bytes.len() as u64).to_le_bytes());
            h.update(&exe_bytes);
            return h.finish();
        }
        if let Ok(exe_path) = std::env::current_exe()
            && let Ok(exe_bytes) = std::fs::read(&exe_path)
        {
            h.update(&(exe_bytes.len() as u64).to_le_bytes());
            h.update(&exe_bytes);
        } else {
            // Fallback salt tied to this process's binary address if exe is unreadable.
            h.update(&(host_cache_salt as *const () as usize).to_le_bytes());
        }
        h.finish()
    })
}

/// Detects runtime AVX-512F/VL/BW/DQ (+ AVX2) support matching `wtime-aot`'s x86-64-v4 gate.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn host_has_avx512() -> bool {
    std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512vl")
        && std::is_x86_feature_detected!("avx512bw")
        && std::is_x86_feature_detected!("avx512dq")
}

#[inline]
pub(crate) fn host_isa_mask() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        let mut mask = 0u32;
        if std::is_x86_feature_detected!("lzcnt") && std::is_x86_feature_detected!("bmi1") {
            mask |= X64_ISA_ABM_BMI1;
        }
        if std::is_x86_feature_detected!("bmi2") {
            mask |= X64_ISA_BMI2;
        }
        if std::is_x86_feature_detected!("avx2") {
            mask |= X64_ISA_AVX2;
        }
        if host_has_avx512() {
            mask |= X64_ISA_AVX512;
        }
        mask
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

pub(crate) fn validate_target_cpu_syntax(cpu: &str) -> Result<Option<&'static str>> {
    let cpu = cpu.trim();
    if cpu.is_empty() || cpu == "native" {
        return Ok(None);
    }
    if cpu == "portable" {
        return Ok(Some("x64-v2"));
    }
    #[cfg(target_arch = "x86_64")]
    {
        wtime_aot::x64::parse_x64_target_cpu_syntax(cpu).map_err(Error::msg)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        match cpu {
            "generic" => Ok(Some("generic")),
            other => Err(Error::msg(format!(
                "unsupported target_cpu {other:?} on `{}` (expected native, generic, or portable)",
                std::env::consts::ARCH
            ))),
        }
    }
}

pub(crate) fn resolve_compile_isa_mask(target_cpu: Option<&str>) -> Result<u32> {
    let env_cpu;
    let selected = match target_cpu {
        Some(cpu) => Some(cpu),
        None => match std::env::var("WTIME_TARGET_CPU") {
            Ok(v) if !v.trim().is_empty() => {
                env_cpu = v;
                Some(env_cpu.as_str())
            }
            _ => None,
        },
    };
    let Some(cpu) = selected else {
        return Ok(host_isa_mask());
    };
    let profile = validate_target_cpu_syntax(cpu)?;
    #[cfg(target_arch = "x86_64")]
    {
        Ok(match profile {
            None => host_isa_mask(),
            Some("x64-v2") => 0,
            Some("x64-v3") => X64_ISA_ABM_BMI1 | X64_ISA_BMI2 | X64_ISA_AVX2,
            Some("x64-v4") => X64_ISA_ABM_BMI1 | X64_ISA_BMI2 | X64_ISA_AVX2 | X64_ISA_AVX512,
            Some(other) => {
                return Err(Error::msg(format!(
                    "unsupported resolved x86-64 ISA profile {other:?}"
                )));
            }
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = profile;
        Ok(0)
    }
}

pub(crate) fn validate_x64_fn_limits(
    max_blocks_per_fn: Option<usize>,
    max_ir_vals_per_fn: Option<usize>,
    max_val_pool_per_fn: Option<usize>,
) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    {
        wtime_aot::x64::module::X64FunctionLimits::resolve(
            max_blocks_per_fn,
            max_ir_vals_per_fn,
            max_val_pool_per_fn,
        )
        .map(|_| ())
        .map_err(Error::msg)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (name, val) in [
            ("max_blocks_per_fn", max_blocks_per_fn),
            ("max_ir_vals_per_fn", max_ir_vals_per_fn),
            ("max_val_pool_per_fn", max_val_pool_per_fn),
        ] {
            if val == Some(0) {
                return Err(Error::msg(format!("{name} must be greater than 0")));
            }
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
fn parse_limit_env(name: &str) -> Result<Option<usize>> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<usize>()
            .map(Some)
            .map_err(|e| Error::msg(format!("invalid {name}={v:?}: {e}"))),
        _ => Ok(None),
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn resolve_x64_fn_limits(
    max_blocks_per_fn: Option<usize>,
    max_ir_vals_per_fn: Option<usize>,
    max_val_pool_per_fn: Option<usize>,
) -> Result<wtime_aot::x64::module::X64FunctionLimits> {
    let blocks = match max_blocks_per_fn {
        Some(v) => Some(v),
        None => parse_limit_env("WTIME_MAX_BLOCKS_PER_FN")?,
    };
    let ir_vals = match max_ir_vals_per_fn {
        Some(v) => Some(v),
        None => parse_limit_env("WTIME_MAX_IR_VALS_PER_FN")?,
    };
    let val_pool = match max_val_pool_per_fn {
        Some(v) => Some(v),
        None => parse_limit_env("WTIME_MAX_VAL_POOL_PER_FN")?,
    };
    wtime_aot::x64::module::X64FunctionLimits::resolve(blocks, ir_vals, val_pool)
        .map_err(Error::msg)
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn target_isa_from_mask(mask: u32) -> TargetIsa {
    TargetIsa {
        has_abm_bmi1: (mask & X64_ISA_ABM_BMI1) != 0,
        has_bmi2: (mask & X64_ISA_BMI2) != 0,
        has_avx2: (mask & X64_ISA_AVX2) != 0,
        has_avx512: (mask & X64_ISA_AVX512) != 0,
    }
}

pub(crate) fn check_host_supports_isa(required_isa: u32) -> Result<()> {
    let host_isa = host_isa_mask();
    if (required_isa & !host_isa) != 0 {
        return Err(Error::msg(format!(
            "serialized module requires unsupported host CPU features (required=0x{required_isa:x}, host=0x{host_isa:x})"
        )));
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn x64_store_options(engine: &Engine, policy: crate::StoreContextRestore) -> X64CompileOptions {
    let cfg = engine.config();
    let max_gc_bytes = cfg
        .gc_heap_reservation
        .min(crate::gc::SEMI_SPACE_RESERVE_BYTES as u64);
    let isa = target_isa_from_mask(engine.inner.compile_isa_mask);
    let inc_cache_dir = cfg
        .cache
        .as_ref()
        .and_then(|c| c.config().directory().map(|p| p.to_path_buf()));
    let cache_key_salt =
        (inc_cache_dir.is_some() || cfg.resident_incremental_cache).then(host_cache_salt);
    X64CompileOptions {
        target: X64Target::StoreCdylib,
        store_context_restore: policy,
        isa,
        opt: cfg.opt_level != OptLevel::None,
        optimize_for_size: cfg.opt_level == OptLevel::SpeedAndSize,
        spectre_mitigations: cfg.spectre_mitigations,
        debug_info: cfg.debug_info,
        consume_fuel: cfg.consume_fuel,
        verify: false,
        jobs: if cfg.parallel_compilation { 0 } else { 1 },
        inc_cache_dir,
        cache_key_salt,
        gc_initial_heap_bytes: cfg.gc_heap_initial_size,
        gc_max_heap_bytes: max_gc_bytes,
        pgo_profile: cfg.pgo_profile.clone(),
        cross_module_inlines: cfg.cross_module_inlines.clone(),
        fn_limits: engine.inner.x64_fn_limits,
        ..X64CompileOptions::default()
    }
}

#[cfg(target_arch = "aarch64")]
fn aarch64_store_options(engine: &Engine, policy: crate::StoreContextRestore) -> A64CompileOptions {
    let cfg = engine.config();
    let max_gc_bytes = cfg
        .gc_heap_reservation
        .min(crate::gc::SEMI_SPACE_RESERVE_BYTES as u64);
    let inc_cache_dir = cfg
        .cache
        .as_ref()
        .and_then(|c| c.config().directory().map(|p| p.join("a64-inc")));
    let gen_fingerprint = if inc_cache_dir.is_some() || cfg.resident_incremental_cache {
        host_cache_salt()
    } else {
        [0u8; 32]
    };
    A64CompileOptions {
        target: X64Target::StoreCdylib,
        store_context_restore: policy,
        optimize: cfg.opt_level != OptLevel::None,
        optimize_for_size: cfg.opt_level == OptLevel::SpeedAndSize,
        spectre_mitigations: cfg.spectre_mitigations,
        debug_info: cfg.debug_info,
        consume_fuel: cfg.consume_fuel,
        verify: false,
        jobs: if cfg.parallel_compilation { 0 } else { 1 },
        inc_cache_dir,
        gen_fingerprint,
        gc_initial_heap_bytes: cfg.gc_heap_initial_size,
        gc_max_heap_bytes: max_gc_bytes,
        pgo_profile: cfg.pgo_profile.clone(),
        cross_module_inlines: cfg.cross_module_inlines.clone(),
        ..A64CompileOptions::default()
    }
}

pub(crate) fn compile_wasm_so(
    engine: &Engine,
    wasm_bytes: &[u8],
    policy: crate::StoreContextRestore,
    defined_order: &[u32],
    outline: &crate::NativeOutlinePlan,
) -> Result<Vec<u8>> {
    #[cfg(target_arch = "x86_64")]
    let skip_pre_validate = engine.config().cache.is_none()
        && engine.inner.aot_session.is_none()
        && engine.validation_features() == wtime_aot::x64::module::x64_validate_features();
    #[cfg(not(target_arch = "x86_64"))]
    let skip_pre_validate = false;
    if !skip_pre_validate {
        Module::validate(engine, wasm_bytes)?;
    }
    if !cfg!(any(
        all(
            target_arch = "x86_64",
            any(
                target_os = "linux",
                target_os = "macos",
                target_os = "windows"
            )
        ),
        all(
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "macos")
        )
    )) && !outline.is_empty()
    {
        return Err(Error::msg(
            "native outlining requires x86-64 (Linux/macOS/Windows) or AArch64 (Linux/macOS)",
        ));
    }
    #[cfg(target_arch = "x86_64")]
    {
        let opts = x64_store_options(engine, policy);
        if defined_order.is_empty()
            && outline.is_empty()
            && let Some(ref session) = engine.inner.aot_session
        {
            return session
                .compile_x64(wasm_bytes, &opts)
                .map_err(|e| Error::msg(format!("wtime-aot x64 compile failed: {e}")));
        }
        // A matching feature set lets the compiler validate in one pass.
        // It checks module and instrumentation eligibility after admission.
        if skip_pre_validate
            && engine.config().opt_level == OptLevel::Speed
            && engine.config().artifact_cache_dir.is_none()
            && opts.pgo_profile.is_none()
            && defined_order.is_empty()
            && outline.is_empty()
        {
            wtime_aot::x64::compile_wasm_to_x64_baseline(wasm_bytes, &opts)
        } else {
            wtime_aot::x64::compile_wasm_to_x64_so_with_layout_and_outline(
                wasm_bytes,
                &opts,
                defined_order,
                outline,
            )
        }
        .map_err(|e| Error::msg(format!("wtime-aot x64 compile failed: {e}")))
    }
    #[cfg(target_arch = "aarch64")]
    {
        let opts = aarch64_store_options(engine, policy);
        if defined_order.is_empty()
            && outline.is_empty()
            && let Some(ref session) = engine.inner.a64_session
        {
            return session
                .compile_aarch64(wasm_bytes, &opts)
                .map_err(|e| Error::msg(format!("wtime-aot aarch64 compile failed: {e}")));
        }
        compile_wasm_to_aarch64_so_with_layout_and_outline(
            wasm_bytes,
            &opts,
            defined_order,
            outline,
        )
        .map_err(|e| Error::msg(format!("wtime-aot aarch64 compile failed: {e}")))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (engine, wasm_bytes, policy, defined_order);
        Err(Error::msg(format!(
            "wtime-aot-host: unsupported target architecture `{}`",
            std::env::consts::ARCH
        )))
    }
}

pub(crate) fn serialize_so_bytes(
    engine: &Engine,
    so_bytes: &[u8],
    source_wasm_sha256: Option<[u8; 32]>,
    required_isa: u32,
) -> Vec<u8> {
    let mut ver = engine_version_bytes(engine);
    if let Some(src_sha) = source_wasm_sha256 {
        ver.extend_from_slice(&SERIALIZED_SOURCE_SHA_TAG);
        ver.extend_from_slice(&src_sha);
    }
    let mut out = Vec::with_capacity(so_bytes.len() + ver.len() + 24);
    out.extend_from_slice(so_bytes);
    out.extend_from_slice(&ver);
    out.extend_from_slice(&required_isa.to_le_bytes());
    out.extend_from_slice(&(ver.len() as u32).to_le_bytes());
    out.extend_from_slice(&(so_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&SERIALIZED_MAGIC_V3);
    out
}

fn parse_version_and_source_sha(ver_slice: &[u8], expected_ver: &[u8]) -> Result<Option<[u8; 32]>> {
    if !ver_slice.starts_with(expected_ver) {
        return Err(Error::msg("serialized module version mismatch with Engine"));
    }
    let rest = &ver_slice[expected_ver.len()..];
    if rest.is_empty() {
        return Ok(None);
    }
    if rest.len() == SERIALIZED_SOURCE_SHA_EXT_LEN && rest[..8] == SERIALIZED_SOURCE_SHA_TAG {
        let sha: [u8; 32] = rest[8..40].try_into().unwrap();
        return Ok(Some(sha));
    }
    Err(Error::msg("serialized module version mismatch with Engine"))
}

fn parse_serialized_envelope_slice(
    engine: &Engine,
    bytes: &[u8],
) -> Result<(usize, usize, Option<[u8; 32]>, u32)> {
    if bytes.len() < 20 {
        return Err(Error::msg("invalid serialized wtime-aot-host module magic"));
    }
    let expected_ver = engine_version_bytes(engine);
    if bytes.len() >= 24 && bytes[bytes.len() - 8..] == SERIALIZED_MAGIC_V3 {
        let tail = &bytes[bytes.len() - 24..];
        let required_isa = u32::from_le_bytes(tail[0..4].try_into().unwrap());
        let ver_len = u32::from_le_bytes(tail[4..8].try_into().unwrap()) as usize;
        let so_len = u64::from_le_bytes(tail[8..16].try_into().unwrap()) as usize;
        if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
            return Err(Error::msg("corrupt serialized module version length"));
        }
        let total = so_len
            .checked_add(ver_len)
            .and_then(|v| v.checked_add(24))
            .ok_or_else(|| Error::msg("corrupt serialized module trailer"))?;
        if total != bytes.len() {
            return Err(Error::msg("serialized module payload length mismatch"));
        }
        let source_sha =
            parse_version_and_source_sha(&bytes[so_len..so_len + ver_len], &expected_ver)?;
        check_host_supports_isa(required_isa)?;
        return Ok((0, so_len, source_sha, required_isa));
    }
    let tail = &bytes[bytes.len() - 20..];
    if tail[12..20] == SERIALIZED_MAGIC_V2 {
        let ver_len = u32::from_le_bytes(tail[0..4].try_into().unwrap()) as usize;
        let so_len = u64::from_le_bytes(tail[4..12].try_into().unwrap()) as usize;
        if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
            return Err(Error::msg("corrupt serialized module version length"));
        }
        let total = so_len
            .checked_add(ver_len)
            .and_then(|v| v.checked_add(20))
            .ok_or_else(|| Error::msg("corrupt serialized module trailer"))?;
        if total != bytes.len() {
            return Err(Error::msg("serialized module payload length mismatch"));
        }
        let source_sha =
            parse_version_and_source_sha(&bytes[so_len..so_len + ver_len], &expected_ver)?;
        return Ok((0, so_len, source_sha, 0));
    }
    if bytes[..8] == SERIALIZED_MAGIC_V1 {
        let ver_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
            return Err(Error::msg("corrupt serialized module version length"));
        }
        let hdr_end = 12usize
            .checked_add(ver_len)
            .and_then(|v| v.checked_add(8))
            .ok_or_else(|| Error::msg("corrupt serialized module header"))?;
        if bytes.len() < hdr_end {
            return Err(Error::msg("truncated serialized module header"));
        }
        let source_sha = parse_version_and_source_sha(&bytes[12..12 + ver_len], &expected_ver)?;
        let so_len =
            u64::from_le_bytes(bytes[12 + ver_len..12 + ver_len + 8].try_into().unwrap()) as usize;
        if bytes.len() != hdr_end.saturating_add(so_len) {
            return Err(Error::msg("serialized module payload length mismatch"));
        }
        return Ok((hdr_end, so_len, source_sha, 0));
    }
    Err(Error::msg("invalid serialized wtime-aot-host module magic"))
}

fn parse_serialized_envelope_file(
    engine: &Engine,
    file: &File,
    offset: u64,
    len: usize,
) -> Result<(usize, usize, Option<[u8; 32]>, u32)> {
    if len < 20 {
        return Err(Error::msg("invalid serialized wtime-aot-host module magic"));
    }
    let expected_ver = engine_version_bytes(engine);
    if len >= 24 {
        let mut tail24 = [0u8; 24];
        file_read_exact_at(file, &mut tail24, offset + (len - 24) as u64)?;
        if tail24[16..24] == SERIALIZED_MAGIC_V3 {
            let required_isa = u32::from_le_bytes(tail24[0..4].try_into().unwrap());
            let ver_len = u32::from_le_bytes(tail24[4..8].try_into().unwrap()) as usize;
            let so_len = u64::from_le_bytes(tail24[8..16].try_into().unwrap()) as usize;
            if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
                return Err(Error::msg("corrupt serialized module version length"));
            }
            let total = so_len
                .checked_add(ver_len)
                .and_then(|v| v.checked_add(24))
                .ok_or_else(|| Error::msg("corrupt serialized module trailer"))?;
            if total != len {
                return Err(Error::msg("serialized module payload length mismatch"));
            }
            let mut ver = vec![0u8; ver_len];
            file_read_exact_at(file, &mut ver, offset + so_len as u64)?;
            let source_sha = parse_version_and_source_sha(&ver, &expected_ver)?;
            check_host_supports_isa(required_isa)?;
            return Ok((0, so_len, source_sha, required_isa));
        }
    }
    let mut tail = [0u8; 20];
    file_read_exact_at(file, &mut tail, offset + (len - 20) as u64)?;
    if tail[12..20] == SERIALIZED_MAGIC_V2 {
        let ver_len = u32::from_le_bytes(tail[0..4].try_into().unwrap()) as usize;
        let so_len = u64::from_le_bytes(tail[4..12].try_into().unwrap()) as usize;
        if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
            return Err(Error::msg("corrupt serialized module version length"));
        }
        let total = so_len
            .checked_add(ver_len)
            .and_then(|v| v.checked_add(20))
            .ok_or_else(|| Error::msg("corrupt serialized module trailer"))?;
        if total != len {
            return Err(Error::msg("serialized module payload length mismatch"));
        }
        let mut ver = vec![0u8; ver_len];
        file_read_exact_at(file, &mut ver, offset + so_len as u64)?;
        let source_sha = parse_version_and_source_sha(&ver, &expected_ver)?;
        return Ok((0, so_len, source_sha, 0));
    }
    let mut head = [0u8; 12];
    file_read_exact_at(file, &mut head, offset)?;
    if head[..8] == SERIALIZED_MAGIC_V1 {
        let ver_len = u32::from_le_bytes(head[8..12].try_into().unwrap()) as usize;
        if ver_len > MAX_SERIALIZED_MODULE_VER_LEN {
            return Err(Error::msg("corrupt serialized module version length"));
        }
        let hdr_end = 12usize
            .checked_add(ver_len)
            .and_then(|v| v.checked_add(8))
            .ok_or_else(|| Error::msg("corrupt serialized module header"))?;
        if len < hdr_end {
            return Err(Error::msg("truncated serialized module header"));
        }
        let mut ver_and_len = vec![0u8; ver_len + 8];
        file_read_exact_at(file, &mut ver_and_len, offset + 12)?;
        let source_sha = parse_version_and_source_sha(&ver_and_len[..ver_len], &expected_ver)?;
        let so_len =
            u64::from_le_bytes(ver_and_len[ver_len..ver_len + 8].try_into().unwrap()) as usize;
        if len != hdr_end.saturating_add(so_len) {
            return Err(Error::msg("serialized module payload length mismatch"));
        }
        return Ok((hdr_end, so_len, source_sha, 0));
    }
    Err(Error::msg("invalid serialized wtime-aot-host module magic"))
}

#[inline]
fn align_up(n: usize, align: usize) -> Option<usize> {
    let mask = align - 1;
    n.checked_add(mask).map(|v| v & !mask)
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}

#[cfg(target_os = "linux")]
fn locate_in_proc_self_exe(bytes: &[u8]) -> Option<(Arc<File>, u64)> {
    use std::os::unix::fs::MetadataExt;
    const MIN_STATIC_BYTES: usize = 64 * 1024;
    const MAX_MAPS_BYTES: u64 = 2 * 1024 * 1024;

    let page_size = host_page_size();
    let addr = bytes.as_ptr() as usize;
    let len = bytes.len();
    if len < MIN_STATIC_BYTES || !addr.is_multiple_of(page_size) {
        return None;
    }
    let file = File::open("/proc/self/exe").ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let exe_dev = meta.dev();
    let exe_ino = meta.ino();
    let exe_len = meta.len();
    let expected_major = (exe_dev >> 8 & 0xfff) | (exe_dev >> 32 & 0xffff_f000);
    let expected_minor = (exe_dev & 0xff) | (exe_dev >> 12 & 0xffff_ff00);

    let mut maps = String::new();
    File::open("/proc/self/maps")
        .ok()?
        .take(MAX_MAPS_BYTES + 1)
        .read_to_string(&mut maps)
        .ok()?;
    if maps.len() as u64 > MAX_MAPS_BYTES {
        return None;
    }
    let addr_end = addr.checked_add(len)?;
    let mut found: Option<(u64, bool)> = None;
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let (start_s, end_s) = fields.next()?.split_once('-')?;
        let start = usize::from_str_radix(start_s, 16).ok()?;
        let end = usize::from_str_radix(end_s, 16).ok()?;
        if addr < start || addr_end > end {
            continue;
        }
        if fields.next()? != "r--p" {
            return None;
        }
        let map_off = u64::from_str_radix(fields.next()?, 16).ok()?;
        let (maj_s, min_s) = fields.next()?.split_once(':')?;
        let major = u64::from_str_radix(maj_s, 16).ok()?;
        let minor = u64::from_str_radix(min_s, 16).ok()?;
        let ino: u64 = fields.next()?.parse().ok()?;
        if ino == 0 || ino != exe_ino {
            return None;
        }
        let file_off = map_off.checked_add((addr - start) as u64)?;
        if !file_off.is_multiple_of(page_size as u64) || file_off.checked_add(len as u64)? > exe_len
        {
            return None;
        }
        let dev_matches = major == expected_major && minor == expected_minor;
        if found.replace((file_off, dev_matches)).is_some() {
            return None;
        }
    }
    let (file_off, dev_matches) = found?;
    if !dev_matches {
        // Container/overlayfs/btrfs filesystems can report different device numbers in stat vs maps.
        // Confirm identity by comparing the boundary 64-byte header and trailer (zero bulk fault).
        let mut hdr = [0u8; 64];
        let mut trl = [0u8; 64];
        file_read_exact_at(&file, &mut hdr, file_off).ok()?;
        file_read_exact_at(&file, &mut trl, file_off + (len - 64) as u64).ok()?;
        if hdr != bytes[..64] || trl != bytes[len - 64..] {
            return None;
        }
    }
    Some((Arc::new(file), file_off))
}

#[derive(Clone, Copy, Debug)]
struct ElfLoadSeg {
    flags: u32,
    offset: usize,
    vaddr: usize,
    filesz: usize,
}

#[derive(Debug)]
struct ParsedElfSo {
    loads: Vec<ElfLoadSeg>,
    dyn_seg: Option<(usize, usize)>,
    map_len: usize,
}

fn host_elf_machine() -> Option<u16> {
    #[cfg(target_arch = "x86_64")]
    {
        Some(62)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(183)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

fn parse_store_elf_headers(bytes: &[u8], so_len: usize) -> Result<ParsedElfSo> {
    let machine = host_elf_machine()
        .ok_or_else(|| Error::msg("unsupported host architecture for StoreCdylib ELF"))?;
    parse_store_elf_headers_for(bytes, so_len, machine, host_page_size())
}

fn parse_store_elf_headers_for(
    bytes: &[u8],
    so_len: usize,
    expected_machine: u16,
    page_size: usize,
) -> Result<ParsedElfSo> {
    let parsed = decode_store_elf_layout_for(bytes, so_len, expected_machine, page_size)
        .ok_or_else(|| Error::msg("invalid StoreCdylib ELF layout"))?;
    if parsed.loads.iter().any(|seg| seg.flags & 3 == 3) {
        return Err(Error::msg("writable executable StoreCdylib segment"));
    }
    if parsed.loads[0].flags & 4 == 0 {
        return Err(Error::msg("StoreCdylib header segment must be readable"));
    }
    Ok(parsed)
}

fn decode_store_elf_layout_for(
    header_and_phdrs: &[u8],
    so_len: usize,
    expected_machine: u16,
    page_size: usize,
) -> Option<ParsedElfSo> {
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;

    if page_size == 0 || !page_size.is_power_of_two() {
        return None;
    }
    if header_and_phdrs.len() < 64 || &header_and_phdrs[0..4] != b"\x7fELF" {
        return None;
    }
    if header_and_phdrs[4] != 2 || header_and_phdrs[5] != 1 || header_and_phdrs[6] != 1 {
        return None;
    }
    if read_u16_le(header_and_phdrs, 16)? != 3 // ET_DYN
        || read_u16_le(header_and_phdrs, 18)? != expected_machine
        || read_u16_le(header_and_phdrs, 54)? != 56
    {
        return None;
    }
    let e_phoff = usize::try_from(read_u64_le(header_and_phdrs, 32)?).ok()?;
    let e_phnum = usize::from(read_u16_le(header_and_phdrs, 56)?);
    if !(2..=16).contains(&e_phnum) {
        return None;
    }
    let ph_end = e_phoff.checked_add(e_phnum.checked_mul(56)?)?;
    if ph_end > header_and_phdrs.len() || ph_end > so_len {
        return None;
    }

    let mut loads = Vec::with_capacity(e_phnum);
    let mut dyn_seg = None;
    let mut max_end = 0usize;
    for i in 0..e_phnum {
        let base = e_phoff + i * 56;
        let p_type = read_u32_le(header_and_phdrs, base)?;
        let p_flags = read_u32_le(header_and_phdrs, base + 4)?;
        let p_offset = usize::try_from(read_u64_le(header_and_phdrs, base + 8)?).ok()?;
        let p_vaddr = usize::try_from(read_u64_le(header_and_phdrs, base + 16)?).ok()?;
        let p_filesz = usize::try_from(read_u64_le(header_and_phdrs, base + 32)?).ok()?;
        let p_memsz = usize::try_from(read_u64_le(header_and_phdrs, base + 40)?).ok()?;
        if p_type == PT_LOAD {
            if p_filesz != p_memsz
                || p_vaddr < p_offset
                || !(p_vaddr - p_offset).is_multiple_of(page_size)
                || p_offset.checked_add(p_filesz)? > so_len
            {
                return None;
            }
            let vaddr_floor = p_vaddr & !(page_size - 1);
            let delta = p_vaddr - vaddr_floor;
            let offset_floor = p_offset.checked_sub(delta)?;
            if !offset_floor.is_multiple_of(page_size) {
                return None;
            }
            let seg_end = p_vaddr.checked_add(p_memsz)?;
            max_end = max_end.max(seg_end);
            loads.push(ElfLoadSeg {
                flags: p_flags,
                offset: p_offset,
                vaddr: p_vaddr,
                filesz: p_filesz,
            });
        } else if p_type == PT_DYNAMIC {
            dyn_seg = Some((p_vaddr, p_filesz));
        }
    }
    if loads.len() < 2 || max_end == 0 {
        return None;
    }
    // Verify `PT_LOAD` segments are strictly ordered and virtual-page-disjoint,
    // and segment 0 starts at virtual and file offset 0.
    loads.sort_by_key(|s| s.vaddr);
    if loads[0].vaddr != 0 || loads[0].offset != 0 || loads[0].filesz < ph_end {
        return None;
    }
    for pair in loads.windows(2) {
        let prev_end = align_up(pair[0].vaddr.checked_add(pair[0].filesz)?, page_size)?;
        let next_floor = pair[1].vaddr & !(page_size - 1);
        if prev_end > next_floor {
            return None;
        }
    }
    let map_len = align_up(max_end, page_size)?;
    Some(ParsedElfSo {
        loads,
        dyn_seg,
        map_len,
    })
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) struct MmapRegion {
    base: *mut u8,
    len: usize,
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
impl MmapRegion {
    fn base(&self) -> *mut u8 {
        self.base
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
impl Drop for MmapRegion {
    fn drop(&mut self) {
        if !self.base.is_null() && self.len > 0 {
            // SAFETY: This region owns the full virtual reservation. Any instance
            // that can access it keeps the loaded module alive.
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.base.cast(), self.len);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(self.base.cast());
            }
        }
    }
}

#[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
#[inline]
fn elf_flags_to_prot(flags: u32) -> libc::c_int {
    let mut prot = 0;
    if (flags & 4) != 0 {
        prot |= libc::PROT_READ;
    }
    if (flags & 2) != 0 {
        prot |= libc::PROT_WRITE;
    }
    if (flags & 1) != 0 {
        prot |= libc::PROT_EXEC;
    }
    prot
}

#[cfg(windows)]
#[inline]
fn elf_flags_to_win_protect(flags: u32) -> u32 {
    use crate::os_windows::*;
    let r = (flags & 4) != 0;
    let w = (flags & 2) != 0;
    let x = (flags & 1) != 0;
    match (r, w, x) {
        // W^X is already enforced by `parse_store_elf_headers_for`; fail closed if ever violated.
        (_, true, true) => PAGE_NOACCESS,
        (true, false, true) => PAGE_EXECUTE_READ,
        (false, false, true) => PAGE_EXECUTE,
        (_, true, false) => PAGE_READWRITE,
        (true, false, false) => PAGE_READONLY,
        (false, false, false) => PAGE_NOACCESS,
    }
}

/// Resolves `wt_store_get_desc` from an already-mapped zero-relocation `StoreCdylib` ELF64 image.
/// Returns `Ok(None)` if the image uses dynamic relocations or external dependencies (caller falls
/// back to `dlopen`), or `Ok(Some(ptr))` pointing into an executable `PT_LOAD` segment.
unsafe fn resolve_mapped_get_desc(
    base: *const u8,
    parsed: &ParsedElfSo,
) -> Option<WtStoreGetDescFn> {
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    const DT_PLTRELSZ: u64 = 2;
    const DT_HASH: u64 = 4;
    const DT_STRTAB: u64 = 5;
    const DT_SYMTAB: u64 = 6;
    const DT_RELA: u64 = 7;
    const DT_STRSZ: u64 = 10;
    const DT_SYMENT: u64 = 11;
    const DT_INIT: u64 = 12;
    const DT_REL: u64 = 17;
    const DT_JMPREL: u64 = 23;
    const DT_INIT_ARRAY: u64 = 25;
    const DT_RELR: u64 = 36;

    let (dyn_vaddr, dyn_len) = parsed.dyn_seg?;
    // Ensure `.dynamic` lies completely inside a readable mapped `PT_LOAD` segment.
    let dyn_in_load = parsed.loads.iter().any(|s| {
        (s.flags & 4) != 0
            && dyn_vaddr >= s.vaddr
            && dyn_vaddr
                .checked_add(dyn_len)
                .is_some_and(|e| e <= s.vaddr + s.filesz)
    });
    if !dyn_in_load || dyn_len < 16 {
        return None;
    }
    let dyn_slice = unsafe { std::slice::from_raw_parts(base.add(dyn_vaddr), dyn_len) };

    let mut hash_off = None;
    let mut strtab_off = None;
    let mut symtab_off = None;
    let mut strsz = None;
    let mut syment = None;
    for chunk in dyn_slice.as_chunks::<16>().0 {
        let tag = u64::from_le_bytes(chunk[0..8].try_into().ok()?);
        let val = u64::from_le_bytes(chunk[8..16].try_into().ok()?);
        match tag {
            DT_NULL => break,
            DT_NEEDED | DT_PLTRELSZ | DT_RELA | DT_REL | DT_JMPREL | DT_RELR | DT_INIT
            | DT_INIT_ARRAY => return None,
            DT_HASH => hash_off = usize::try_from(val).ok(),
            DT_STRTAB => strtab_off = usize::try_from(val).ok(),
            DT_SYMTAB => symtab_off = usize::try_from(val).ok(),
            DT_STRSZ => strsz = usize::try_from(val).ok(),
            DT_SYMENT => syment = usize::try_from(val).ok(),
            _ => {}
        }
    }
    if syment? != 24 {
        return None;
    }
    let seg0_end = parsed.loads[0].filesz;
    let hash_off = hash_off?;
    let strtab_off = strtab_off?;
    let symtab_off = symtab_off?;
    let strsz = strsz?;
    if hash_off.checked_add(8)? > seg0_end || strtab_off.checked_add(strsz)? > seg0_end {
        return None;
    }
    let seg0 = unsafe { std::slice::from_raw_parts(base, seg0_end) };
    let nsyms = read_u32_le(seg0, hash_off + 4)? as usize;
    let symtab_end = symtab_off.checked_add(nsyms.checked_mul(24)?)?;
    if symtab_end > seg0_end {
        return None;
    }
    let strtab = &seg0[strtab_off..strtab_off + strsz];
    for sym_idx in 1..nsyms {
        let off = symtab_off + sym_idx * 24;
        let st_name = read_u32_le(seg0, off)? as usize;
        if st_name >= strtab.len() {
            continue;
        }
        let rest = &strtab[st_name..];
        let nul = rest.iter().position(|&b| b == 0)?;
        if &rest[..nul] == b"wt_store_get_desc" {
            let st_value = usize::try_from(read_u64_le(seg0, off + 8)?).ok()?;
            let in_exec = parsed.loads.iter().any(|s| {
                (s.flags & 1) != 0 && st_value >= s.vaddr && st_value < s.vaddr + s.filesz
            });
            if !in_exec {
                return None;
            }
            let fn_ptr = unsafe { base.add(st_value) };
            return Some(unsafe { std::mem::transmute::<*const u8, WtStoreGetDescFn>(fn_ptr) });
        }
    }
    None
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
unsafe fn flush_icache_range(start: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let ctr: u64;
    unsafe {
        std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dmin = 4usize << ((ctr >> 16) & 0xf);
    let imin = 4usize << (ctr & 0xf);
    let beg = start as usize;
    let end = beg.saturating_add(len);
    let mut p = beg & !(dmin - 1);
    while p < end {
        unsafe {
            std::arch::asm!("dc cvau, {}", in(reg) p, options(nostack, preserves_flags));
        }
        p += dmin;
    }
    unsafe {
        std::arch::asm!("dsb ish", options(nostack, preserves_flags));
    }
    let mut p = beg & !(imin - 1);
    while p < end {
        unsafe {
            std::arch::asm!("ic ivau, {}", in(reg) p, options(nostack, preserves_flags));
        }
        p += imin;
    }
    unsafe {
        std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

/// Zero-copy `mmap` loader for a page-aligned `StoreCdylib` ELF64 `.so` inside an open file.
/// Returns `Ok(None)` if the ELF layout is ineligible (caller falls back to `load_so_from_slice`).
#[cfg(target_os = "linux")]
fn load_so_mmap_file(
    engine: &Engine,
    file: Arc<File>,
    so_file_offset: u64,
    so_len: usize,
    reported_image_len: Option<usize>,
) -> Result<LoadedSo> {
    let probe_len = so_len.min(64 + 16 * 56);
    let mut probe = vec![0u8; probe_len];
    file_read_exact_at(&file, &mut probe, so_file_offset)?;
    let parsed = parse_store_elf_headers(&probe, so_len)?;

    let raw_base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            parsed.map_len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if raw_base == libc::MAP_FAILED {
        return Err(Error::msg("mmap reserve for StoreCdylib failed"));
    }
    let region = MmapRegion {
        base: raw_base.cast::<u8>(),
        len: parsed.map_len,
    };

    let page_size = host_page_size();
    let fd = file.as_raw_fd();
    for seg in &parsed.loads {
        if seg.filesz == 0 {
            continue;
        }
        let vaddr_floor = seg.vaddr & !(page_size - 1);
        let delta = seg.vaddr - vaddr_floor;
        let offset_floor = seg.offset - delta;
        debug_assert!(offset_floor.is_multiple_of(page_size));
        let map_len = delta
            .checked_add(seg.filesz)
            .ok_or_else(|| Error::msg("StoreCdylib segment size overflow"))?;
        let dst = unsafe { region.base().add(vaddr_floor) };
        let foff = libc::off_t::try_from(
            so_file_offset
                .checked_add(offset_floor as u64)
                .ok_or_else(|| Error::msg("StoreCdylib mmap file offset overflow"))?,
        )
        .map_err(|_| Error::msg("StoreCdylib mmap file offset overflow"))?;
        let ptr = unsafe {
            libc::mmap(
                dst.cast(),
                map_len,
                elf_flags_to_prot(seg.flags),
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                fd,
                foff,
            )
        };
        if ptr == libc::MAP_FAILED || ptr != dst.cast() {
            return Err(Error::msg("mmap PT_LOAD segment for StoreCdylib failed"));
        }
    }

    let get_desc = unsafe { resolve_mapped_get_desc(region.base(), &parsed) }
        .ok_or_else(|| Error::msg("invalid StoreCdylib dynamic symbol layout"))?;
    let mut desc = StoreModuleDesc::default();
    unsafe {
        get_desc(&mut desc);
    }
    if !is_supported_store_abi(desc.abi_version) {
        return Err(Error::msg(format!(
            "StoreCdylib descriptor ABI mismatch: got {}, expected {STORE_ABI_VERSION}",
            desc.abi_version
        )));
    }

    let code_slot = engine.register_code_range(RegisteredCodeRange {
        code_start: desc.code_start,
        code_end: desc.code_end,
        safepoint_header: desc.safepoint_header,
    })?;
    Ok(LoadedSo {
        code_slot,
        mapping: SoMapping::Mmap {
            region,
            image_len: reported_image_len.unwrap_or(parsed.map_len),
            backing: Some((file, so_file_offset, so_len)),
        },
        desc,
        engine: engine.clone(),
    })
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn validate_jit_writable_segments(parsed: &ParsedElfSo) -> Result<()> {
    // StoreCdylib uses Ctx/Store for mutable runtime state. Its sole writable
    // PT_LOAD contains the six immutable .dynamic entries, with no GuardState.
    // Reject a new writable layout until it has a separate writable mapping.
    for seg in &parsed.loads {
        if seg.flags & 2 != 0
            && (Some((seg.vaddr, seg.filesz)) != parsed.dyn_seg || seg.filesz != 6 * 16)
        {
            return Err(Error::msg(
                "unsupported writable segment in Apple Silicon StoreCdylib",
            ));
        }
    }
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn populate_jit_segments(
    region: &mut MmapRegion,
    parsed: &ParsedElfSo,
    so_bytes: &[u8],
) -> Result<()> {
    validate_jit_writable_segments(parsed)?;
    let segments: Vec<_> = parsed
        .loads
        .iter()
        .map(|seg| {
            let bytes = &so_bytes[seg.offset..seg.offset + seg.filesz];
            (seg.vaddr, bytes, seg.flags & 1 != 0)
        })
        .collect();
    region.write_segments(&segments);
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn populate_segments(region: &MmapRegion, parsed: &ParsedElfSo, so_bytes: &[u8]) -> Result<()> {
    let page_size = host_page_size();
    for seg in &parsed.loads {
        if seg.filesz == 0 {
            continue;
        }
        let vaddr_floor = seg.vaddr & !(page_size - 1);
        let delta = seg.vaddr - vaddr_floor;
        let seg_map_len = delta
            .checked_add(seg.filesz)
            .and_then(|n| align_up(n, page_size))
            .ok_or_else(|| Error::msg("StoreCdylib segment size overflow"))?;
        let page_dst = unsafe { region.base().add(vaddr_floor) };
        let copy_dst = unsafe { region.base().add(seg.vaddr) };
        #[cfg(unix)]
        {
            let rc = unsafe {
                libc::mprotect(
                    page_dst.cast(),
                    seg_map_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            };
            if rc != 0 {
                return Err(Error::msg("mprotect RW for StoreCdylib segment failed"));
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    so_bytes.as_ptr().add(seg.offset),
                    copy_dst,
                    seg.filesz,
                );
            }
            #[cfg(target_arch = "aarch64")]
            if (seg.flags & 1) != 0 {
                unsafe { flush_icache_range(copy_dst, seg.filesz) };
            }
            let rc = unsafe {
                libc::mprotect(page_dst.cast(), seg_map_len, elf_flags_to_prot(seg.flags))
            };
            if rc != 0 {
                return Err(Error::msg("mprotect final prot for StoreCdylib failed"));
            }
        }
        #[cfg(windows)]
        {
            if !unsafe { crate::os_windows::commit_rw_pages(page_dst.cast(), seg_map_len) } {
                return Err(Error::msg(
                    "VirtualAlloc MEM_COMMIT RW for StoreCdylib segment failed",
                ));
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    so_bytes.as_ptr().add(seg.offset),
                    copy_dst,
                    seg.filesz,
                );
            }
            if !unsafe {
                crate::os_windows::protect_pages(
                    page_dst.cast(),
                    seg_map_len,
                    elf_flags_to_win_protect(seg.flags),
                )
            } {
                return Err(Error::msg(
                    "VirtualProtect final prot for StoreCdylib failed",
                ));
            }
            if (seg.flags & 1) != 0 {
                unsafe {
                    crate::os_windows::flush_instruction_cache(copy_dst.cast(), seg.filesz);
                }
            }
        }
    }

    Ok(())
}

/// Direct anonymous virtual-memory loader for an in-memory `StoreCdylib` ELF64 `.so` slice
/// (avoids `/dev/shm` tmpfs copies and glibc `dlopen` global lock contention, and enables
/// zero-relocation SysV ELF64 execution directly on Windows x86-64 without `LoadLibrary`).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn load_so_mmap_slice(
    engine: &Engine,
    so_bytes: &[u8],
    backing: Option<(Arc<File>, u64, usize)>,
    reported_image_len: Option<usize>,
) -> Result<LoadedSo> {
    let parsed = parse_store_elf_headers(so_bytes, so_bytes.len())?;
    let image_len = reported_image_len.unwrap_or(parsed.map_len);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let region = {
        let mut region = MmapRegion::allocate(parsed.map_len.max(image_len))?;
        populate_jit_segments(&mut region, &parsed, so_bytes)?;
        region
    };
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let region = {
        #[cfg(unix)]
        let raw_base = {
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    parsed.map_len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(Error::msg(format!(
                    "mmap for StoreCdylib slice failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            p
        };
        #[cfg(windows)]
        let raw_base = {
            let p = unsafe { crate::os_windows::reserve_region(parsed.map_len) };
            if p.is_null() {
                return Err(Error::msg(format!(
                    "VirtualAlloc reserve for StoreCdylib slice failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            p
        };
        let region = MmapRegion {
            base: raw_base.cast::<u8>(),
            len: parsed.map_len,
        };
        populate_segments(&region, &parsed, so_bytes)?;
        region
    };

    let get_desc = unsafe { resolve_mapped_get_desc(region.base(), &parsed) }
        .ok_or_else(|| Error::msg("invalid StoreCdylib dynamic symbol layout"))?;
    let mut desc = StoreModuleDesc::default();
    unsafe {
        get_desc(&mut desc);
    }
    if !is_supported_store_abi(desc.abi_version) {
        return Err(Error::msg(format!(
            "StoreCdylib descriptor ABI mismatch: got {}, expected {STORE_ABI_VERSION}",
            desc.abi_version
        )));
    }

    let code_slot = engine.register_code_range(RegisteredCodeRange {
        code_start: desc.code_start,
        code_end: desc.code_end,
        safepoint_header: desc.safepoint_header,
    })?;
    Ok(LoadedSo {
        code_slot,
        mapping: SoMapping::Mmap {
            region,
            image_len,
            backing,
        },
        desc,
        engine: engine.clone(),
    })
}

fn load_so_from_slice(
    engine: &Engine,
    so_bytes: &[u8],
    backing: Option<(Arc<File>, u64, usize)>,
    reported_image_len: Option<usize>,
) -> Result<LoadedSo> {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        load_so_mmap_slice(engine, so_bytes, backing, reported_image_len)
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    {
        parse_store_elf_headers(so_bytes, so_bytes.len())?;
        load_so_dlopen(engine, so_bytes, backing)
    }
}

fn engine_version_bytes(engine: &Engine) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&engine.precompile_compatibility_hash().to_le_bytes());
    match &engine.config().module_version {
        crate::config::ModuleVersionStrategy::WasmtimeVersion => {
            out.extend_from_slice(
                format!(
                    "wtime-store-{}-v{STORE_ABI_VERSION}",
                    std::env::consts::ARCH
                )
                .as_bytes(),
            );
        }
        crate::config::ModuleVersionStrategy::Custom(s) => {
            out.extend_from_slice(s.as_bytes());
        }
        crate::config::ModuleVersionStrategy::None => {}
    }
    out
}

/// Fallback ELF64 `.so` loader using a globally unique tmpfs (`/dev/shm`, fallback `temp_dir`)
/// path + `dlopen`, then immediately unlinking the path once mapped.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn load_so_dlopen(
    engine: &Engine,
    so_bytes: &[u8],
    backing: Option<(Arc<File>, u64, usize)>,
) -> Result<LoadedSo> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = format!("wtime_store_{}_{seq}.so", std::process::id());
    let shm_dir = std::path::Path::new("/dev/shm");
    let path = if shm_dir.is_dir() {
        let p = shm_dir.join(&fname);
        if std::fs::write(&p, so_bytes).is_ok() {
            p
        } else {
            let p2 = std::env::temp_dir().join(&fname);
            std::fs::write(&p2, so_bytes)?;
            p2
        }
    } else {
        let p = std::env::temp_dir().join(&fname);
        std::fs::write(&p, so_bytes)?;
        p
    };
    let cpath = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| Error::msg("invalid so path"))?;
    let dl_handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    // Unlink immediately after dlopen maps the segments so no temp files ever remain on disk.
    let _ = std::fs::remove_file(&path);
    let temp_path: Option<std::path::PathBuf> = None;

    if dl_handle.is_null() {
        let err = unsafe {
            let p = libc::dlerror();
            if p.is_null() {
                "unknown dlopen error".to_string()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        return Err(Error::msg(format!("dlopen StoreCdylib failed: {err}")));
    }

    let sym_name = CString::new("wt_store_get_desc").unwrap();
    let sym = unsafe { libc::dlsym(dl_handle, sym_name.as_ptr()) };
    if sym.is_null() {
        unsafe {
            let _ = libc::dlclose(dl_handle);
        }
        return Err(Error::msg("StoreCdylib missing `wt_store_get_desc` export"));
    }
    let get_desc: WtStoreGetDescFn = unsafe { std::mem::transmute(sym) };
    let mut desc = StoreModuleDesc::default();
    unsafe {
        get_desc(&mut desc);
    }
    if !is_supported_store_abi(desc.abi_version) {
        unsafe {
            let _ = libc::dlclose(dl_handle);
        }
        return Err(Error::msg(format!(
            "StoreCdylib descriptor ABI mismatch: got {}, expected {STORE_ABI_VERSION}",
            desc.abi_version
        )));
    }

    let code_slot = engine
        .register_code_range(RegisteredCodeRange {
            code_start: desc.code_start,
            code_end: desc.code_end,
            safepoint_header: desc.safepoint_header,
        })
        .inspect_err(|_| unsafe {
            libc::dlclose(dl_handle);
        })?;

    Ok(LoadedSo {
        code_slot,
        mapping: SoMapping::Dlopen {
            dl_handle,
            temp_path,
            backing,
        },
        desc,
        engine: engine.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_elf(segs: &[(u32, u64, u64, u64, u64)]) -> Vec<u8> {
        let phoff = 64usize;
        let phnum = segs.len();
        let mut buf = vec![0u8; phoff + phnum * 56];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        let machine = host_elf_machine().expect("supported host arch");
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        buf[54..56].copy_from_slice(&56u16.to_le_bytes());
        buf[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
        for (i, &(flags, offset, vaddr, filesz, memsz)) in segs.iter().enumerate() {
            let base = phoff + i * 56;
            buf[base..base + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
            buf[base + 4..base + 8].copy_from_slice(&flags.to_le_bytes());
            buf[base + 8..base + 16].copy_from_slice(&offset.to_le_bytes());
            buf[base + 16..base + 24].copy_from_slice(&vaddr.to_le_bytes());
            buf[base + 32..base + 40].copy_from_slice(&filesz.to_le_bytes());
            buf[base + 40..base + 48].copy_from_slice(&memsz.to_le_bytes());
        }
        buf
    }

    #[test]
    fn compact_elf_pt_load_compatibility_and_validation() {
        let page = host_page_size() as u64;
        // Standard compact ELF: seg0 at (0, 0), seg1 at (offset=page, vaddr=page + 0x10000).
        // On 4 KiB hosts this is exact (p_offset = 4096, p_vaddr = 0x11000).
        let compact =
            build_synthetic_elf(&[(4, 0, 0, page, page), (5, page, page + 0x10000, page, page)]);
        let parsed =
            parse_store_elf_headers(&compact, (page * 2) as usize).expect("compact ELF must pass");
        assert_eq!(parsed.loads.len(), 2);
        assert_eq!(parsed.loads[1].offset, page as usize);
        assert_eq!(parsed.loads[1].vaddr, (page + 0x10000) as usize);
        assert_eq!(parsed.map_len, (page * 2 + 0x10000) as usize);

        // Sub-page congruent offset/vaddr: (p_vaddr - p_offset) % page == 0, non-overlapping pages.
        let congruent = build_synthetic_elf(&[
            (4, 0, 0, page, page),
            (5, page + 0x200, page + 0x10200, 0x400, 0x400),
        ]);
        let parsed_cong = parse_store_elf_headers(&congruent, (page * 2) as usize)
            .expect("page-congruent compact ELF must pass");
        assert_eq!(parsed_cong.loads[1].offset, (page + 0x200) as usize);
        assert_eq!(parsed_cong.loads[1].vaddr, (page + 0x10200) as usize);

        // Misaligned (p_vaddr - p_offset) % page_size != 0 -> rejected.
        let misaligned = build_synthetic_elf(&[
            (4, 0, 0, page, page),
            (5, page, page + 0x10000 + 16, page, page),
        ]);
        assert!(parse_store_elf_headers(&misaligned, (page * 2) as usize).is_err());

        // p_vaddr < p_offset -> rejected.
        let vaddr_lt_off =
            build_synthetic_elf(&[(4, 0, 0, page, page), (5, page * 2, page, page, page)]);
        assert!(parse_store_elf_headers(&vaddr_lt_off, (page * 3) as usize).is_err());

        // Overlapping virtual pages (seg0 ends mid-page 1, seg1 starts later in page 1) -> rejected.
        let overlap = build_synthetic_elf(&[
            (4, 0, 0, page + 64, page + 64),
            (5, page + 128, page + 128, 256, 256),
        ]);
        assert!(parse_store_elf_headers(&overlap, (page * 2) as usize).is_err());

        // Non-zero seg0 file offset -> rejected.
        let bad_seg0 = build_synthetic_elf(&[
            (4, page, 0, page, page),
            (5, page * 2, page * 2, page, page),
        ]);
        assert!(parse_store_elf_headers(&bad_seg0, (page * 3) as usize).is_err());

        // W^X and unreadable seg0 still rejected.
        let wx =
            build_synthetic_elf(&[(4, 0, 0, page, page), (7, page, page + 0x10000, page, page)]);
        assert!(
            parse_store_elf_headers(&wx, (page * 2) as usize)
                .unwrap_err()
                .to_string()
                .contains("writable executable")
        );
        let unreadable =
            build_synthetic_elf(&[(0, 0, 0, page, page), (5, page, page + 0x10000, page, page)]);
        assert!(
            parse_store_elf_headers(&unreadable, (page * 2) as usize)
                .unwrap_err()
                .to_string()
                .contains("must be readable")
        );
    }

    #[test]
    fn aarch64_compact_store_elf_layout_across_page_sizes() {
        const EM_AARCH64: u16 = 183;
        let opts = wtime_aot::aarch64::A64CompileOptions {
            target: X64Target::StoreCdylib,
            jobs: 1,
            ..wtime_aot::aarch64::A64CompileOptions::default()
        };

        // Case 1: small module where seg0 ends well below 4 KiB (so seg1 has offset=0x1000,
        // vaddr=0x11000: page_off=0x1000 is non-zero mod 16 KiB and 64 KiB).
        let small_wasm = wat::parse_str(
            r#"(module
                (func (export "add") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    i32.add)
            )"#,
        )
        .expect("parse small wat");

        // Case 2: module with > 64 KiB passive data in .rodata so seg0 spans past 0x10000
        // and exercises non-zero offset_floor across 4 KiB, 16 KiB, and 64 KiB pages.
        let big_payload = "A".repeat(70 * 1024);
        let big_wasm = wat::parse_str(format!(
            r#"(module
                (memory 2)
                (data "{big_payload}")
                (func (export "ping") (result i32) i32.const 42)
            )"#
        ))
        .expect("parse big wat");

        for (label, wasm) in [("small", small_wasm), ("large-rodata", big_wasm)] {
            let so = wtime_aot::aarch64::compile_wasm_to_aarch64_so(&wasm, &opts)
                .unwrap_or_else(|e| panic!("compile {label} aarch64 StoreCdylib failed: {e}"));

            for page_size in [4096usize, 16384, 65536] {
                let parsed = parse_store_elf_headers_for(&so, so.len(), EM_AARCH64, page_size)
                    .unwrap_or_else(|e| {
                        panic!(
                            "{label} AArch64 compact ELF failed validation for page_size={page_size}: {e}"
                        )
                    });
                assert_eq!(
                    parsed.loads.len(),
                    3,
                    "{label}: expected 3 PT_LOAD segments"
                );
                assert!(parsed.dyn_seg.is_some(), "{label}: expected PT_DYNAMIC");
                validate_jit_writable_segments(&parsed).unwrap_or_else(|e| {
                    panic!(
                        "{label} Apple Silicon JIT segment check failed for page_size={page_size}: {e}"
                    )
                });

                // Compact ELF property: seg1 file offset is 4 KiB-aligned while vaddr separates by 64 KiB.
                assert_eq!(parsed.loads[1].offset % 0x1000, 0);
                assert_eq!(
                    (parsed.loads[1].vaddr - parsed.loads[1].offset) % 0x10000,
                    0
                );

                // Verify mmap file + anonymous + JIT segment mapping math for this page size.
                let mut prev_page_end = 0usize;
                let mut image = vec![0u8; parsed.map_len];
                for seg in &parsed.loads {
                    assert_eq!(seg.vaddr % page_size, seg.offset % page_size);
                    let vaddr_floor = seg.vaddr & !(page_size - 1);
                    let delta = seg.vaddr - vaddr_floor;
                    let offset_floor = seg.offset.checked_sub(delta).expect("offset_floor");
                    assert_eq!(offset_floor % page_size, 0);
                    let seg_map_len = align_up(delta + seg.filesz, page_size).expect("seg_map_len");
                    assert!(vaddr_floor >= prev_page_end, "segments overlap page range");
                    assert!(vaddr_floor + seg_map_len <= parsed.map_len);
                    assert!(seg.offset + seg.filesz <= so.len());
                    image[seg.vaddr..seg.vaddr + seg.filesz]
                        .copy_from_slice(&so[seg.offset..seg.offset + seg.filesz]);
                    prev_page_end = vaddr_floor + seg_map_len;
                }

                // Verify `resolve_mapped_get_desc` resolves `wt_store_get_desc` into RX `.text`
                // on the mapped image without executing the AArch64 code on non-AArch64 hosts.
                let resolved = unsafe { resolve_mapped_get_desc(image.as_ptr(), &parsed) }
                    .unwrap_or_else(|| {
                        panic!(
                            "{label}: failed to resolve wt_store_get_desc for page_size={page_size}"
                        )
                    });
                let sym_vaddr = (resolved as usize) - (image.as_ptr() as usize);
                let text_seg = &parsed.loads[1];
                assert!(
                    sym_vaddr >= text_seg.vaddr && sym_vaddr < text_seg.vaddr + text_seg.filesz,
                    "{label}: wt_store_get_desc vaddr {sym_vaddr:#x} outside .text"
                );
                assert_eq!(
                    sym_vaddr % 4,
                    0,
                    "{label}: AArch64 entry must be 4-byte aligned"
                );
            }
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn elf_gnu_build_id_note_parser_handles_multiple_notes_and_linux_exe() {
        let mut notes = Vec::new();
        // First note: dummy non-build-id note (type 1, name "AB\0", desc 3 bytes, 4-byte aligned).
        notes.extend_from_slice(&3u32.to_le_bytes());
        notes.extend_from_slice(&3u32.to_le_bytes());
        notes.extend_from_slice(&1u32.to_le_bytes());
        notes.extend_from_slice(b"AB\0\0");
        notes.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0x00]);
        // Second note: NT_GNU_BUILD_ID (type 3, name "GNU\0", 20-byte SHA-1 build id).
        let expected: Vec<u8> = (0u8..20u8).collect();
        notes.extend_from_slice(&4u32.to_le_bytes());
        notes.extend_from_slice(&(expected.len() as u32).to_le_bytes());
        notes.extend_from_slice(&3u32.to_le_bytes());
        notes.extend_from_slice(b"GNU\0");
        notes.extend_from_slice(&expected);
        assert_eq!(find_gnu_build_id_in_note_segment(&notes, 4), Some(expected));
        // Truncated note returns None cleanly.
        assert_eq!(
            find_gnu_build_id_in_note_segment(&notes[..notes.len() - 1], 4),
            None
        );
        // Exercise host_cache_salt() stability (and on Linux verify /proc/self/exe note scan works).
        let salt1 = host_cache_salt();
        let salt2 = host_cache_salt();
        assert_eq!(salt1, salt2);
        assert_ne!(salt1, [0u8; 32]);
        #[cfg(target_os = "linux")]
        {
            let exe = File::open("/proc/self/exe").expect("open /proc/self/exe");
            // Rust/GNU ld test binaries on Linux normally include NT_GNU_BUILD_ID;
            // even if stripped/disabled, read_elf_gnu_build_id must never panic.
            if let Some(id) = read_elf_gnu_build_id(&exe) {
                assert!(!id.is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn perf_map_open_rejects_special_files_and_sanitizes_control_bytes() {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let dir = std::env::temp_dir().join(format!(
            "wtime-perf-unit-{}-{}",
            std::process::id(),
            NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Symlink -> rejected.
        let target = dir.join("target");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("symlink.map");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_verified_tmp_profiler_file(link.to_str().unwrap()).is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        // 2. FIFO without reader -> rejected without blocking; FIFO with open reader -> rejected by fstat.
        let fifo = dir.join("fifo.map");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(open_verified_tmp_profiler_file(fifo.to_str().unwrap()).is_none());
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert!(open_verified_tmp_profiler_file(fifo.to_str().unwrap()).is_none());
        drop(_reader);

        // 3. Hardlink (`nlink > 1`) -> rejected.
        let hard_a = dir.join("hard_a");
        let hard_b = dir.join("hard_b");
        std::fs::write(&hard_a, "x").unwrap();
        std::fs::hard_link(&hard_a, &hard_b).unwrap();
        assert!(open_verified_tmp_profiler_file(hard_b.to_str().unwrap()).is_none());

        // 4. Directory -> rejected.
        let subdir = dir.join("subdir.map");
        std::fs::create_dir(&subdir).unwrap();
        assert!(open_verified_tmp_profiler_file(subdir.to_str().unwrap()).is_none());

        // 5. Fresh regular file -> accepted with private 0o600 permissions.
        let good = dir.join("good.map");
        let file = open_verified_tmp_profiler_file(good.to_str().unwrap())
            .expect("fresh regular file should open cleanly");
        let meta = file.metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        drop(file);

        // 6. Control-character sanitization replaces all `b < 0x20 || b == 0x7f` with `_`.
        let mut out = String::new();
        push_sanitized_perf_symbol(&mut out, "a\nb\rc\0d\x1fe\x7ff λ");
        assert_eq!(out, "a_b_c_d_e_f λ");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_isa_envelope_roundtrip_and_subset_check() {
        let engine_native = Engine::default();
        let mut cfg_portable = crate::Config::new();
        cfg_portable
            .target_cpu("portable")
            .expect("valid portable target");
        let engine_portable = Engine::new(&cfg_portable).expect("portable engine");
        assert_eq!(
            engine_portable.precompile_compatibility_hash(),
            engine_native.precompile_compatibility_hash(),
            "target_cpu must not diverge precompile_compatibility_hash"
        );
        assert_eq!(engine_portable.inner.compile_isa_mask, 0);

        let mut bad_cfg = crate::Config::new();
        assert!(bad_cfg.target_cpu("not-a-real-cpu").is_err());

        // Minimal Wasm module exporting `(func (export "add") (param i32 i32) (result i32) ...)`
        let wasm: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f,
            0x7f, 0x01, 0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd',
            0x00, 0x00, 0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
        ];

        // Load the portable artifact on a native engine, including hosts with a wider ISA.
        let portable_bytes = engine_portable
            .precompile_module(wasm)
            .expect("precompile portable");
        let expected_sha = Some(crate::bundle::sha256_digest(wasm));
        let (_, _, parsed_portable_sha, parsed_portable_isa) =
            parse_serialized_envelope_slice(&engine_native, &portable_bytes)
                .expect("parse portable envelope");
        assert_eq!(parsed_portable_sha, expected_sha);
        assert_eq!(parsed_portable_isa, 0);
        let loaded_portable = unsafe { Module::deserialize(&engine_native, &portable_bytes) }
            .expect("native engine must load portable artifact");
        assert_eq!(loaded_portable.inner.required_isa, 0);
        let reserialized = loaded_portable
            .serialize()
            .expect("re-serialize portable module");
        let (_, _, re_sha, re_isa) = parse_serialized_envelope_slice(&engine_native, &reserialized)
            .expect("parse re-serialized envelope");
        assert_eq!(re_sha, expected_sha);
        assert_eq!(re_isa, 0, "Module::serialize must preserve required_isa");

        #[cfg(target_arch = "x86_64")]
        {
            let mut cfg_v3 = crate::Config::new();
            cfg_v3.target_cpu("x86-64-v3").expect("valid x86-64-v3");
            let engine_v3 = Engine::new(&cfg_v3).expect("v3 engine");
            let expected_v3 = X64_ISA_ABM_BMI1 | X64_ISA_BMI2 | X64_ISA_AVX2;
            assert_eq!(engine_v3.inner.compile_isa_mask, expected_v3);
            let v3_bytes = engine_v3
                .precompile_module(wasm)
                .expect("precompile x86-64-v3");
            if (expected_v3 & !host_isa_mask()) == 0 {
                let loaded_v3 = unsafe { Module::deserialize(&engine_native, &v3_bytes) }
                    .expect("v3+ host must load x86-64-v3 artifact");
                assert_eq!(loaded_v3.inner.required_isa, expected_v3);
                let mut store = crate::Store::new(&engine_native, ());
                let inst = crate::Instance::new(&mut store, &loaded_v3, &[]).expect("instantiate");
                let add = inst
                    .get_typed_func::<(i32, i32), i32>(&mut store, "add")
                    .expect("add export");
                assert_eq!(add.call(&mut store, (19, 23)).expect("call add"), 42);
            }
        }

        // Patching required_isa to an unsupported feature bit must fail cleanly on both slice and file paths.
        let mut unsupported = portable_bytes.clone();
        let isa_off = unsupported.len() - 24;
        unsupported[isa_off..isa_off + 4].copy_from_slice(&(1u32 << 31).to_le_bytes());
        let err = unsafe { Module::deserialize(&engine_native, &unsupported) }
            .expect_err("unsupported ISA bit must be rejected");
        assert!(
            err.to_string().contains("unsupported host CPU features"),
            "unexpected error: {err}"
        );

        let tmp = std::env::temp_dir().join(format!(
            "wtime_isa_test_{}_{}.wtms",
            std::process::id(),
            NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&tmp, &unsupported).expect("write temp artifact");
        let file = std::fs::File::open(&tmp).expect("open temp artifact");
        let file_err = unsafe { Module::deserialize_open_file(&engine_native, file) }
            .expect_err("file deserialize must reject unsupported ISA bit");
        let _ = std::fs::remove_file(&tmp);
        assert!(
            file_err
                .to_string()
                .contains("unsupported host CPU features"),
            "unexpected file error: {file_err}"
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn configurable_x64_fn_limits_enforce_and_raise_block_cap() {
        let mut cfg_bad = crate::Config::new();
        assert!(cfg_bad.max_blocks_per_fn(0).is_err());
        assert!(cfg_bad.max_blocks_per_fn(usize::MAX).is_err());

        // Build a tiny Wasm function with 12 `if/end` pairs (>20 basic blocks).
        let mut wat =
            String::from("(module (func (export \"f\") (param i32) (result i32) (local i32)");
        for _ in 0..12 {
            wat.push_str(
                "(local.get 0) (if (then (local.set 1 (i32.add (local.get 1) (i32.const 1)))))",
            );
        }
        wat.push_str("(local.get 1)))");
        let wasm = wat::parse_str(&wat).expect("parse wat");

        let mut tight = crate::Config::new();
        tight.max_blocks_per_fn(8).expect("valid tight cap");
        let tight_engine = Engine::new(&tight).expect("tight engine");
        let err = Module::new(&tight_engine, &wasm).expect_err("8-block cap must reject");
        assert!(
            err.to_string().contains("basic blocks exceed cap 8"),
            "unexpected error: {err}"
        );

        let mut raised = crate::Config::new();
        raised.max_blocks_per_fn(128).expect("valid raised cap");
        let raised_engine = Engine::new(&raised).expect("raised engine");
        let module = Module::new(&raised_engine, &wasm).expect("128-block cap must accept");
        let mut store = crate::Store::new(&raised_engine, ());
        let inst = crate::Instance::new(&mut store, &module, &[]).expect("instantiate");
        let f = inst
            .get_typed_func::<i32, i32>(&mut store, "f")
            .expect("export f");
        assert_eq!(f.call(&mut store, 1).expect("call f"), 12);

        // Raising max_blocks_per_fn above the default proportionally scales sibling caps.
        let mut big = crate::Config::new();
        big.max_blocks_per_fn(1_048_576).expect("valid 4x cap");
        let big_engine = Engine::new(&big).expect("big engine");
        assert_eq!(big_engine.inner.x64_fn_limits.max_blocks_per_fn, 1_048_576);
        assert_eq!(big_engine.inner.x64_fn_limits.max_ir_vals_per_fn, 4_000_000);
        assert_eq!(
            big_engine.inner.x64_fn_limits.max_val_pool_per_fn,
            8_000_000
        );
    }
}
