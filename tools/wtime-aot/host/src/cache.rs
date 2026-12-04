//! Hardened on-disk precompiled native artifact cache (`.wtaot`) for [`crate::Module::new`].
//!
//! Security and durability properties:
//! - Deterministic SHA-256 cache key covering the full Engine configuration fingerprint
//!   (optimization level, security/Spectre mitigations, guard pages, fuel, epoch interruption,
//!   PGO profile, cross-module inlines, debug info, incremental GC, stack switching, Wasm
//!   features, host ISA, and compiler build salt), `STORE_ABI_VERSION`, target triple, context
//!   restore policy, placement order, and raw Wasm bytes.
//! - Directory hardening: enforces `0o700` owner-only permissions on Unix, rejects symlinks
//!   via `O_NOFOLLOW` / `symlink_metadata`, and anchors all file operations to a verified open
//!   directory descriptor (`openat` / `renameat` / `unlinkat`) on Unix to eliminate TOCTOU races.
//! - Integrity verification: every `.wtaot` artifact carries a 120-byte header with magic
//!   `"WTAOTC01"`, format version, `STORE_ABI_VERSION`, 32-byte engine config fingerprint,
//!   32-byte cache key, and 32-byte SHA-256 digest over the serialized `WTMS0002` payload.
//! - Corrupt, tampered, symlinked, or mismatched cache entries are rejected without loading and
//!   automatically recovered by clean recompilation + atomic read-only (`0o444`) replacement.

use std::path::Path;
use std::sync::atomic::AtomicU64;

use sha2::{Digest, Sha256};
use wtime_aot::x64::store_rt::STORE_ABI_VERSION;

use crate::config::{Engine, ModuleVersionStrategy};
use crate::error::Result;
use crate::module::{Module, compile_wasm_so, host_cache_salt};

/// On-disk artifact cache envelope magic (`"WTAOTC01"`).
const CACHE_MAGIC: [u8; 8] = *b"WTAOTC01";
/// Current `.wtaot` envelope format version.
const CACHE_FORMAT_VERSION: u32 = 1;
/// Fixed header byte size:
/// `magic(8) + version(4) + abi(4) + engine_fp(32) + cache_key(32) + payload_sha256(32) + payload_len(8) = 120`.
const CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 32 + 32 + 32 + 8;
/// Defensive upper bound on a cached `.wtaot` file read into memory (512 MiB).
const MAX_CACHED_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn target_triple() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Computes a deterministic 32-byte SHA-256 fingerprint of every Engine setting that affects
/// code generation, validation, ABI, runtime security mitigations, or artifact compatibility.
pub(crate) fn engine_config_fingerprint(engine: &Engine) -> [u8; 32] {
    let c = engine.config();
    let mut h = Sha256::new();
    h.update(b"WTIME-AOT-ARTIFACT-CACHE-FP-V1\0");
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

    // Optional PGO profile.
    match &c.pgo_profile {
        Some(prof) => {
            h.update([1u8]);
            let bytes = prof.to_bytes();
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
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

fn hex_digest(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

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

fn encode_cache_envelope(engine_fp: &[u8; 32], cache_key: &[u8; 32], serialized: &[u8]) -> Vec<u8> {
    let payload_sha: [u8; 32] = Sha256::digest(serialized).into();
    let mut out = Vec::with_capacity(CACHE_HEADER_LEN + serialized.len());
    out.extend_from_slice(&CACHE_MAGIC);
    out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&STORE_ABI_VERSION.to_le_bytes());
    out.extend_from_slice(engine_fp);
    out.extend_from_slice(cache_key);
    out.extend_from_slice(&payload_sha);
    out.extend_from_slice(&(serialized.len() as u64).to_le_bytes());
    out.extend_from_slice(serialized);
    out
}

fn verify_cache_envelope<'a>(
    raw: &'a [u8],
    expected_fp: &[u8; 32],
    expected_key: &[u8; 32],
) -> Option<&'a [u8]> {
    if raw.len() < CACHE_HEADER_LEN {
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
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    use super::{
        CACHE_HEADER_LEN, MAX_CACHED_ARTIFACT_BYTES, NEXT_TEMP_SEQ, encode_cache_envelope,
        hex_digest, verify_cache_envelope,
    };
    use crate::config::Engine;
    use crate::error::{Error, Result};
    use crate::module::Module;

    pub(super) struct CacheDirHandle {
        dirfd: OwnedFd,
    }

    pub(super) fn open_hardened_dir(dir: &Path) -> Result<CacheDirHandle> {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::msg("artifact cache directory must not be a symlink"));
                }
                if !meta.is_dir() {
                    return Err(Error::msg("artifact cache path is not a directory"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(dir).map_err(|err| {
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
        // SAFETY: `c_dir` is a valid NUL-terminated path; flags enforce non-symlink directory open.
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
    ) -> Option<Module> {
        let fname = format!("{}.wtaot", hex_digest(cache_key));
        let c_name = CString::new(fname).ok()?;
        // SAFETY: `dirfd` is a verified open directory fd and `c_name` is a NUL-terminated leaf name.
        let fd = unsafe {
            libc::openat(
                handle.dirfd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd >= 0` is a freshly opened owned file descriptor.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata().ok()?;
        // SAFETY: `geteuid` is always safe on Unix.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.uid() != euid
            || (meta.mode() & 0o022) != 0
        {
            return None;
        }
        let len = meta.len();
        if len < CACHE_HEADER_LEN as u64 || len > MAX_CACHED_ARTIFACT_BYTES {
            return None;
        }
        let mut raw = Vec::with_capacity(len as usize);
        file.read_to_end(&mut raw).ok()?;
        let payload = verify_cache_envelope(&raw, engine_fp, cache_key)?;
        // SAFETY: `payload` was read from a non-symlink regular file owned by the current EUID
        // inside a `0o700` owner-only directory, and its exact SHA-256 digest, `STORE_ABI_VERSION`,
        // `engine_fp`, and `cache_key` all verified before deserialization.
        unsafe { Module::deserialize(engine, payload) }.ok()
    }

    pub(super) fn store_atomic(
        handle: &CacheDirHandle,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        serialized: &[u8],
    ) {
        let envelope = encode_cache_envelope(engine_fp, cache_key, serialized);
        let final_name = format!("{}.wtaot", hex_digest(cache_key));
        let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp-{}-{seq}.wtaot", std::process::id());
        let (Ok(c_final), Ok(c_tmp)) = (CString::new(final_name), CString::new(tmp_name)) else {
            return;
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
            return;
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
                return;
            }
        }
        // Clean up temp file on any failure.
        // SAFETY: `dirfd` and `c_tmp` are valid.
        unsafe {
            let _ = libc::unlinkat(handle.dirfd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
    }
}

#[cfg(not(unix))]
mod os_impl {
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    use super::{
        CACHE_HEADER_LEN, MAX_CACHED_ARTIFACT_BYTES, NEXT_TEMP_SEQ, encode_cache_envelope,
        hex_digest, verify_cache_envelope,
    };
    use crate::config::Engine;
    use crate::error::{Error, Result};
    use crate::module::Module;

    pub(super) struct CacheDirHandle {
        dir: PathBuf,
    }

    pub(super) fn open_hardened_dir(dir: &Path) -> Result<CacheDirHandle> {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(Error::msg("artifact cache directory must not be a symlink"));
                }
                if !meta.is_dir() {
                    return Err(Error::msg("artifact cache path is not a directory"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(dir).map_err(|err| {
                    Error::msg(format!(
                        "failed to create artifact cache directory '{}': {err}",
                        dir.display()
                    ))
                })?;
                let meta = std::fs::symlink_metadata(dir).map_err(|err| {
                    Error::msg(format!(
                        "failed to verify created artifact cache directory '{}': {err}",
                        dir.display()
                    ))
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(Error::msg(
                        "artifact cache directory must be a non-symlink directory",
                    ));
                }
            }
            Err(e) => {
                return Err(Error::msg(format!(
                    "failed to inspect artifact cache directory '{}': {e}",
                    dir.display()
                )));
            }
        }
        Ok(CacheDirHandle {
            dir: dir.to_path_buf(),
        })
    }

    pub(super) fn try_load(
        handle: &CacheDirHandle,
        engine: &Engine,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
    ) -> Option<Module> {
        let path = handle.dir.join(format!("{}.wtaot", hex_digest(cache_key)));
        let lmeta = std::fs::symlink_metadata(&path).ok()?;
        if lmeta.file_type().is_symlink() || !lmeta.is_file() {
            return None;
        }
        let mut file = File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        if len < CACHE_HEADER_LEN as u64 || len > MAX_CACHED_ARTIFACT_BYTES {
            return None;
        }
        let mut raw = Vec::with_capacity(len as usize);
        file.read_to_end(&mut raw).ok()?;
        let payload = verify_cache_envelope(&raw, engine_fp, cache_key)?;
        // SAFETY: `payload` passed non-symlink check, exact SHA-256 digest verification,
        // `STORE_ABI_VERSION`, `engine_fp`, and `cache_key` checks.
        unsafe { Module::deserialize(engine, payload) }.ok()
    }

    pub(super) fn store_atomic(
        handle: &CacheDirHandle,
        engine_fp: &[u8; 32],
        cache_key: &[u8; 32],
        serialized: &[u8],
    ) {
        let envelope = encode_cache_envelope(engine_fp, cache_key, serialized);
        let final_path = handle.dir.join(format!("{}.wtaot", hex_digest(cache_key)));
        let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = handle
            .dir
            .join(format!(".tmp-{}-{seq}.wtaot", std::process::id()));

        let Ok(mut file) = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        else {
            return;
        };
        let ok = file.write_all(&envelope).is_ok() && file.sync_all().is_ok();
        if ok && let Ok(mut perms) = file.metadata().map(|m| m.permissions()) {
            perms.set_readonly(true);
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        drop(file);

        if ok {
            if std::fs::rename(&tmp_path, &final_path).is_ok() {
                return;
            }
            // Windows cannot rename over an existing read-only file; remove corrupt/stale entry and retry.
            if let Ok(meta) = std::fs::symlink_metadata(&final_path)
                && !meta.file_type().is_symlink()
            {
                let mut perms = meta.permissions();
                // Safe on Windows (`#[cfg(not(unix))]`): clears read-only attribute solely to
                // unlink a stale/corrupt cache entry before atomic replacement.
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&final_path, perms);
                let _ = std::fs::remove_file(&final_path);
                if std::fs::rename(&tmp_path, &final_path).is_ok() {
                    return;
                }
            }
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// Looks up a verified precompiled `.wtaot` artifact in `cache_dir`; on miss or rejected corrupt
/// entry, compiles `wasm_bytes` cleanly and atomically persists the verified read-only artifact.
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

    if let Some(module) = os_impl::try_load(&dir_handle, engine, &engine_fp, &cache_key) {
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
    if let Ok(serialized) = module.serialize() {
        os_impl::store_atomic(&dir_handle, &engine_fp, &cache_key, &serialized);
    }
    Ok(module)
}
