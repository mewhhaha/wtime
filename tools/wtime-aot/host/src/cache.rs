//! Hardened on-disk precompiled native artifact cache (`.wtaot`) for [`crate::Module::new`].
//!
//! Security and durability properties:
//! - Deterministic SHA-256 cache key covering the full Engine configuration fingerprint
//!   (optimization level, security/Spectre mitigations, guard pages, fuel, epoch interruption,
//!   full `WTPGO2` PGO profile including polymorphic targets, edge weights, and `hot_threshold`,
//!   cross-module inlines, debug info, incremental GC, stack switching, Wasm features, host ISA,
//!   and compiler build salt), `STORE_ABI_VERSION`, target triple, context restore policy,
//!   placement order, and raw Wasm bytes.
//! - Directory hardening on Unix: normalizes trailing path separators and terminal `.` components
//!   before validation, enforces `0o700` owner-only permissions, rejects symlinks via
//!   `symlink_metadata` + `O_NOFOLLOW | O_DIRECTORY`, and anchors all file operations to a verified
//!   open directory descriptor (`openat` / `renameat` / `unlinkat`) to eliminate TOCTOU races.
//! - Directory hardening on Windows: normalizes trailing `\` / `/` separators and terminal `.`
//!   components (preserving volume GUID roots `\\?\Volume{GUID}\`), walks every ancestor and leaf
//!   component handle-relatively via `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT)` to
//!   reject reparse points/junctions/symlinks anywhere along the path, creates fresh cache
//!   directories with explicit `TokenUser` owner + `SE_DACL_PROTECTED` owner-only DACL, isolates
//!   pre-existing unprotected directories into a fresh private hardened subdirectory without calling
//!   `SetSecurityInfo` on the shared directory, anchors file opens and temp creation to the verified
//!   directory handle via `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT |
//!   FILE_NON_DIRECTORY_FILE)`, verifies `NumberOfLinks == 1` + `TokenUser` owner +
//!   `SE_DACL_PROTECTED` explicit owner-only DACL on loads, and atomically publishes artifacts via
//!   `NtSetInformationFile(FileRenameInformationEx)` with safe verified-target fallback on volumes
//!   lacking `FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE`.
//! - Integrity verification: every `.wtaot` artifact carries a 120-byte header with magic
//!   `"WTAOTC01"`, format version, `STORE_ABI_VERSION`, 32-byte engine config fingerprint,
//!   32-byte cache key, and 32-byte SHA-256 digest over the serialized `WTMS0002` payload, with a
//!   strict 512 MiB cap enforced on both bounded streaming reads and envelope publication.
//! - Corrupt, tampered, symlinked, or mismatched cache entries are rejected without loading and
//!   automatically recovered by clean recompilation + atomic read-only replacement.
//! - Other non-Unix/non-Windows targets: on-disk cache loading and publication are bypassed
//!   cleanly (lookup returns `Ok(None)` and store is an `Ok(())` no-op).

use std::path::Path;
#[cfg(any(unix, windows))]
use std::sync::atomic::AtomicU64;

use sha2::{Digest, Sha256};
use wtime_aot::x64::store_rt::STORE_ABI_VERSION;

use crate::config::{Engine, ModuleVersionStrategy};
use crate::error::Result;
use crate::module::{Module, compile_wasm_so, host_cache_salt};

/// On-disk artifact cache envelope magic (`"WTAOTC01"`).
#[cfg(any(unix, windows, test))]
const CACHE_MAGIC: [u8; 8] = *b"WTAOTC01";
/// Current `.wtaot` envelope format version.
#[cfg(any(unix, windows, test))]
const CACHE_FORMAT_VERSION: u32 = 1;
/// Fixed header byte size:
/// `magic(8) + version(4) + abi(4) + engine_fp(32) + cache_key(32) + payload_sha256(32) + payload_len(8) = 120`.
#[cfg(any(unix, windows, test))]
const CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 32 + 32 + 32 + 8;
/// Defensive upper bound on a cached `.wtaot` artifact (512 MiB), enforced on both reads and writes.
#[cfg(any(unix, windows, test))]
const MAX_CACHED_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;

#[cfg(any(unix, windows))]
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

mod bundle_build_id {
    include!(concat!(env!("OUT_DIR"), "/bundle_build_id.rs"));
}

fn target_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Hashes every Engine, target, ABI, ISA, compiler-build, PGO (`WTPGO2`), and cross-module-inline
/// setting that affects generated native machine code or runtime ABI compatibility.
///
/// Deliberately excludes [`host_cache_salt`] (which hashes the embedding executable) so portable
/// `.cwasm` bundles built by one executable (e.g. `wtime-run compile`) remain compatible with any
/// consumer executable linked against the same `wtime-aot-host` build.
fn hash_engine_codegen_config(h: &mut Sha256, engine: &Engine) {
    let c = engine.config();
    h.update(STORE_ABI_VERSION.to_le_bytes());
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update([0u8]);
    h.update(bundle_build_id::BUNDLE_COMPILER_BUILD_SHA256);
    let triple = target_triple();
    h.update((triple.len() as u32).to_le_bytes());
    h.update(triple.as_bytes());
    h.update(engine.precompile_compatibility_hash().to_le_bytes());

    // Host CPU ISA capabilities affecting emitted instructions.
    #[cfg(target_arch = "x86_64")]
    {
        let isa_bits: u8 = u8::from(
            std::is_x86_feature_detected!("lzcnt") && std::is_x86_feature_detected!("bmi1"),
        ) | (u8::from(std::is_x86_feature_detected!("bmi2")) << 1)
            | (u8::from(std::is_x86_feature_detected!("avx2")) << 2)
            | (u8::from(crate::module::host_has_avx512()) << 3);
        h.update(b"x64-isa");
        h.update([isa_bits]);
    }
    #[cfg(target_arch = "aarch64")]
    {
        h.update(b"a64-neon-v1");
    }

    // Compilation & optimization knobs.
    h.update([c.opt_level as u8]);
    h.update([c.regalloc_algorithm as u8]);
    h.update([c.inlining as u8]);
    h.update([c.collector.map_or(0xff, |v| v as u8)]);
    h.update([u8::from(c.gc_support)]);

    // All WebAssembly proposal / feature flags.
    let feature_flags: [u8; 17] = [
        u8::from(c.wasm_reference_types),
        u8::from(c.wasm_function_references),
        u8::from(c.wasm_gc),
        u8::from(c.wasm_exceptions),
        u8::from(c.wasm_threads),
        u8::from(c.shared_memory),
        u8::from(c.wasm_memory_views),
        u8::from(c.wasm_multi_memory),
        u8::from(c.wasm_tail_call),
        u8::from(c.wasm_branch_hinting),
        u8::from(c.wasm_simd),
        u8::from(c.wasm_relaxed_simd),
        u8::from(c.wasm_memory64),
        u8::from(c.wasm_custom_page_sizes),
        u8::from(c.wasm_custom_descriptors),
        u8::from(c.wasm_stack_switching),
        u8::from(c.debug_info),
    ];
    h.update(feature_flags);

    // Security mitigations, guard pages, metering, GC, and isolation settings.
    h.update([
        u8::from(c.spectre_mitigations),
        u8::from(c.consume_fuel),
        u8::from(c.epoch_interruption),
        u8::from(c.incremental_gc_marking),
        c.memory_protection_keys as u8,
    ]);
    h.update((c.incremental_gc_mark_slice_objects as u64).to_le_bytes());
    h.update(c.memory_reservation.to_le_bytes());
    h.update(c.memory_guard_size.to_le_bytes());
    h.update(c.gc_heap_initial_size.to_le_bytes());
    h.update(c.gc_heap_reservation.to_le_bytes());
    h.update(c.gc_heap_guard_size.to_le_bytes());

    // Module version strategy.
    match &c.module_version {
        ModuleVersionStrategy::WasmtimeVersion => h.update([0u8]),
        ModuleVersionStrategy::Custom(s) => {
            h.update([1u8]);
            h.update((s.len() as u32).to_le_bytes());
            h.update(s.as_bytes());
        }
        ModuleVersionStrategy::None => h.update([2u8]),
    }

    // Optional PGO profile (full `WTPGO2` including ranked polymorphic targets, edge weights,
    // and all codegen-affecting derived thresholds).
    match &c.pgo_profile {
        Some(prof) => {
            match prof.to_v2_bytes() {
                Ok(v2_bytes) => {
                    h.update([1u8]);
                    h.update((v2_bytes.len() as u64).to_le_bytes());
                    h.update(&v2_bytes);
                }
                Err(_) => {
                    // Fallback deterministic encoding of every profile field if `to_v2_bytes`
                    // rejects a manually constructed oversized profile.
                    h.update([2u8]);
                    h.update(prof.module_hash_lo.to_le_bytes());
                    h.update((prof.func_counts.len() as u64).to_le_bytes());
                    for &cnt in &prof.func_counts {
                        h.update(cnt.to_le_bytes());
                    }
                    h.update((prof.ci_sites.len() as u64).to_le_bytes());
                    for site in &prof.ci_sites {
                        h.update(site.total_hits.to_le_bytes());
                        h.update(site.top_hits.to_le_bytes());
                        h.update(site.top_target.to_le_bytes());
                        for &(tf, th) in &site.targets {
                            h.update(tf.to_le_bytes());
                            h.update(th.to_le_bytes());
                        }
                    }
                    h.update((prof.edge_counts.len() as u64).to_le_bytes());
                    for (&(func_bi, src_bb, dst_bb), &cnt) in &prof.edge_counts {
                        h.update(func_bi.to_le_bytes());
                        h.update(src_bb.to_le_bytes());
                        h.update(dst_bb.to_le_bytes());
                        h.update(cnt.to_le_bytes());
                    }
                }
            }
            // Include every metadata/threshold field that codegen queries directly.
            h.update(prof.n_defs.to_le_bytes());
            h.update(prof.n_ci_sites.to_le_bytes());
            h.update(prof.total_func_calls.to_le_bytes());
            h.update(prof.hot_threshold.to_le_bytes());
            h.update(prof.digest);
        }
        None => h.update([0u8]),
    }

    // Optional cross-module pure-leaf inlines.
    h.update((c.cross_module_inlines.len() as u32).to_le_bytes());
    for cm in &c.cross_module_inlines {
        h.update(cm.import_idx.to_le_bytes());
        h.update(cm.export_func_idx.to_le_bytes());
        h.update((cm.wasm_body_module_bytes.len() as u64).to_le_bytes());
        h.update(Sha256::digest(&cm.wasm_body_module_bytes));
    }
}

/// Computes a deterministic cross-binary 32-byte SHA-256 fingerprint for portable `.cwasm`
/// component bundles (`WTCMP01\0`).
///
/// Covers `STORE_ABI_VERSION`, `wtime-aot` + `wtime-aot-host` compile-time build identity, target
/// triple, host CPU ISA, and every Engine/WTPGO2/security/feature setting, WITHOUT incorporating
/// [`host_cache_salt`] so producer and consumer executables linked against the same
/// `wtime-aot-host` build interoperate seamlessly.
pub(crate) fn bundle_config_fingerprint(engine: &Engine) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"WTIME-AOT-BUNDLE-FP-V1\0");
    hash_engine_codegen_config(&mut h, engine);
    h.finalize().into()
}

/// Computes a deterministic 32-byte SHA-256 fingerprint for the local on-disk `.wtaot` artifact
/// cache (`WTAOTC01`), incorporating the executable-specific [`host_cache_salt`] in addition to
/// every Engine code-generation and runtime compatibility setting.
pub(crate) fn engine_config_fingerprint(engine: &Engine) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"WTIME-AOT-ARTIFACT-CACHE-FP-V2\0");
    h.update(host_cache_salt());
    hash_engine_codegen_config(&mut h, engine);
    h.finalize().into()
}

/// Computes the deterministic 32-byte on-disk cache key:
/// `SHA-256(engine_config_fingerprint || abi_version || target_triple || policy || order || wasm_bytes)`.
pub(crate) fn compute_cache_key(
    engine_fp: &[u8; 32],
    wasm_bytes: &[u8],
    policy: crate::StoreContextRestore,
    defined_order: &[u32],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"WTIME-AOT-ARTIFACT-KEY-V1\0");
    h.update(engine_fp);
    h.update(STORE_ABI_VERSION.to_le_bytes());
    let triple = target_triple();
    h.update((triple.len() as u32).to_le_bytes());
    h.update(triple.as_bytes());
    let policy_tag: u8 = match policy {
        crate::StoreContextRestore::Inline => 0,
        crate::StoreContextRestore::Shared => 1,
    };
    h.update([policy_tag]);
    h.update((defined_order.len() as u32).to_le_bytes());
    for &ord in defined_order {
        h.update(ord.to_le_bytes());
    }
    h.update((wasm_bytes.len() as u64).to_le_bytes());
    h.update(wasm_bytes);
    h.finalize().into()
}

#[cfg(any(unix, windows))]
fn hex_digest(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn ct_eq_32(a: &[u8], b: &[u8; 32]) -> bool {
    if a.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(any(unix, windows, test))]
fn encode_cache_envelope_with_cap(
    engine_fp: &[u8; 32],
    cache_key: &[u8; 32],
    serialized: &[u8],
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let total_len = CACHE_HEADER_LEN.checked_add(serialized.len())?;
    if total_len > max_bytes {
        return None;
    }
    let payload_sha: [u8; 32] = Sha256::digest(serialized).into();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&CACHE_MAGIC);
    out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&STORE_ABI_VERSION.to_le_bytes());
    out.extend_from_slice(engine_fp);
    out.extend_from_slice(cache_key);
    out.extend_from_slice(&payload_sha);
    out.extend_from_slice(&(serialized.len() as u64).to_le_bytes());
    out.extend_from_slice(serialized);
    Some(out)
}

#[cfg(any(unix, windows))]
fn encode_cache_envelope(
    engine_fp: &[u8; 32],
    cache_key: &[u8; 32],
    serialized: &[u8],
) -> Option<Vec<u8>> {
    encode_cache_envelope_with_cap(engine_fp, cache_key, serialized, MAX_CACHED_ARTIFACT_BYTES)
}

#[cfg(any(unix, windows, test))]
fn read_bounded_stream<R: std::io::Read>(
    reader: R,
    hint_len: usize,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let mut raw = Vec::with_capacity(hint_len.min(max_bytes));
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() < CACHE_HEADER_LEN || raw.len() > max_bytes {
        return None;
    }
    Some(raw)
}

#[cfg(any(unix, windows, test))]
fn verify_cache_envelope<'a>(
    raw: &'a [u8],
    expected_fp: &[u8; 32],
    expected_key: &[u8; 32],
) -> Option<&'a [u8]> {
    if raw.len() < CACHE_HEADER_LEN || raw.len() > MAX_CACHED_ARTIFACT_BYTES {
        return None;
    }
    if raw[0..8] != CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(raw[8..12].try_into().ok()?);
    if version != CACHE_FORMAT_VERSION {
        return None;
    }
    let abi = u32::from_le_bytes(raw[12..16].try_into().ok()?);
    if abi != STORE_ABI_VERSION {
        return None;
    }
    if !ct_eq_32(&raw[16..48], expected_fp) || !ct_eq_32(&raw[48..80], expected_key) {
        return None;
    }
    let expected_sha: [u8; 32] = raw[80..112].try_into().ok()?;
    let payload_len = usize::try_from(u64::from_le_bytes(raw[112..120].try_into().ok()?)).ok()?;
    if CACHE_HEADER_LEN.checked_add(payload_len) != Some(raw.len()) {
        return None;
    }
    let payload = &raw[CACHE_HEADER_LEN..];
    let actual_sha: [u8; 32] = Sha256::digest(payload).into();
    if !ct_eq_32(&actual_sha, &expected_sha) {
        return None;
    }
    Some(payload)
}

#[cfg(unix)]
mod os_impl {
    use std::ffi::{CString, OsStr};
    use std::fs::{DirBuilder, File};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    use super::{
        CACHE_HEADER_LEN, MAX_CACHED_ARTIFACT_BYTES, NEXT_TEMP_SEQ, encode_cache_envelope,
        hex_digest, read_bounded_stream, verify_cache_envelope,
    };
    use crate::config::Engine;
    use crate::error::{Error, Result};
    use crate::module::Module;

    pub(super) struct CacheDirHandle {
        dirfd: OwnedFd,
    }

    /// Strips trailing `/` separators and terminal `.` path components so POSIX symlink
    /// resolution cannot follow a terminal symlink via `/path/to/symlink/` or `/path/to/symlink/.`
    /// past `symlink_metadata` and `O_NOFOLLOW | O_DIRECTORY`.
    pub(super) fn normalize_cache_dir_path(dir: &Path) -> Result<PathBuf> {
        let mut bytes = dir.as_os_str().as_bytes();
        if bytes.is_empty() {
            return Err(Error::msg(
                "artifact cache directory path must not be empty",
            ));
        }
        if bytes.contains(&0) {
            return Err(Error::msg(
                "artifact cache directory path contains NUL byte",
            ));
        }
        loop {
            let prev_len = bytes.len();
            while bytes.len() > 1 && bytes.ends_with(b"/") {
                bytes = &bytes[..bytes.len() - 1];
            }
            if bytes.len() > 2 && bytes.ends_with(b"/.") {
                bytes = &bytes[..bytes.len() - 2];
            } else if bytes == b"/." {
                bytes = b"/";
            }
            if bytes.len() == prev_len {
                break;
            }
        }
        Ok(PathBuf::from(OsStr::from_bytes(bytes)))
    }

    pub(super) fn open_hardened_dir(dir: &Path) -> Result<CacheDirHandle> {
        let dir = normalize_cache_dir_path(dir)?;
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::msg("artifact cache directory must not be a symlink"));
                }
                if !meta.is_dir() {
                    return Err(Error::msg("artifact cache path is not a directory"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|err| {
                        Error::msg(format!(
                            "failed to create artifact cache directory '{}': {err}",
                            dir.display()
                        ))
                    })?;
            }
            Err(e) => {
                return Err(Error::msg(format!(
                    "failed to inspect artifact cache directory '{}': {e}",
                    dir.display()
                )));
            }
        }

        let c_dir = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| Error::msg("artifact cache directory path contains NUL byte"))?;
        // SAFETY: `c_dir` is a valid NUL-terminated normalized path with no trailing `/` or `.`;
        // `O_NOFOLLOW | O_DIRECTORY` fails closed with `ELOOP` if the leaf is a symlink.
        let fd = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(Error::msg(format!(
                "failed to open hardened artifact cache directory '{}': {err}",
                dir.display()
            )));
        }
        // SAFETY: `fd >= 0` is a freshly opened owned descriptor.
        let dirfd = unsafe { OwnedFd::from_raw_fd(fd) };

        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dirfd` is a valid open descriptor and `st` is valid for writes.
        if unsafe { libc::fstat(dirfd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(Error::msg(format!(
                "fstat failed on artifact cache directory: {err}"
            )));
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(Error::msg("artifact cache path is not a directory"));
        }
        // SAFETY: `geteuid` is always safe on Unix.
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(Error::msg(
                "artifact cache directory is not owned by the current user",
            ));
        }
        if (st.st_mode & 0o777) != 0o700 {
            // SAFETY: `dirfd` is an owned directory descriptor belonging to the current EUID.
            if unsafe { libc::fchmod(dirfd.as_raw_fd(), 0o700) } != 0 {
                let err = std::io::Error::last_os_error();
                return Err(Error::msg(format!(
                    "failed to enforce 0o700 permissions on artifact cache directory: {err}"
                )));
            }
        }

        Ok(CacheDirHandle { dirfd })
    }

    pub(super) fn try_load(
        handle: &CacheDirHandle,
        engine: &Engine,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        expected_source_sha: &[u8; 32],
    ) -> Result<Option<Module>> {
        let fname = format!("{}.wtaot", hex_digest(cache_key));
        let Ok(c_name) = CString::new(fname) else {
            return Ok(None);
        };
        // SAFETY: `dirfd` is a verified open directory fd and `c_name` is a NUL-terminated leaf name.
        let fd = unsafe {
            libc::openat(
                handle.dirfd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Ok(None);
        }
        // SAFETY: `fd >= 0` is a freshly opened owned file descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        let Ok(meta) = file.metadata() else {
            return Ok(None);
        };
        // SAFETY: `geteuid` is always safe on Unix.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.uid() != euid
            || (meta.mode() & 0o022) != 0
        {
            return Ok(None);
        }
        let len = meta.len();
        if len < CACHE_HEADER_LEN as u64 || len > MAX_CACHED_ARTIFACT_BYTES as u64 {
            return Ok(None);
        }
        let Some(raw) = read_bounded_stream(file, len as usize, MAX_CACHED_ARTIFACT_BYTES) else {
            return Ok(None);
        };
        let Some(payload) = verify_cache_envelope(&raw, engine_fp, cache_key) else {
            return Ok(None);
        };
        // SAFETY: `payload` was read from a non-symlink regular file owned by the current EUID
        // inside a `0o700` owner-only directory, bounded strictly by `MAX_CACHED_ARTIFACT_BYTES`,
        // and its exact SHA-256 digest, `STORE_ABI_VERSION`, `engine_fp`, and `cache_key` all
        // verified before deserialization.
        let Ok(module) = (unsafe { Module::deserialize(engine, payload) }) else {
            return Ok(None);
        };
        if module.source_wasm_sha256().as_ref() != Some(expected_source_sha) {
            return Ok(None);
        }
        Ok(Some(module))
    }

    pub(super) fn store_atomic(
        handle: &CacheDirHandle,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        serialized: &[u8],
    ) -> Result<()> {
        let Some(envelope) = encode_cache_envelope(engine_fp, cache_key, serialized) else {
            return Ok(());
        };
        let final_name = format!("{}.wtaot", hex_digest(cache_key));
        let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp-{}-{seq}.wtaot", std::process::id());
        let (Ok(c_final), Ok(c_tmp)) = (CString::new(final_name), CString::new(tmp_name)) else {
            return Ok(());
        };

        // SAFETY: `dirfd` is verified; `O_CREAT | O_EXCL | O_NOFOLLOW` creates a fresh private file.
        let fd = unsafe {
            libc::openat(
                handle.dirfd.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Ok(());
        }
        // SAFETY: `fd >= 0` is a freshly created owned descriptor.
        let mut file = unsafe { File::from_raw_fd(fd) };

        let ok = file.write_all(&envelope).is_ok()
            && file.sync_all().is_ok()
            // Lock artifact read-only (`0o444`) before publishing into place.
            // SAFETY: `file` holds a valid open descriptor owned by the current EUID.
            && unsafe { libc::fchmod(file.as_raw_fd(), 0o444) } == 0;
        drop(file);

        if ok {
            // SAFETY: `dirfd`, `c_tmp`, and `c_final` are valid; `renameat` atomically replaces
            // any corrupt/stale/symlinked target entry without following it.
            if unsafe {
                libc::renameat(
                    handle.dirfd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    handle.dirfd.as_raw_fd(),
                    c_final.as_ptr(),
                )
            } == 0
            {
                return Ok(());
            }
        }
        // Clean up temp file on any failure.
        // SAFETY: `dirfd` and `c_tmp` are valid.
        unsafe {
            let _ = libc::unlinkat(handle.dirfd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        Ok(())
    }
}

#[cfg(windows)]
mod os_impl {
    use std::ffi::OsString;
    use std::fs::File;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::FromRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    use sha2::{Digest, Sha256};

    use super::{
        CACHE_HEADER_LEN, MAX_CACHED_ARTIFACT_BYTES, NEXT_TEMP_SEQ, encode_cache_envelope,
        hex_digest, read_bounded_stream, verify_cache_envelope,
    };
    use crate::config::Engine;
    use crate::error::{Error, Result};
    use crate::module::Module;
    use crate::os_windows::{
        self, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, HandleSecurityStatus,
        OwnedSid, STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_COLLISION,
        STATUS_OBJECT_NAME_NOT_FOUND, WinHandle,
    };

    pub(super) struct CacheDirHandle {
        pub(super) dir_handle: WinHandle,
        pub(super) user_sid: OwnedSid,
    }

    pub(super) fn private_subdir_name_for_sid(sid_bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(b"WTIME-WIN-PRIVATE-CACHE-V1\0");
        h.update(sid_bytes);
        let digest: [u8; 32] = h.finalize().into();
        format!("wtime-private-{}", &hex_digest(&digest)[..16])
    }

    fn verify_dir_handle_not_reparse(handle: &WinHandle, is_leaf: bool) -> Result<()> {
        let info = os_windows::get_handle_file_info(handle.raw()).map_err(|err| {
            Error::msg(format!(
                "GetFileInformationByHandle failed on artifact cache directory: {err}"
            ))
        })?;
        if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(Error::msg(if is_leaf {
                "artifact cache directory must not be a symlink or reparse point"
            } else {
                "artifact cache directory path traverses a symlink or reparse point"
            }));
        }
        if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(Error::msg(if is_leaf {
                "artifact cache path is not a directory"
            } else {
                "artifact cache ancestor path is not a directory"
            }));
        }
        Ok(())
    }

    pub(super) fn open_hardened_dir(dir: &Path) -> Result<CacheDirHandle> {
        let raw_units: Vec<u16> = dir.as_os_str().encode_wide().collect();
        let norm_units =
            os_windows::normalize_windows_cache_dir_units(&raw_units).map_err(Error::msg)?;
        if os_windows::windows_path_has_parent_traversal(&norm_units) {
            return Err(Error::msg(
                "artifact cache directory path must not contain '..' components",
            ));
        }

        let abs_units = if os_windows::windows_root_prefix_len(&norm_units).is_some()
            || (norm_units.len() >= 2
                && (norm_units[0] == b'\\' as u16 || norm_units[0] == b'/' as u16)
                && (norm_units[1] == b'\\' as u16 || norm_units[1] == b'/' as u16))
        {
            norm_units
        } else {
            let expanded = os_windows::resolve_full_path_units(&norm_units).map_err(|err| {
                Error::msg(format!(
                    "failed to resolve artifact cache directory path: {err}"
                ))
            })?;
            os_windows::normalize_windows_cache_dir_units(&expanded).map_err(Error::msg)?
        };
        let norm_path = PathBuf::from(OsString::from_wide(&abs_units));
        let (root_units, components) =
            os_windows::split_windows_absolute_path_units(&abs_units).map_err(Error::msg)?;

        let user_sid = os_windows::current_process_user_sid().map_err(|err| {
            Error::msg(format!(
                "failed to query current process user SID for artifact cache: {err}"
            ))
        })?;

        // Open the volume/share root first without following reparse points, then step through
        // every ancestor and leaf component handle-relatively via `NtCreateFile(RootDirectory,
        // FILE_OPEN_REPARSE_POINT)`. This guarantees no ancestor junction or symlink can redirect
        // directory creation or cache access into another tree.
        let mut cur = os_windows::open_root_dir_no_reparse(&root_units).map_err(|err| {
            Error::msg(format!(
                "failed to open root directory for artifact cache '{}': {err}",
                norm_path.display()
            ))
        })?;
        verify_dir_handle_not_reparse(&cur, components.is_empty())?;

        for (idx, comp) in components.iter().enumerate() {
            let is_leaf = idx + 1 == components.len();
            let next = match os_windows::nt_open_dir_component_no_reparse(cur.raw(), comp) {
                Ok(h) => h,
                Err(STATUS_OBJECT_NAME_NOT_FOUND) => {
                    let private_owner = is_leaf.then_some(&user_sid);
                    match os_windows::nt_create_dir_component_relative(
                        cur.raw(),
                        comp,
                        private_owner,
                    ) {
                        Ok(h) => h,
                        Err(STATUS_OBJECT_NAME_COLLISION) => {
                            os_windows::nt_open_dir_component_no_reparse(cur.raw(), comp).map_err(
                                |st| {
                                    let err = os_windows::ntstatus_to_io_error(st);
                                    Error::msg(format!(
                                        "failed to open artifact cache directory '{}': {err}",
                                        norm_path.display()
                                    ))
                                },
                            )?
                        }
                        Err(st) => {
                            let err = os_windows::ntstatus_to_io_error(st);
                            return Err(Error::msg(format!(
                                "failed to create artifact cache directory '{}': {err}",
                                norm_path.display()
                            )));
                        }
                    }
                }
                Err(STATUS_NOT_A_DIRECTORY) => {
                    return Err(Error::msg(if is_leaf {
                        "artifact cache path is not a directory"
                    } else {
                        "artifact cache ancestor path is not a directory"
                    }));
                }
                Err(st) => {
                    let err = os_windows::ntstatus_to_io_error(st);
                    return Err(Error::msg(format!(
                        "failed to open artifact cache directory '{}': {err}",
                        norm_path.display()
                    )));
                }
            };
            verify_dir_handle_not_reparse(&next, is_leaf)?;
            cur = next;
        }

        let dir_handle = match os_windows::inspect_handle_security(cur.raw(), &user_sid, true)
            .map_err(|err| {
                Error::msg(format!(
                    "failed to inspect security descriptor on artifact cache directory '{}': {err}",
                    norm_path.display()
                ))
            })? {
            HandleSecurityStatus::Hardened => cur,
            HandleSecurityStatus::WrongOwner => {
                return Err(Error::msg(
                    "artifact cache directory is not owned by the current user",
                ));
            }
            HandleSecurityStatus::NeedsDaclHardening => {
                // Never call `SetSecurityInfo` on a pre-existing unprotected directory: Windows
                // propagates inheritable ACE changes to existing children, which would make
                // previously writable untrusted artifacts look owner-only, and would not revoke
                // already-open handles to the shared directory. Instead, isolate into a fresh
                // private subdirectory born with explicit `TokenUser` owner + `SE_DACL_PROTECTED`
                // owner-only DACL, ignoring any pre-existing entries in the shared parent.
                let sub_name = private_subdir_name_for_sid(user_sid.as_bytes());
                let sub_units: Vec<u16> = sub_name.encode_utf16().collect();
                let sub = match os_windows::nt_create_dir_component_relative(
                    cur.raw(),
                    &sub_units,
                    Some(&user_sid),
                ) {
                    Ok(h) => h,
                    Err(STATUS_OBJECT_NAME_COLLISION) => {
                        os_windows::nt_open_dir_component_no_reparse(cur.raw(), &sub_units)
                            .map_err(|st| {
                                let err = os_windows::ntstatus_to_io_error(st);
                                Error::msg(format!(
                                    "failed to open private artifact cache subdirectory inside '{}': {err}",
                                    norm_path.display()
                                ))
                            })?
                    }
                    Err(st) => {
                        let err = os_windows::ntstatus_to_io_error(st);
                        return Err(Error::msg(format!(
                            "failed to create private artifact cache subdirectory inside '{}': {err}",
                            norm_path.display()
                        )));
                    }
                };
                verify_dir_handle_not_reparse(&sub, true)?;
                let verified =
                    os_windows::inspect_handle_security(sub.raw(), &user_sid, true).map_err(
                        |err| {
                            Error::msg(format!(
                                "failed to verify security descriptor on private artifact cache subdirectory inside '{}': {err}",
                                norm_path.display()
                            ))
                        },
                    )?;
                if verified != HandleSecurityStatus::Hardened {
                    return Err(Error::msg(
                        "private artifact cache subdirectory does not enforce an owner-only protected DACL",
                    ));
                }
                sub
            }
        };

        Ok(CacheDirHandle {
            dir_handle,
            user_sid,
        })
    }

    pub(super) fn try_load(
        handle: &CacheDirHandle,
        engine: &Engine,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        expected_source_sha: &[u8; 32],
    ) -> Result<Option<Module>> {
        let fname = format!("{}.wtaot", hex_digest(cache_key));
        let Ok(file_handle) =
            os_windows::nt_open_file_relative_read(handle.dir_handle.raw(), &fname)
        else {
            return Ok(None);
        };
        let Ok(info) = os_windows::get_handle_file_info(file_handle.raw()) else {
            return Ok(None);
        };
        let len = (u64::from(info.n_file_size_high) << 32) | u64::from(info.n_file_size_low);
        if !os_windows::evaluate_windows_file_metadata(
            info.dw_file_attributes,
            info.n_number_of_links,
            len,
            CACHE_HEADER_LEN as u64,
            MAX_CACHED_ARTIFACT_BYTES as u64,
        ) {
            return Ok(None);
        }
        // Require `SE_DACL_PROTECTED` + explicit (non-inherited) owner-only DACL matching what
        // `store_atomic` sets at file creation time.
        if os_windows::inspect_handle_security(file_handle.raw(), &handle.user_sid, true).ok()
            != Some(HandleSecurityStatus::Hardened)
        {
            return Ok(None);
        }

        // SAFETY: `file_handle` is a freshly opened synchronous Win32 file handle whose ownership
        // transfers cleanly to `File`.
        let file = unsafe { File::from_raw_handle(file_handle.into_raw()) };
        let Some(raw) = read_bounded_stream(file, len as usize, MAX_CACHED_ARTIFACT_BYTES) else {
            return Ok(None);
        };
        let Some(payload) = verify_cache_envelope(&raw, engine_fp, cache_key) else {
            return Ok(None);
        };
        // SAFETY: `payload` was opened handle-relatively via `NtCreateFile(RootDirectory,
        // FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE)` inside a verified owner-only
        // protected-DACL directory, validated for `NumberOfLinks == 1`, `TokenUser` owner SID,
        // explicit `SE_DACL_PROTECTED` owner-only DACL, bounded size, exact SHA-256 digest,
        // `STORE_ABI_VERSION`, `engine_fp`, and `cache_key` before deserialization.
        let Ok(module) = (unsafe { Module::deserialize(engine, payload) }) else {
            return Ok(None);
        };
        if module.source_wasm_sha256().as_ref() != Some(expected_source_sha) {
            return Ok(None);
        }
        Ok(Some(module))
    }

    pub(super) fn store_atomic(
        handle: &CacheDirHandle,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        serialized: &[u8],
    ) -> Result<()> {
        let Some(envelope) = encode_cache_envelope(engine_fp, cache_key, serialized) else {
            return Ok(());
        };
        let final_name = format!("{}.wtaot", hex_digest(cache_key));
        let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp-{}-{seq}.wtaot", std::process::id());
        let tmp_handle = os_windows::nt_create_private_file_relative(
            handle.dir_handle.raw(),
            &tmp_name,
            &handle.user_sid,
        )
        .map_err(|st| {
            let err = os_windows::ntstatus_to_io_error(st);
            Error::msg(format!("failed to create temp artifact cache file: {err}"))
        })?;

        let res = os_windows::write_all_handle(tmp_handle.raw(), &envelope)
            .and_then(|()| os_windows::flush_handle(tmp_handle.raw()))
            .and_then(|()| os_windows::set_handle_readonly(tmp_handle.raw()))
            .and_then(|()| {
                os_windows::rename_handle_relative_atomic(
                    tmp_handle.raw(),
                    handle.dir_handle.raw(),
                    &final_name,
                    &handle.user_sid,
                )
            });
        if let Err(err) = res {
            os_windows::delete_handle_readonly_aware(tmp_handle.raw());
            drop(tmp_handle);
            return Err(Error::msg(format!(
                "failed to publish Windows artifact cache entry: {err}"
            )));
        }
        drop(tmp_handle);
        Ok(())
    }
}

/// Fallback artifact cache stub for exotic platforms that are neither Unix nor Windows.
#[cfg(not(any(unix, windows)))]
mod os_impl {
    use std::path::Path;

    use crate::config::Engine;
    use crate::error::Result;
    use crate::module::Module;

    pub(super) struct CacheDirHandle;

    pub(super) fn open_hardened_dir(_dir: &Path) -> Result<CacheDirHandle> {
        Ok(CacheDirHandle)
    }

    pub(super) fn try_load(
        _handle: &CacheDirHandle,
        _engine: &Engine,
        _engine_fp: &[u8; 32],
        _cache_key: &[u8; 32],
        _expected_source_sha: &[u8; 32],
    ) -> Result<Option<Module>> {
        Ok(None)
    }

    pub(super) fn store_atomic(
        _handle: &CacheDirHandle,
        _engine_fp: &[u8; 32],
        _cache_key: &[u8; 32],
        _serialized: &[u8],
    ) -> Result<()> {
        Ok(())
    }
}

/// Looks up a verified precompiled `.wtaot` artifact in `cache_dir`; on miss or rejected corrupt
/// entry, compiles `wasm_bytes` cleanly and atomically persists the verified read-only artifact.
///
/// Hardened on both Unix (`0o700` dir, `O_NOFOLLOW`, `openat`/`renameat`) and Windows (protected
/// owner-only DACL, handle-relative ancestor & leaf `FILE_OPEN_REPARSE_POINT` walk, explicit
/// `TokenUser` owner, isolated private subdir for unprotected pre-existing dirs, atomic
/// `FileRenameInformationEx` with verified legacy recovery). Other platforms bypass on-disk
/// persistence cleanly.
pub(crate) fn load_or_compile(
    engine: &Engine,
    cache_dir: &Path,
    wasm_bytes: &[u8],
    policy: crate::StoreContextRestore,
    defined_order: &[u32],
) -> Result<Module> {
    let dir_handle = os_impl::open_hardened_dir(cache_dir)?;
    let engine_fp = engine_config_fingerprint(engine);
    let cache_key = compute_cache_key(&engine_fp, wasm_bytes, policy, defined_order);
    let wasm_sha = crate::bundle::sha256_digest(wasm_bytes);

    if let Some(module) = os_impl::try_load(&dir_handle, engine, &engine_fp, &cache_key, &wasm_sha)?
    {
        return Ok(module);
    }

    let so_bytes = compile_wasm_so(
        engine,
        wasm_bytes,
        policy,
        defined_order,
        &crate::NativeOutlinePlan::default(),
    )?;
    // SAFETY: the trusted compiler just produced this image for this Engine.
    let module =
        unsafe { Module::from_so_bytes_with_source_sha(engine, so_bytes, Some(wasm_sha))? };
    #[cfg(any(unix, windows))]
    if let Ok(serialized) = module.serialize() {
        let _ = os_impl::store_atomic(&dir_handle, &engine_fp, &cache_key, &serialized);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = os_impl::store_atomic(&dir_handle, &engine_fp, &cache_key, &[]);
    Ok(module)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use crate::{CiSiteProfile, Config, PgoProfile};

    #[test]
    fn envelope_publish_and_bounded_read_enforce_exact_cap() {
        let fp = [0x11u8; 32];
        let key = [0x22u8; 32];
        let cap = CACHE_HEADER_LEN + 64;

        let exact_payload = vec![0xabu8; 64];
        let env = encode_cache_envelope_with_cap(&fp, &key, &exact_payload, cap)
            .expect("payload fitting exact cap must encode");
        assert_eq!(env.len(), cap);
        assert_eq!(
            verify_cache_envelope(&env, &fp, &key),
            Some(exact_payload.as_slice())
        );

        let too_large = vec![0xcdu8; 65];
        assert!(
            encode_cache_envelope_with_cap(&fp, &key, &too_large, cap).is_none(),
            "payload exceeding cap must be rejected before allocating/writing envelope"
        );

        // Read stream at exact cap succeeds; read stream 1 byte past cap is rejected cleanly.
        let ok_read = read_bounded_stream(std::io::Cursor::new(env.clone()), 0, cap);
        assert_eq!(ok_read.as_deref(), Some(env.as_slice()));

        let mut oversized = env;
        oversized.push(0x00);
        assert!(
            read_bounded_stream(std::io::Cursor::new(oversized), 0, cap).is_none(),
            "streaming read exceeding cap must be rejected"
        );
    }

    #[test]
    fn engine_fingerprint_distinguishes_wtpgo2_edges_secondary_targets_and_hot_threshold() {
        let base_ci = vec![CiSiteProfile::polymorphic(1000, &[(0, 600), (1, 300)])];
        let alt_secondary_ci = vec![CiSiteProfile::polymorphic(1000, &[(0, 600), (2, 300)])];

        let p_base = PgoProfile::from_v2(
            0xdead_beef,
            vec![500, 100, 100],
            base_ci.clone(),
            BTreeMap::new(),
        )
        .unwrap();

        let mut edges = BTreeMap::new();
        edges.insert((0, 0, 1), 900);
        edges.insert((0, 0, 2), 100);
        let p_edges =
            PgoProfile::from_v2(0xdead_beef, vec![500, 100, 100], base_ci.clone(), edges).unwrap();

        let p_secondary = PgoProfile::from_v2(
            0xdead_beef,
            vec![500, 100, 100],
            alt_secondary_ci,
            BTreeMap::new(),
        )
        .unwrap();

        let mut p_threshold = p_base.clone();
        p_threshold.hot_threshold = p_base.hot_threshold.saturating_add(17);

        // Confirm legacy WTPGO1 bytes would have collided on all four profiles!
        assert_eq!(p_base.to_bytes(), p_edges.to_bytes());
        assert_eq!(p_base.to_bytes(), p_secondary.to_bytes());
        assert_eq!(p_base.to_bytes(), p_threshold.to_bytes());

        let fp_for = |prof: PgoProfile| {
            let mut cfg = Config::new();
            cfg.pgo_profile(Some(Arc::new(prof)));
            let eng = Engine::new(&cfg).unwrap();
            engine_config_fingerprint(&eng)
        };

        let fp_base = fp_for(p_base);
        let fp_edges = fp_for(p_edges);
        let fp_secondary = fp_for(p_secondary);
        let fp_threshold = fp_for(p_threshold);

        assert_ne!(fp_base, fp_edges, "edge_counts must change fingerprint");
        assert_ne!(
            fp_base, fp_secondary,
            "secondary polymorphic indirect-call target must change fingerprint"
        );
        assert_ne!(
            fp_base, fp_threshold,
            "hot_threshold must change fingerprint"
        );
        assert_ne!(fp_edges, fp_secondary);
    }

    #[test]
    fn bundle_fingerprint_is_separate_from_host_salted_disk_cache_fingerprint() {
        let e1 = Engine::default();
        let b1 = bundle_config_fingerprint(&e1);
        let d1 = engine_config_fingerprint(&e1);
        assert_ne!(
            b1, d1,
            "portable bundle fingerprint must be domain-separated from host-salted disk-cache fingerprint"
        );

        // Compiler enabled/disabled does not affect compatibility of precompiled bundles.
        let mut run_cfg = Config::new();
        run_cfg.enable_compiler(false);
        let e_run = Engine::new(&run_cfg).unwrap();
        assert_eq!(bundle_config_fingerprint(&e_run), b1);

        // Codegen-affecting config changes must still change `bundle_config_fingerprint`.
        let mut opt_cfg = Config::new();
        opt_cfg.opt_level(crate::OptLevel::None);
        assert_ne!(
            bundle_config_fingerprint(&Engine::new(&opt_cfg).unwrap()),
            b1
        );

        let mut fuel_cfg = Config::new();
        fuel_cfg.consume_fuel(true);
        assert_ne!(
            bundle_config_fingerprint(&Engine::new(&fuel_cfg).unwrap()),
            b1
        );
    }

    #[cfg(unix)]
    #[test]
    fn normalize_unix_cache_dir_strips_trailing_slashes_and_dots_safely() {
        use std::path::PathBuf;

        let norm = |p: &str| os_impl::normalize_cache_dir_path(Path::new(p)).unwrap();
        assert_eq!(norm("/"), PathBuf::from("/"));
        assert_eq!(norm("///"), PathBuf::from("/"));
        assert_eq!(norm("/."), PathBuf::from("/"));
        assert_eq!(norm("///././"), PathBuf::from("/"));
        assert_eq!(norm("/tmp/symlink/"), PathBuf::from("/tmp/symlink"));
        assert_eq!(norm("/tmp/symlink///"), PathBuf::from("/tmp/symlink"));
        assert_eq!(norm("/tmp/symlink/."), PathBuf::from("/tmp/symlink"));
        assert_eq!(norm("/tmp/symlink/././"), PathBuf::from("/tmp/symlink"));
        assert_eq!(norm("rel/symlink/"), PathBuf::from("rel/symlink"));
        assert_eq!(norm("rel/symlink/."), PathBuf::from("rel/symlink"));
        assert_eq!(norm("."), PathBuf::from("."));
        assert_eq!(norm("./"), PathBuf::from("."));
        assert_eq!(norm("./."), PathBuf::from("."));
        assert!(os_impl::normalize_cache_dir_path(Path::new("")).is_err());
    }

    #[cfg(windows)]
    mod windows_tests {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;
        use crate::os_windows::{self, HandleSecurityStatus};
        use crate::{Instance, Store};

        static WIN_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

        struct WinTempDir(PathBuf);

        impl WinTempDir {
            fn new(tag: &str) -> Self {
                let seq = WIN_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "wtime-win-cache-unit-{tag}-{}-{seq}",
                    std::process::id()
                ));
                clear_readonly_recursive(&path);
                let _ = std::fs::remove_dir_all(&path);
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            fn path(&self) -> &Path {
                &self.0
            }
        }

        fn clear_readonly_recursive(path: &Path) {
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                return;
            };
            if meta.file_type().is_symlink() {
                return;
            }
            if meta.is_dir() {
                if let Ok(rd) = std::fs::read_dir(path) {
                    for ent in rd.flatten() {
                        clear_readonly_recursive(&ent.path());
                    }
                }
            } else {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(path, perms);
            }
        }

        impl Drop for WinTempDir {
            fn drop(&mut self) {
                clear_readonly_recursive(&self.0);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn windows_cache_creates_private_dir_migrates_unprotected_dir_and_rejects_unprotected_entries()
         {
            use std::os::windows::ffi::OsStrExt;

            let root = WinTempDir::new("dacl");
            let wasm = wat::parse_str(
                r#"(module (func (export "add") (param i32 i32) (result i32)
                    (i32.add (local.get 0) (local.get 1))))"#,
            )
            .unwrap();
            let wasm_sha = crate::bundle::sha256_digest(&wasm);

            // 1. Fresh cache directory created directly with explicit TokenUser owner and
            //    SE_DACL_PROTECTED owner-only DACL (works even on elevated CI tokens!).
            let fresh_dir = root.path().join("nested").join("fresh_cache");
            let handle = os_impl::open_hardened_dir(&fresh_dir).unwrap();
            assert_eq!(
                os_windows::inspect_handle_security(
                    handle.dir_handle.raw(),
                    &handle.user_sid,
                    true
                )
                .unwrap(),
                HandleSecurityStatus::Hardened
            );
            drop(handle);

            // 2. Pre-existing TokenUser-owned directory with unprotected inherited ACLs is NOT
            //    rewritten via SetSecurityInfo; instead it isolates into a fresh private hardened
            //    subdirectory and ignores pre-existing entries in the shared parent.
            let user_sid = os_windows::current_process_user_sid().unwrap();
            let precreated_dir = root.path().join("precreated_cache");
            let mut pre_wide: Vec<u16> = precreated_dir.as_os_str().encode_wide().collect();
            pre_wide.push(0);
            os_windows::create_unprotected_user_owned_dir_wide(&pre_wide, &user_sid).unwrap();

            let handle2 = os_impl::open_hardened_dir(&precreated_dir).unwrap();
            assert_eq!(
                os_windows::inspect_handle_security(
                    handle2.dir_handle.raw(),
                    &handle2.user_sid,
                    true
                )
                .unwrap(),
                HandleSecurityStatus::Hardened
            );
            let expected_sub =
                precreated_dir.join(os_impl::private_subdir_name_for_sid(user_sid.as_bytes()));
            assert!(
                expected_sub.is_dir(),
                "unprotected pre-existing cache dir must isolate into a fresh private subdir"
            );
            drop(handle2);

            // 3. Cold compile -> publish read-only protected .wtaot -> warm hit on fresh Engine.
            let mut cfg = Config::new();
            cfg.artifact_cache_dir(&fresh_dir);
            let e1 = Engine::new(&cfg).unwrap();
            let m1 = Module::new(&e1, &wasm).unwrap();
            assert_eq!(m1.source_wasm_sha256(), Some(wasm_sha));

            let entries: Vec<_> = std::fs::read_dir(&fresh_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            assert!(
                std::fs::symlink_metadata(&entries[0])
                    .unwrap()
                    .permissions()
                    .readonly(),
                "published Windows .wtaot artifact must have FILE_ATTRIBUTE_READONLY"
            );
            let valid_envelope = std::fs::read(&entries[0]).unwrap();
            let artifact_name = entries[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();

            // 4. An unprotected (missing SE_DACL_PROTECTED) artifact with identical owner and
            //    valid SHA-256 envelope MUST be rejected by `try_load`!
            let mut perms = std::fs::metadata(&entries[0]).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&entries[0], perms).unwrap();
            std::fs::remove_file(&entries[0]).unwrap();

            let h_fresh = os_impl::open_hardened_dir(&fresh_dir).unwrap();
            let unprot_file = os_windows::nt_create_unprotected_user_file_relative(
                h_fresh.dir_handle.raw(),
                &artifact_name,
                &h_fresh.user_sid,
            )
            .unwrap();
            os_windows::write_all_handle(unprot_file.raw(), &valid_envelope).unwrap();
            os_windows::flush_handle(unprot_file.raw()).unwrap();
            drop(unprot_file);

            let engine_fp = engine_config_fingerprint(&e1);
            let cache_key =
                compute_cache_key(&engine_fp, &wasm, crate::StoreContextRestore::Inline, &[]);
            assert!(
                os_impl::try_load(&h_fresh, &e1, &engine_fp, &cache_key, &wasm_sha)
                    .unwrap()
                    .is_none(),
                "unprotected Windows artifact without SE_DACL_PROTECTED must be rejected"
            );
            drop(h_fresh);

            // Recompiling via `Module::new` atomically replaces the rejected unprotected entry
            // with a fresh SE_DACL_PROTECTED artifact, and a subsequent Engine gets a warm hit.
            let e2 = Engine::new(&cfg).unwrap();
            let m2 = Module::new(&e2, &wasm).unwrap();
            assert_eq!(m1.fingerprint(), m2.fingerprint());
            let mut store = Store::new(&e2, ());
            let inst = Instance::new(&mut store, &m2, &[]).unwrap();
            let f = inst
                .get_typed_func::<(i32, i32), i32>(&mut store, "add")
                .unwrap();
            assert_eq!(f.call(&mut store, (19, 23)).unwrap(), 42);
        }

        #[test]
        fn windows_cache_rejects_leaf_and_ancestor_junctions_and_trailing_aliases() {
            let root = WinTempDir::new("junction");
            let target = root.path().join("real_target");
            std::fs::create_dir_all(&target).unwrap();
            let junction = root.path().join("junction_cache");

            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&target)
                .status()
                .expect("spawn cmd /C mklink /J");
            assert!(status.success(), "mklink /J must succeed on NTFS");

            let j_str = junction.to_str().unwrap();
            for alias in [
                j_str.to_owned(),
                format!(r"{j_str}\"),
                format!(r"{j_str}\\\"),
                format!(r"{j_str}\."),
                format!(r"{j_str}\.\"),
                format!(r"{j_str}\nested\cache"),
            ] {
                let err = os_impl::open_hardened_dir(Path::new(&alias))
                    .err()
                    .expect("leaf or ancestor junction cache dir must be rejected");
                assert!(
                    err.to_string().contains("reparse") || err.to_string().contains("symlink"),
                    "expected reparse-point rejection for '{alias}', got: {err}"
                );
            }
            assert!(
                std::fs::read_dir(&target).unwrap().next().is_none(),
                "junction target directory must remain completely untouched"
            );
            let _ = std::fs::remove_dir(&junction);
        }

        #[test]
        fn windows_cache_rejects_hardlink_entry_and_replaces_atomically() {
            let root = WinTempDir::new("hardlink");
            let cache_dir = root.path().join("cache");
            let wasm = wat::parse_str(
                r#"(module (func (export "mul") (param i32 i32) (result i32)
                    (i32.mul (local.get 0) (local.get 1))))"#,
            )
            .unwrap();

            let mut cfg = Config::new();
            cfg.artifact_cache_dir(&cache_dir);
            let engine = Engine::new(&cfg).unwrap();
            let m0 = Module::new(&engine, &wasm).unwrap();

            let artifact_path = std::fs::read_dir(&cache_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let valid_bytes = std::fs::read(&artifact_path).unwrap();

            let decoy_path = root.path().join("decoy.bin");
            std::fs::write(&decoy_path, &valid_bytes).unwrap();

            // Replace the cache artifact with a hardlink to `decoy_path` (NumberOfLinks == 2).
            let mut perms = std::fs::metadata(&artifact_path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&artifact_path, perms).unwrap();
            std::fs::remove_file(&artifact_path).unwrap();
            std::fs::hard_link(&decoy_path, &artifact_path).unwrap();

            // Corrupt the decoy bytes via the decoy path after linking, then verify cache
            // rejects the hardlink (NumberOfLinks != 1) and atomically replaces `artifact_path`
            // without modifying `decoy_path`.
            let decoy_marker = b"DECOY_HARDLINK_MUST_STAY_INTACT";
            std::fs::write(&decoy_path, decoy_marker).unwrap();

            let m1 = Module::new(&engine, &wasm).unwrap();
            assert_eq!(m0.fingerprint(), m1.fingerprint());
            assert_eq!(
                std::fs::read(&decoy_path).unwrap(),
                decoy_marker,
                "hardlink decoy target must never be overwritten"
            );
            assert_eq!(
                std::fs::read(&artifact_path).unwrap(),
                valid_bytes,
                "hardlinked entry must be atomically replaced with valid .wtaot artifact"
            );
            assert!(
                std::fs::symlink_metadata(&artifact_path)
                    .unwrap()
                    .permissions()
                    .readonly()
            );
        }
    }
}
