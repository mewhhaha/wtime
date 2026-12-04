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
//! - Integrity verification: every `.wtaot` artifact carries a 120-byte header with magic
//!   `"WTAOTC01"`, format version, `STORE_ABI_VERSION`, 32-byte engine config fingerprint,
//!   32-byte cache key, and 32-byte SHA-256 digest over the serialized `WTMS0002` payload, with a
//!   strict 512 MiB cap enforced on both bounded streaming reads and envelope publication.
//! - Corrupt, tampered, symlinked, or mismatched cache entries are rejected without loading and
//!   automatically recovered by clean recompilation + atomic read-only (`0o444`) replacement.
//! - Non-Unix platforms (including Windows): on-disk cache loading and publication are currently
//!   disabled/bypassed cleanly (lookup returns `Ok(None)` and store is a `Ok(())` no-op) until
//!   private directory ACL verification, handle-relative reparse-point-free open, and atomic
//!   replacement are implemented, ensuring `unsafe Module::deserialize` is never called on
//!   unverified path-opened files and eliminating delete-before-rename windows.

use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::AtomicU64;

use sha2::{Digest, Sha256};
use wtime_aot::x64::store_rt::STORE_ABI_VERSION;

use crate::config::{Engine, ModuleVersionStrategy};
use crate::error::Result;
use crate::module::{Module, compile_wasm_so, host_cache_salt};

/// On-disk artifact cache envelope magic (`"WTAOTC01"`).
#[cfg(any(unix, test))]
const CACHE_MAGIC: [u8; 8] = *b"WTAOTC01";
/// Current `.wtaot` envelope format version.
#[cfg(any(unix, test))]
const CACHE_FORMAT_VERSION: u32 = 1;
/// Fixed header byte size:
/// `magic(8) + version(4) + abi(4) + engine_fp(32) + cache_key(32) + payload_sha256(32) + payload_len(8) = 120`.
#[cfg(any(unix, test))]
const CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 32 + 32 + 32 + 8;
/// Defensive upper bound on a cached `.wtaot` artifact (512 MiB), enforced on both reads and writes.
#[cfg(any(unix, test))]
const MAX_CACHED_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;

#[cfg(unix)]
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn target_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Computes a deterministic 32-byte SHA-256 fingerprint of every Engine setting that affects
/// code generation, validation, ABI, runtime security mitigations, or artifact compatibility.
pub(crate) fn engine_config_fingerprint(engine: &Engine) -> [u8; 32] {
    let c = engine.config();
    let mut h = Sha256::new();
    h.update(b"WTIME-AOT-ARTIFACT-CACHE-FP-V2\0");
    h.update(STORE_ABI_VERSION.to_le_bytes());
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update([0u8]);
    h.update(host_cache_salt());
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

#[cfg(unix)]
fn hex_digest(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(any(unix, test))]
fn ct_eq_32(a: &[u8], b: &[u8; 32]) -> bool {
    if a.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(any(unix, test))]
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

#[cfg(unix)]
fn encode_cache_envelope(
    engine_fp: &[u8; 32],
    cache_key: &[u8; 32],
    serialized: &[u8],
) -> Option<Vec<u8>> {
    encode_cache_envelope_with_cap(engine_fp, cache_key, serialized, MAX_CACHED_ARTIFACT_BYTES)
}

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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
        Ok(unsafe { Module::deserialize(engine, payload) }.ok())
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

/// Non-Unix (including Windows) artifact cache stub.
///
/// On-disk cache loading and publication are intentionally disabled on non-Unix platforms until
/// private directory ACL verification, handle-relative reparse-point-free open, and atomic
/// replacement are implemented. Lookup cleanly returns `Ok(None)` and publication is a `Ok(())`
/// no-op, ensuring `unsafe Module::deserialize` is never invoked on unverified path-opened files
/// and avoiding non-atomic delete-before-rename windows.
#[cfg(not(unix))]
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
/// On non-Unix platforms (including Windows), on-disk cache loading and publication are bypassed
/// cleanly until private directory ACL verification, handle-relative reparse-point-free open, and
/// atomic replacement are implemented; every call compiles cleanly in memory.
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

    if let Some(module) = os_impl::try_load(&dir_handle, engine, &engine_fp, &cache_key)? {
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
    let module = unsafe { Module::from_so_bytes(engine, so_bytes)? };
    #[cfg(unix)]
    if let Ok(serialized) = module.serialize() {
        let _ = os_impl::store_atomic(&dir_handle, &engine_fp, &cache_key, &serialized);
    }
    #[cfg(not(unix))]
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
}
