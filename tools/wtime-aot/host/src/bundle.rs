//! Sound precompiled WebAssembly Component bundle (`.cwasm`, `WTCMP01\0`) format and
//! format-detection helpers.
//!
//! # Soundness Contract
//!
//! Deserializing native machine code from bytes or a file path is inherently `unsafe` because
//! executing arbitrary native instructions violates Rust memory safety. This module places the
//! native-code trust boundary explicitly on `unsafe` [`PrecompiledBundle::deserialize`] and
//! [`PrecompiledBundle::deserialize_file`] (matching [`Module::deserialize`]). Once constructed,
//! higher-level `#![forbid(unsafe_code)]` crates such as `wtime-component-host` can safely consume
//! the verified [`PrecompiledBundle`] without performing any AOT compilation or invoking `unsafe`.
//!
//! # Binary Layout (`WTCMP01\0`)
//!
//! All multi-byte integers are little-endian:
//! - `[0..8]`: `PRECOMPILED_COMPONENT_MAGIC` (`b"WTCMP01\0"`)
//! - `[8..12]`: format version (`1u32`)
//! - `[12..20]`: `engine.precompile_compatibility_hash()` (`u64`)
//! - `[20..52]`: 32-byte full engine/target/ABI/WTPGO2 configuration fingerprint
//! - `[52..84]`: SHA-256 digest over `[84..EOF]`
//! - `[84..92]`: `component_bytes_len` (`u64`)
//! - `[92..96]`: `module_count` (`u32`, `<= 4096`)
//! - `[96..96 + component_bytes_len]`: raw WebAssembly Component binary bytes
//! - Followed by `module_count` entries, each:
//!   - `core_wasm_sha256: [u8; 32]` (SHA-256 of the embedded core WebAssembly module bytes)
//!   - `artifact_len: u64`
//!   - `artifact_bytes: [u8; artifact_len]` (produced by [`Module::serialize`])

use std::fmt;
#[cfg(not(unix))]
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::cache::{bundle_config_fingerprint, ct_eq_32};
use crate::config::Engine;
use crate::error::{Error, Result};
use crate::module::{MAX_SERIALIZED_MODULE_VER_LEN, Module};

/// 8-byte binary magic header for precompiled WebAssembly Component bundles (`"WTCMP01\0"`).
pub const PRECOMPILED_COMPONENT_MAGIC: [u8; 8] = *b"WTCMP01\0";

/// Current `WTCMP01\0` bundle format version.
const BUNDLE_FORMAT_VERSION: u32 = 1;
/// Offset where the SHA-256-protected body begins:
/// `magic(8) + version(4) + compat_hash(8) + config_fp(32) + body_sha256(32) = 84`.
const BUNDLE_PREFIX_LEN: usize = 8 + 4 + 8 + 32 + 32;
/// Total fixed header length including `component_bytes_len(8) + module_count(4) = 96`.
const BUNDLE_HEADER_LEN: usize = BUNDLE_PREFIX_LEN + 8 + 4;
/// Defensive upper bound on a serialized precompiled bundle (512 MiB).
const MAX_PRECOMPILED_BUNDLE_BYTES: usize = 512 * 1024 * 1024;
/// Defensive upper bound on the number of precompiled core modules inside a single component.
const MAX_BUNDLE_MODULES: usize = 4096;

/// Standard 8-byte Core WebAssembly module binary header (`\0asm`, version `1`).
const CORE_WASM_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
/// Standard 8-byte WebAssembly Component Model binary header (`\0asm`, version `0x0d`, layer `1`).
const COMPONENT_WASM_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
/// Required ELF64 little-endian header prefix at offset 0 of a `WTMS0002` native image:
/// `b"\x7fELF"` + `ELFCLASS64 (2)` + `ELFDATA2LSB (1)` + `EV_CURRENT (1)`.
const NATIVE_ELF64_PREFIX: [u8; 7] = [0x7f, b'E', b'L', b'F', 2, 1, 1];
/// Minimum byte size of a valid ELF64 header.
const MIN_ELF64_HEADER_LEN: usize = 64;
/// Legacy `Module::serialize()` leading header magic (`"WTMS0001"`).
const SERIALIZED_MODULE_MAGIC_V1: [u8; 8] = *b"WTMS0001";
/// Legacy `Module::serialize()` trailing magic (`"WTMS0002"`).
const SERIALIZED_MODULE_MAGIC_V2: [u8; 8] = *b"WTMS0002";
/// Current `Module::serialize()` trailing magic (`"WTMS0003"`, carries `required_isa: u32`).
const SERIALIZED_MODULE_MAGIC_V3: [u8; 8] = *b"WTMS0003";

/// Format classification of a precompiled `wtime` native artifact (`.cwasm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrecompiledKind {
    /// Single precompiled core WebAssembly module produced by [`Module::serialize`].
    CoreModule,
    /// Precompiled WebAssembly Component bundle produced by [`PrecompiledBundle::serialize`].
    Component,
}

/// Inspects `bytes` to classify whether it is a precompiled core WebAssembly module artifact
/// ([`PrecompiledKind::CoreModule`]) or a precompiled WebAssembly Component bundle
/// ([`PrecompiledKind::Component`]).
///
/// Standard raw Core WebAssembly modules (`\0asm\x01\0\0\0`) and WebAssembly Components
/// (`\0asm\x0d\0\x01\0`) always return `None`, even if they contain a trailing custom section that
/// mimics a `WTMS0002` trailer. Returns `None` for empty buffers or unrecognized formats.
pub fn detect_precompiled_kind(bytes: &[u8]) -> Option<PrecompiledKind> {
    // Raw Wasm modules and Components always take precedence so a valid custom section cannot
    // cause raw Wasm to be misclassified as a precompiled native artifact.
    if bytes.starts_with(&CORE_WASM_HEADER) || bytes.starts_with(&COMPONENT_WASM_HEADER) {
        return None;
    }
    // Check `WTCMP01\0` before `WTMS0002` because a component bundle embeds `Module::serialize()`
    // (`WTMS0002`) entries and therefore typically ends with the `WTMS0002` trailer magic.
    if bytes.starts_with(&PRECOMPILED_COMPONENT_MAGIC) {
        return Some(PrecompiledKind::Component);
    }
    if bytes.starts_with(&SERIALIZED_MODULE_MAGIC_V1) {
        return Some(PrecompiledKind::CoreModule);
    }
    if bytes.starts_with(&NATIVE_ELF64_PREFIX) {
        if bytes.len() >= MIN_ELF64_HEADER_LEN + 24 {
            let tail24 = &bytes[bytes.len() - 24..];
            if tail24[16..24] == SERIALIZED_MODULE_MAGIC_V3 {
                let ver_len = u32::from_le_bytes(tail24[4..8].try_into().ok()?) as usize;
                let so_len =
                    usize::try_from(u64::from_le_bytes(tail24[8..16].try_into().ok()?)).ok()?;
                if so_len >= MIN_ELF64_HEADER_LEN
                    && ver_len <= MAX_SERIALIZED_MODULE_VER_LEN
                    && so_len.checked_add(ver_len).and_then(|v| v.checked_add(24))
                        == Some(bytes.len())
                {
                    return Some(PrecompiledKind::CoreModule);
                }
            }
        }
        if bytes.len() >= MIN_ELF64_HEADER_LEN + 20 {
            let tail = &bytes[bytes.len() - 20..];
            if tail[12..20] == SERIALIZED_MODULE_MAGIC_V2 {
                let ver_len = u32::from_le_bytes(tail[0..4].try_into().ok()?) as usize;
                let so_len =
                    usize::try_from(u64::from_le_bytes(tail[4..12].try_into().ok()?)).ok()?;
                if so_len >= MIN_ELF64_HEADER_LEN
                    && ver_len <= MAX_SERIALIZED_MODULE_VER_LEN
                    && so_len.checked_add(ver_len).and_then(|v| v.checked_add(20))
                        == Some(bytes.len())
                {
                    return Some(PrecompiledKind::CoreModule);
                }
            }
        }
    }
    None
}

/// Computes the SHA-256 digest of `bytes`.
///
/// Used to bind each precompiled core [`Module`] in a [`PrecompiledBundle`] to the exact raw core
/// WebAssembly binary bytes embedded inside a component.
pub fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// A precompiled core [`Module`] paired with the SHA-256 digest of its source WebAssembly binary.
pub type PrecompiledModuleEntry = ([u8; 32], Module);

/// Integrity-verified, already-deserialized precompiled WebAssembly Component bundle (`WTCMP01\0`).
///
/// Constructed exclusively via the `unsafe` trust boundary [`Self::deserialize`] or
/// [`Self::deserialize_file`] (matching [`Module::deserialize`]), and consumed safely by
/// `wtime-component-host`'s `NativeComponent::from_precompiled_bundle`.
#[derive(Clone)]
pub struct PrecompiledBundle {
    engine: Engine,
    component_bytes: Arc<[u8]>,
    modules: Vec<PrecompiledModuleEntry>,
}

impl fmt::Debug for PrecompiledBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrecompiledBundle")
            .field("component_bytes_len", &self.component_bytes.len())
            .field("module_count", &self.modules.len())
            .finish()
    }
}

impl PrecompiledBundle {
    /// Serializes a component binary and its natively compiled core [`Module`]s into a
    /// self-contained `WTCMP01\0` precompiled bundle (`.cwasm`).
    ///
    /// Each entry in `modules` pairs the SHA-256 digest of the corresponding embedded core
    /// WebAssembly module bytes with its compiled [`Module`] (in DFS section traversal order).
    /// Every [`Module`] must belong to `engine`.
    pub fn serialize(
        engine: &Engine,
        component_bytes: &[u8],
        modules: &[([u8; 32], &Module)],
    ) -> Result<Vec<u8>> {
        if modules.len() > MAX_BUNDLE_MODULES {
            return Err(Error::msg(format!(
                "precompiled bundle module count {} exceeds limit {MAX_BUNDLE_MODULES}",
                modules.len()
            )));
        }

        let mut serialized_modules = Vec::with_capacity(modules.len());
        let mut total_len = BUNDLE_HEADER_LEN
            .checked_add(component_bytes.len())
            .ok_or_else(|| Error::msg("precompiled bundle size overflow"))?;

        for &(core_sha, module) in modules {
            if !Engine::same(engine, module.engine()) {
                return Err(Error::msg(
                    "cannot serialize PrecompiledBundle: core Module belongs to a different Engine",
                ));
            }
            let Some(module_src_sha) = module.source_wasm_sha256() else {
                return Err(Error::msg(
                    "cannot serialize PrecompiledBundle: core Module lacks source Wasm SHA-256 identity",
                ));
            };
            if !ct_eq_32(&module_src_sha, &core_sha) {
                return Err(Error::msg(
                    "cannot serialize PrecompiledBundle: core Module source Wasm SHA-256 does not match entry digest",
                ));
            }
            let artifact = module.serialize()?;
            total_len = total_len
                .checked_add(32 + 8)
                .and_then(|n| n.checked_add(artifact.len()))
                .ok_or_else(|| Error::msg("precompiled bundle size overflow"))?;
            if total_len > MAX_PRECOMPILED_BUNDLE_BYTES {
                return Err(Error::msg(format!(
                    "precompiled bundle size {total_len} exceeds limit {MAX_PRECOMPILED_BUNDLE_BYTES}"
                )));
            }
            serialized_modules.push((core_sha, artifact));
        }

        if total_len > MAX_PRECOMPILED_BUNDLE_BYTES {
            return Err(Error::msg(format!(
                "precompiled bundle size {total_len} exceeds limit {MAX_PRECOMPILED_BUNDLE_BYTES}"
            )));
        }

        let compat_hash = engine.precompile_compatibility_hash();
        let config_fp = bundle_config_fingerprint(engine);

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&PRECOMPILED_COMPONENT_MAGIC);
        out.extend_from_slice(&BUNDLE_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&compat_hash.to_le_bytes());
        out.extend_from_slice(&config_fp);
        out.extend_from_slice(&[0u8; 32]); // body SHA-256 placeholder [52..84]
        out.extend_from_slice(&(component_bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(&(serialized_modules.len() as u32).to_le_bytes());
        out.extend_from_slice(component_bytes);
        for (core_sha, artifact) in &serialized_modules {
            out.extend_from_slice(core_sha);
            out.extend_from_slice(&(artifact.len() as u64).to_le_bytes());
            out.extend_from_slice(artifact);
        }
        debug_assert_eq!(out.len(), total_len);

        let body_sha: [u8; 32] = Sha256::digest(&out[BUNDLE_PREFIX_LEN..]).into();
        out[52..84].copy_from_slice(&body_sha);
        Ok(out)
    }

    /// Validates and deserializes a `WTCMP01\0` precompiled component bundle into `engine`.
    ///
    /// Verifies the magic header, format version, `Engine::precompile_compatibility_hash()`, full
    /// 32-byte engine/target/ABI/WTPGO2 configuration fingerprint, SHA-256 body digest, strict
    /// 512 MiB size cap, module count limit, and exact entry framing before deserializing each
    /// embedded [`Module`] via [`Module::deserialize`].
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `bytes` originates from a trusted source and was produced by
    /// a compatible version of `wtime-aot-host` for this [`Engine`]'s target architecture and
    /// configuration. Deserializing untrusted native machine code is undefined behavior.
    ///
    /// ```compile_fail,E0133
    /// use wtime_aot_host::{Engine, PrecompiledBundle};
    /// fn load(engine: &Engine, bytes: &[u8]) {
    ///     let _ = PrecompiledBundle::deserialize(engine, bytes);
    /// }
    /// ```
    pub unsafe fn deserialize(engine: &Engine, bytes: impl AsRef<[u8]>) -> Result<Self> {
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_PRECOMPILED_BUNDLE_BYTES {
            return Err(Error::msg(format!(
                "precompiled bundle size {} exceeds limit {MAX_PRECOMPILED_BUNDLE_BYTES}",
                bytes.len()
            )));
        }
        if bytes.len() < BUNDLE_HEADER_LEN {
            return Err(Error::msg(
                "truncated or invalid precompiled component bundle header",
            ));
        }
        if bytes[0..8] != PRECOMPILED_COMPONENT_MAGIC {
            return Err(Error::msg(
                "invalid precompiled component bundle magic (expected WTCMP01)",
            ));
        }

        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != BUNDLE_FORMAT_VERSION {
            return Err(Error::msg(format!(
                "unsupported precompiled component bundle version {version} (expected {BUNDLE_FORMAT_VERSION})"
            )));
        }

        let compat_hash = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let expected_compat_hash = engine.precompile_compatibility_hash();
        if compat_hash != expected_compat_hash {
            return Err(Error::msg(
                "precompiled component bundle compatibility hash mismatch with Engine",
            ));
        }

        let expected_fp = bundle_config_fingerprint(engine);
        if !ct_eq_32(&bytes[20..52], &expected_fp) {
            return Err(Error::msg(
                "precompiled component bundle configuration fingerprint mismatch with Engine",
            ));
        }

        let actual_body_sha: [u8; 32] = Sha256::digest(&bytes[BUNDLE_PREFIX_LEN..]).into();
        if !ct_eq_32(&bytes[52..84], &actual_body_sha) {
            return Err(Error::msg(
                "precompiled component bundle SHA-256 integrity check failed",
            ));
        }

        let component_bytes_len =
            usize::try_from(u64::from_le_bytes(bytes[84..92].try_into().unwrap()))
                .map_err(|_| Error::msg("precompiled component byte length overflows usize"))?;
        let module_count = u32::from_le_bytes(bytes[92..96].try_into().unwrap()) as usize;
        if module_count > MAX_BUNDLE_MODULES {
            return Err(Error::msg(format!(
                "precompiled component bundle module count {module_count} exceeds limit {MAX_BUNDLE_MODULES}"
            )));
        }

        let comp_end = BUNDLE_HEADER_LEN
            .checked_add(component_bytes_len)
            .ok_or_else(|| Error::msg("precompiled component byte range overflow"))?;
        if comp_end > bytes.len() {
            return Err(Error::msg(
                "precompiled component bundle truncated in component payload",
            ));
        }
        let component_slice = &bytes[BUNDLE_HEADER_LEN..comp_end];

        // Validate every module entry frame and exact EOF before deserializing any native code.
        let mut raw_entries = Vec::with_capacity(module_count);
        let mut pos = comp_end;
        for _ in 0..module_count {
            let entry_hdr_end = pos
                .checked_add(32 + 8)
                .ok_or_else(|| Error::msg("precompiled bundle module header offset overflow"))?;
            if entry_hdr_end > bytes.len() {
                return Err(Error::msg(
                    "precompiled component bundle truncated in module entry header",
                ));
            }
            let core_sha: [u8; 32] = bytes[pos..pos + 32].try_into().unwrap();
            let artifact_len = usize::try_from(u64::from_le_bytes(
                bytes[pos + 32..pos + 40].try_into().unwrap(),
            ))
            .map_err(|_| Error::msg("precompiled bundle module artifact length overflows usize"))?;
            let art_end = entry_hdr_end
                .checked_add(artifact_len)
                .ok_or_else(|| Error::msg("precompiled bundle module artifact offset overflow"))?;
            if art_end > bytes.len() {
                return Err(Error::msg(
                    "precompiled component bundle truncated in module artifact payload",
                ));
            }
            raw_entries.push((core_sha, &bytes[entry_hdr_end..art_end]));
            pos = art_end;
        }
        if pos != bytes.len() {
            return Err(Error::msg(
                "precompiled component bundle contains trailing bytes after last module entry",
            ));
        }

        let mut modules = Vec::with_capacity(module_count);
        for (core_sha, artifact_bytes) in raw_entries {
            // SAFETY: caller upheld the native-code trust contract for `bytes`, and header,
            // compatibility hash, full Engine config fingerprint, SHA-256 digest, and framing
            // bounds have all been verified above.
            let module = unsafe { Module::deserialize(engine, artifact_bytes)? };
            let Some(module_src_sha) = module.source_wasm_sha256() else {
                return Err(Error::msg(
                    "precompiled component bundle core Module artifact lacks source Wasm SHA-256 identity",
                ));
            };
            if !ct_eq_32(&module_src_sha, &core_sha) {
                return Err(Error::msg(
                    "precompiled component bundle core Module artifact source Wasm SHA-256 mismatch with entry digest",
                ));
            }
            modules.push((core_sha, module));
        }

        Ok(Self {
            engine: engine.clone(),
            component_bytes: Arc::from(component_slice),
            modules,
        })
    }

    /// Reads a precompiled component bundle file (bounded strictly to 512 MiB) and deserializes
    /// it into `engine`.
    ///
    /// # Safety
    ///
    /// Same native-code trust contract as [`Self::deserialize`]: the file at `path` must be
    /// trusted and immutable against concurrent tampering.
    ///
    /// ```compile_fail,E0133
    /// use std::path::Path;
    /// use wtime_aot_host::{Engine, PrecompiledBundle};
    /// fn load(engine: &Engine, path: &Path) {
    ///     let _ = PrecompiledBundle::deserialize_file(engine, path);
    /// }
    /// ```
    pub unsafe fn deserialize_file(engine: &Engine, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            // Open with `O_NONBLOCK` so opening a FIFO with no writer returns immediately
            // instead of blocking indefinitely before `meta.is_file()` rejects it.
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .map_err(|err| {
                    Error::msg(format!(
                        "failed to open precompiled component bundle '{}': {err}",
                        path.display()
                    ))
                })?
        };
        #[cfg(not(unix))]
        let file = File::open(path).map_err(|err| {
            Error::msg(format!(
                "failed to open precompiled component bundle '{}': {err}",
                path.display()
            ))
        })?;
        let meta = file.metadata().map_err(|err| {
            Error::msg(format!(
                "failed to inspect precompiled component bundle '{}': {err}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(Error::msg(format!(
                "precompiled component bundle path '{}' is not a regular file",
                path.display()
            )));
        }
        let hint_len = meta.len();
        if hint_len > MAX_PRECOMPILED_BUNDLE_BYTES as u64 {
            return Err(Error::msg(format!(
                "precompiled component bundle '{}' size {hint_len} exceeds limit {MAX_PRECOMPILED_BUNDLE_BYTES}",
                path.display()
            )));
        }
        let mut buf = Vec::with_capacity((hint_len as usize).min(MAX_PRECOMPILED_BUNDLE_BYTES));
        file.take((MAX_PRECOMPILED_BUNDLE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| {
                Error::msg(format!(
                    "failed to read precompiled component bundle '{}': {err}",
                    path.display()
                ))
            })?;
        if buf.len() > MAX_PRECOMPILED_BUNDLE_BYTES {
            return Err(Error::msg(format!(
                "precompiled component bundle '{}' exceeds limit {MAX_PRECOMPILED_BUNDLE_BYTES}",
                path.display()
            )));
        }
        // SAFETY: delegated directly from caller's `deserialize_file` safety contract.
        unsafe { Self::deserialize(engine, &buf) }
    }

    /// Returns the [`Engine`] into which this bundle's native modules were deserialized.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Returns the raw WebAssembly Component Model binary bytes stored inside this bundle.
    pub fn component_bytes(&self) -> &[u8] {
        &self.component_bytes
    }

    /// Returns the precompiled core [`Module`]s paired with each embedded core Wasm binary's
    /// SHA-256 digest (in DFS section traversal order).
    pub fn modules(&self) -> &[PrecompiledModuleEntry] {
        &self.modules
    }

    /// Consumes this bundle and returns its owned `(Engine, component_bytes, modules)` without
    /// copying the component bytes or module vector.
    pub fn into_parts(self) -> (Engine, Arc<[u8]>, Vec<PrecompiledModuleEntry>) {
        (self.engine, self.component_bytes, self.modules)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Instance, OptLevel, Store};

    fn sample_wasm() -> Vec<u8> {
        wat::parse_str(
            r#"(module
                (func (export "add") (param i32 i32) (result i32)
                    (i32.add (local.get 0) (local.get 1))))"#,
        )
        .unwrap()
    }

    #[test]
    fn round_trip_serialize_deserialize_and_detect_kind() {
        let engine = Engine::default();
        let wasm = sample_wasm();
        let module = Module::new(&engine, &wasm).unwrap();
        let core_serialized = module.serialize().unwrap();

        assert_eq!(
            detect_precompiled_kind(&core_serialized),
            Some(PrecompiledKind::CoreModule)
        );
        assert_eq!(
            detect_precompiled_kind(b"WTMS0001legacy-header"),
            Some(PrecompiledKind::CoreModule)
        );
        assert_eq!(detect_precompiled_kind(&wasm), None);
        assert_eq!(
            detect_precompiled_kind(&[0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00]),
            None
        );
        assert_eq!(detect_precompiled_kind(b""), None);

        let fake_component_bytes = b"\x00asm\x0d\x00\x01\x00fake-component-payload";
        let core_sha = sha256_digest(&wasm);
        let bundle_bytes =
            PrecompiledBundle::serialize(&engine, fake_component_bytes, &[(core_sha, &module)])
                .unwrap();

        // Component bundle ends with a `WTMS0003` core artifact trailer, yet must classify as
        // `PrecompiledKind::Component`!
        assert!(bundle_bytes.ends_with(&SERIALIZED_MODULE_MAGIC_V3));
        assert_eq!(
            detect_precompiled_kind(&bundle_bytes),
            Some(PrecompiledKind::Component)
        );

        // Deserialize on a fresh compiler-disabled Engine with identical settings.
        let mut run_cfg = Config::new();
        run_cfg.enable_compiler(false);
        let run_engine = Engine::new(&run_cfg).unwrap();
        // SAFETY: `bundle_bytes` was just produced by `PrecompiledBundle::serialize` in this test.
        let bundle = unsafe { PrecompiledBundle::deserialize(&run_engine, &bundle_bytes) }.unwrap();
        assert!(Engine::same(bundle.engine(), &run_engine));
        assert_eq!(bundle.component_bytes(), fake_component_bytes);
        assert_eq!(bundle.modules().len(), 1);
        assert_eq!(bundle.modules()[0].0, core_sha);

        let mut store = Store::new(&run_engine, ());
        let inst = Instance::new(&mut store, &bundle.modules()[0].1, &[]).unwrap();
        let add = inst
            .get_typed_func::<(i32, i32), i32>(&mut store, "add")
            .unwrap();
        assert_eq!(add.call(&mut store, (17, 25)).unwrap(), 42);
    }

    #[test]
    fn deserialize_rejects_corrupt_truncated_trailing_and_mismatched_engine() {
        let engine = Engine::default();
        let wasm = sample_wasm();
        let module = Module::new(&engine, &wasm).unwrap();
        let core_sha = sha256_digest(&wasm);
        let comp_bytes = b"\x00asm\x0d\x00\x01\x00";
        let bundle_bytes =
            PrecompiledBundle::serialize(&engine, comp_bytes, &[(core_sha, &module)]).unwrap();

        // 1. Corrupt SHA-256 / payload bit-flip.
        let mut flipped = bundle_bytes.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        let err = unsafe { PrecompiledBundle::deserialize(&engine, &flipped) }.unwrap_err();
        assert!(
            err.to_string().contains("SHA-256"),
            "expected SHA-256 integrity error, got: {err}"
        );

        // 2. Truncated input.
        let err =
            unsafe { PrecompiledBundle::deserialize(&engine, &bundle_bytes[..40]) }.unwrap_err();
        assert!(err.to_string().contains("truncated"));

        let err = unsafe {
            PrecompiledBundle::deserialize(&engine, &bundle_bytes[..bundle_bytes.len() - 4])
        }
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256"));

        // 3. Crafted trailing bytes with recomputed valid SHA-256 still fail framing check!
        let mut with_trailing = bundle_bytes.clone();
        with_trailing.extend_from_slice(b"junk");
        let recomputed: [u8; 32] = Sha256::digest(&with_trailing[BUNDLE_PREFIX_LEN..]).into();
        with_trailing[52..84].copy_from_slice(&recomputed);
        let err = unsafe { PrecompiledBundle::deserialize(&engine, &with_trailing) }.unwrap_err();
        assert!(
            err.to_string().contains("trailing"),
            "expected trailing bytes rejection, got: {err}"
        );

        // 4. Engine config mismatch (fuel vs no-fuel, spectre vs no-spectre, opt_level diff).
        let mut fuel_cfg = Config::new();
        fuel_cfg.consume_fuel(true);
        let fuel_engine = Engine::new(&fuel_cfg).unwrap();
        let err =
            unsafe { PrecompiledBundle::deserialize(&fuel_engine, &bundle_bytes) }.unwrap_err();
        assert!(
            err.to_string().contains("compatibility hash")
                || err.to_string().contains("fingerprint"),
            "expected engine mismatch error, got: {err}"
        );

        let mut opt_cfg = Config::new();
        opt_cfg.opt_level(OptLevel::None);
        let opt_engine = Engine::new(&opt_cfg).unwrap();
        let err =
            unsafe { PrecompiledBundle::deserialize(&opt_engine, &bundle_bytes) }.unwrap_err();
        assert!(
            err.to_string().contains("fingerprint"),
            "expected config fingerprint mismatch for OptLevel diff, got: {err}"
        );

        // 5. Serialize rejects Module from a different Engine.
        let other_engine = Engine::default();
        let err = PrecompiledBundle::serialize(&other_engine, comp_bytes, &[(core_sha, &module)])
            .unwrap_err();
        assert!(err.to_string().contains("different Engine"));
    }

    struct PrivateTestDir(std::path::PathBuf);

    impl PrivateTestDir {
        fn new(tag: &str) -> Self {
            use std::collections::hash_map::RandomState;
            use std::hash::{BuildHasher, Hasher};

            let base = std::env::temp_dir();
            for attempt in 0..64u64 {
                let mut hasher = RandomState::new().build_hasher();
                hasher.write_u64(attempt);
                hasher.write_u32(std::process::id());
                let nonce = hasher.finish();
                let dir = base.join(format!(
                    "wtime-bundle-{tag}-{}-{nonce:016x}",
                    std::process::id()
                ));
                #[cfg(unix)]
                let res = {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&dir)
                };
                #[cfg(windows)]
                let res = {
                    use std::os::windows::ffi::OsStrExt;
                    let sid = crate::os_windows::current_process_user_sid().unwrap();
                    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
                    wide.push(0);
                    crate::os_windows::create_private_dir_wide(&wide, &sid)
                };
                #[cfg(not(any(unix, windows)))]
                let res = std::fs::create_dir(&dir);

                match res {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("failed to create private test dir '{}': {e}", dir.display()),
                }
            }
            panic!("failed to allocate unique private test directory after 64 attempts");
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn deserialize_file_round_trip_and_missing_file_error() {
        use std::io::Write;

        let engine = Engine::default();
        let wasm = sample_wasm();
        let module = Module::new(&engine, &wasm).unwrap();
        let bundle_bytes =
            PrecompiledBundle::serialize(&engine, b"component", &[(sha256_digest(&wasm), &module)])
                .unwrap();

        let dir = PrivateTestDir::new("unit");
        let path = dir.path().join("sample.cwasm");
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            f.write_all(&bundle_bytes).unwrap();
            f.sync_all().unwrap();
        }
        // SAFETY: `path` was exclusively created inside an owner-only private temp dir and holds
        // the exact bytes just produced by `PrecompiledBundle::serialize`.
        let loaded = unsafe { PrecompiledBundle::deserialize_file(&engine, &path) }.unwrap();
        assert_eq!(loaded.component_bytes(), b"component");
        assert_eq!(loaded.modules().len(), 1);

        let missing = dir.path().join("does-not-exist.cwasm");
        assert!(unsafe { PrecompiledBundle::deserialize_file(&engine, &missing) }.is_err());
    }

    #[test]
    fn detect_precompiled_kind_rejects_raw_wasm_and_non_elf_with_crafted_wtms0002_trailer() {
        // Craft a raw Core Wasm module ending with a custom section whose final 20 bytes match
        // `WTMS0002` with exact consistent `(ver_len, so_len)` lengths!
        let mut core_wasm = CORE_WASM_HEADER.to_vec();
        // Custom section (id=0): name="x" (2 bytes) + 80 bytes padding + 20-byte WTMS0002 trailer.
        // Total file length = 8 (header) + 1 (id) + 1 (len=102) + 2 (name) + 80 + 20 = 112.
        // Choose so_len = 80, ver_len = 12 => 80 + 12 + 20 = 112!
        let mut custom = Vec::new();
        custom.push(1); // name len = 1
        custom.push(b'x');
        custom.extend_from_slice(&[0u8; 80]);
        custom.extend_from_slice(&12u32.to_le_bytes()); // ver_len
        custom.extend_from_slice(&80u64.to_le_bytes()); // so_len
        custom.extend_from_slice(&SERIALIZED_MODULE_MAGIC_V2);
        core_wasm.push(0); // custom section id
        core_wasm.push(custom.len() as u8);
        core_wasm.extend_from_slice(&custom);
        assert_eq!(core_wasm.len(), 80 + 12 + 20);
        assert_eq!(
            detect_precompiled_kind(&core_wasm),
            None,
            "raw core Wasm with trailing custom section mimicking WTMS0002 must not be classified as precompiled"
        );

        // Same adversarial custom section inside a raw Component binary.
        let mut comp_wasm = COMPONENT_WASM_HEADER.to_vec();
        comp_wasm.push(0);
        comp_wasm.push(custom.len() as u8);
        comp_wasm.extend_from_slice(&custom);
        assert_eq!(comp_wasm.len(), 80 + 12 + 20);
        assert_eq!(
            detect_precompiled_kind(&comp_wasm),
            None,
            "raw component Wasm with trailing custom section mimicking WTMS0002 must not be classified as precompiled"
        );

        // Non-Wasm, non-ELF buffer ending in a length-consistent WTMS0002 trailer must also be None.
        let mut non_elf = vec![0x42u8; 92];
        non_elf.extend_from_slice(&12u32.to_le_bytes());
        non_elf.extend_from_slice(&80u64.to_le_bytes());
        non_elf.extend_from_slice(&SERIALIZED_MODULE_MAGIC_V2);
        assert_eq!(
            detect_precompiled_kind(&non_elf),
            None,
            "non-ELF buffer lacking \\x7fELF header prefix must not classify as WTMS0002 CoreModule"
        );
    }

    #[test]
    fn serialize_and_deserialize_enforce_core_module_source_wasm_sha256_binding() {
        let engine = Engine::default();
        let wasm_add = sample_wasm();
        let wasm_sub = wat::parse_str(
            r#"(module
                (func (export "add") (param i32 i32) (result i32)
                    (i32.sub (local.get 0) (local.get 1))))"#,
        )
        .unwrap();
        let mod_add = Module::new(&engine, &wasm_add).unwrap();
        let mod_sub = Module::new(&engine, &wasm_sub).unwrap();
        let sha_add = sha256_digest(&wasm_add);
        let sha_sub = sha256_digest(&wasm_sub);
        assert_ne!(sha_add, sha_sub);
        assert_eq!(mod_add.source_wasm_sha256(), Some(sha_add));
        assert_eq!(mod_sub.source_wasm_sha256(), Some(sha_sub));

        let comp_bytes = b"\x00asm\x0d\x00\x01\x00";

        // 1. `PrecompiledBundle::serialize` rejects pairing `sha_add` with `mod_sub`.
        let err =
            PrecompiledBundle::serialize(&engine, comp_bytes, &[(sha_add, &mod_sub)]).unwrap_err();
        assert!(
            err.to_string().contains("source Wasm SHA-256"),
            "expected source Wasm SHA-256 mismatch error, got: {err}"
        );

        // 2. Forged raw `WTCMP01\0` bytes that pair `sha_add` with `mod_sub`'s serialized
        //    artifact (even with valid recomputed outer SHA-256) are rejected by `deserialize`!
        let mut forged =
            PrecompiledBundle::serialize(&engine, comp_bytes, &[(sha_sub, &mod_sub)]).unwrap();
        let entry_sha_offset = BUNDLE_HEADER_LEN + comp_bytes.len();
        assert_eq!(&forged[entry_sha_offset..entry_sha_offset + 32], &sha_sub);
        forged[entry_sha_offset..entry_sha_offset + 32].copy_from_slice(&sha_add);
        let recomputed: [u8; 32] = Sha256::digest(&forged[BUNDLE_PREFIX_LEN..]).into();
        forged[52..84].copy_from_slice(&recomputed);

        let err = unsafe { PrecompiledBundle::deserialize(&engine, &forged) }.unwrap_err();
        assert!(
            err.to_string().contains("source Wasm SHA-256"),
            "expected deserialize to reject mismatched module source Wasm SHA-256, got: {err}"
        );

        // 3. Raw `Module::from_so_bytes` without source Wasm identity is also rejected by `serialize`.
        let ser_add = mod_add.serialize().unwrap();
        let so_len = u64::from_le_bytes(
            ser_add[ser_add.len() - 16..ser_add.len() - 8]
                .try_into()
                .unwrap(),
        ) as usize;
        let raw_mod =
            unsafe { Module::from_so_bytes(&engine, ser_add[..so_len].to_vec()) }.unwrap();
        assert_eq!(raw_mod.source_wasm_sha256(), None);
        let err =
            PrecompiledBundle::serialize(&engine, comp_bytes, &[(sha_add, &raw_mod)]).unwrap_err();
        assert!(
            err.to_string().contains("lacks source Wasm SHA-256"),
            "expected missing source Wasm SHA-256 error, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deserialize_file_rejects_unix_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = PrivateTestDir::new("fifo");
        let fifo_path = dir.path().join("no_writer.fifo");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path inside our private temp dir.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let engine = Engine::default();
        // With `O_NONBLOCK`, opening a FIFO with no writer returns immediately and fails the
        // regular-file check rather than hanging forever.
        let err = unsafe { PrecompiledBundle::deserialize_file(&engine, &fifo_path) }.unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "expected regular-file rejection for FIFO, got: {err}"
        );
    }
}
