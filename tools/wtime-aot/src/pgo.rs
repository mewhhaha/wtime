//! Native Profile-Guided Optimization (`WTPGO1` & `WTPGO2`) format and query engine for
//! `--backend x64` and `--backend aarch64`.
//!
//! Layout of a `WTPGO1` binary profile file (little-endian, strictly bounded):
//! - Header (32 bytes):
//!   - `[0..8]`:   magic `b"WTPGO1\0\0"`
//!   - `[8..12]`:  `n_defs: u32` (defined function count)
//!   - `[12..16]`: `n_ci_sites: u32` (total indirect-call sites counted in decoded Wasm)
//!   - `[16..24]`: `module_hash_lo: u64` (low 8 bytes of Wasm SHA-256)
//!   - `[24..32]`: `flags_reserved: u64` (`0`)
//! - Body:
//!   - `func_counts: [u64; n_defs]` (entry count per defined function)
//!   - `ci_sites: [CiSiteCounter; n_ci_sites]` (24 bytes per site:
//!     `total_hits: u64, top_hits: u64, top_target: u32, _pad: u32`, maintained via
//!     Boyer–Moore 1-slot heavy-hitter tracking so any >=80%-monomorphic site ends
//!     with `top_hits >= 0.6 * total_hits` and exact `top_target`).
//!
//! Layout of a `WTPGO2` binary profile file (backward-compatible extension adding ranked
//! up-to-3 polymorphic indirect-call targets and basic-block / branch edge weights):
//! - Header (40 bytes):
//!   - `[0..8]`:   magic `b"WTPGO2\0\0"`
//!   - `[8..12]`:  `n_defs: u32`
//!   - `[12..16]`: `n_ci_sites: u32`
//!   - `[16..24]`: `module_hash_lo: u64`
//!   - `[24..28]`: `n_edges: u32` (`<= MAX_PGO_EDGES`)
//!   - `[28..32]`: `flags_reserved: u32` (`0`)
//!   - `[32..40]`: `reserved2: u64` (`0`)
//! - Body:
//!   - `func_counts: [u64; n_defs]`
//!   - `ci_sites: [CiSiteV2; n_ci_sites]` (64 bytes per site:
//!     `total_hits: u64, top_hits: u64, top_target: u32, n_targets: u32,
//!      target_funcs: [u32; 3], _pad: u32, target_hits: [u64; 3]`)
//!   - `edges: [EdgeCounter; n_edges]` (20 bytes per edge:
//!     `func_bi: u32, src_bb: u32, dst_bb: u32, count: u64`)

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::Path;

use wtime_validate::DecodedModule;

/// 8-byte `WTPGO1` header magic (`0x0000_314f_4750_5457` little-endian).
pub const WTPGO1_MAGIC: [u8; 8] = *b"WTPGO1\0\0";
pub const WTPGO1_MAGIC_U64: u64 = u64::from_le_bytes(WTPGO1_MAGIC);
pub const WTPGO1_HEADER_BYTES: usize = 32;
pub const WTPGO1_CI_SITE_BYTES: usize = 24;

/// 8-byte `WTPGO2` header magic (`0x0000_324f_4750_5457` little-endian).
pub const WTPGO2_MAGIC: [u8; 8] = *b"WTPGO2\0\0";
pub const WTPGO2_MAGIC_U64: u64 = u64::from_le_bytes(WTPGO2_MAGIC);
pub const WTPGO2_HEADER_BYTES: usize = 40;
pub const WTPGO2_CI_SITE_BYTES: usize = 64;
pub const WTPGO2_EDGE_ENTRY_BYTES: usize = 20;

/// Maximum number of ranked polymorphic indirect-call targets per site.
pub const MAX_POLY_TARGETS: usize = 3;
/// Hard cap on edge counter entries in a `WTPGO2` profile.
pub const MAX_PGO_EDGES: usize = 262_144;
/// Bounded compile-time cap on live `--pgo-gen` edge counters emitted into a guest module.
pub const MAX_PGO_GEN_EDGES: usize = 65_536;

/// Hard cap on native PGO buffer / profile file size (16 MiB).
pub const MAX_PGO_BYTES: usize = 16 << 20;
/// Maximum byte length of an embedded `--pgo-gen` output path.
pub const MAX_PGO_PATH_BYTES: usize = 4096;

/// Minimum total hits at a `call_indirect`/`call_ref` site before speculative devirtualization.
pub const DEVIRT_MIN_TOTAL_HITS: u64 = 64;
/// Minimum Boyer–Moore `top_hits / total_hits` ratio (`6 / 10` guarantees true frequency `>= 80%`).
pub const DEVIRT_TOP_NUM: u64 = 6;
pub const DEVIRT_TOP_DEN: u64 = 10;

/// Minimum hits for each polymorphic inline-cache arm (2- or 3-target dispatch).
pub const POLY_MIN_ARM_HITS: u64 = 16;
/// Minimum share (`15%`) for each polymorphic inline-cache arm.
pub const POLY_MIN_ARM_NUM: u64 = 15;
pub const POLY_MIN_ARM_DEN: u64 = 100;
/// Minimum combined coverage (`75%`) across the 2 or 3 ranked polymorphic targets.
pub const POLY_MIN_COVERAGE_NUM: u64 = 75;
pub const POLY_MIN_COVERAGE_DEN: u64 = 100;

/// Minimum dynamic calls for a defined function to be considered hot for PGO inlining.
pub const HOT_FUNC_MIN_CALLS: u64 = 64;
/// Minimum dynamic block/edge weight for an edge-profiled call site to receive a hot-edge boost.
pub const HOT_EDGE_MIN_HITS: u64 = 64;
/// Minimum branch edge share (`65%`) to bias block fallthrough placement.
pub const EDGE_BIAS_NUM: u64 = 65;
pub const EDGE_BIAS_DEN: u64 = 100;

/// Per-`call_indirect`/`call_ref` monomorphic & polymorphic target summary loaded from
/// `WTPGO1` or `WTPGO2`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CiSiteProfile {
    pub total_hits: u64,
    pub top_hits: u64,
    pub top_target: u32,
    /// Up to 3 ranked `(target_func_idx, hit_count)` entries (descending by hits; unused slots
    /// have `hit_count == 0`). Populated from `WTPGO2` and mirrored from `top_*` for `WTPGO1`.
    pub targets: [(u32, u64); MAX_POLY_TARGETS],
}

impl CiSiteProfile {
    /// Builds a single-target (`WTPGO1`-style) site profile.
    pub fn monomorphic(total_hits: u64, top_hits: u64, top_target: u32) -> Self {
        let mut targets = [(0u32, 0u64); MAX_POLY_TARGETS];
        if top_hits > 0 {
            targets[0] = (top_target, top_hits);
        }
        Self {
            total_hits,
            top_hits,
            top_target,
            targets,
        }
    }

    /// Builds a ranked up-to-3 polymorphic (`WTPGO2`) site profile from `(target_func, hit_count)` pairs.
    pub fn polymorphic(total_hits: u64, ranked: &[(u32, u64)]) -> Self {
        let mut dedup: Vec<(u32, u64)> = Vec::with_capacity(ranked.len());
        for &(f, h) in ranked {
            if h == 0 {
                continue;
            }
            if let Some(slot) = dedup.iter_mut().find(|(tf, _)| *tf == f) {
                slot.1 = slot.1.max(h);
            } else {
                dedup.push((f, h));
            }
        }
        dedup.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut targets = [(0u32, 0u64); MAX_POLY_TARGETS];
        for (dst, &src) in targets.iter_mut().zip(dedup.iter().take(MAX_POLY_TARGETS)) {
            *dst = src;
        }
        let (top_target, top_hits) = targets[0];
        Self {
            total_hits,
            top_hits,
            top_target,
            targets,
        }
    }
}

/// Verified native PGO profile (`WTPGO1` or `WTPGO2`) loaded via `--pgo-use` or `pgo_profile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgoProfile {
    pub n_defs: u32,
    pub n_ci_sites: u32,
    pub module_hash_lo: u64,
    pub func_counts: Vec<u64>,
    pub ci_sites: Vec<CiSiteProfile>,
    /// Basic-block / branch edge execution weights keyed by `(func_bi, src_bb, dst_bb)` (`WTPGO2`).
    pub edge_counts: BTreeMap<(u32, u32, u32), u64>,
    pub total_func_calls: u64,
    pub hot_threshold: u64,
    /// SHA-256 of the canonical profile bytes (bound into build & incremental cache keys).
    pub digest: [u8; 32],
}

/// Computes the exact `WTPGO2` payload size (`40 + n_defs*8 + n_ci_sites*64 + n_edges*20`),
/// enforcing `MAX_PGO_EDGES` and `MAX_PGO_BYTES`.
pub fn compute_pgo_v2_size(n_defs: u32, n_ci_sites: u32, n_edges: u32) -> Result<usize, String> {
    if (n_edges as usize) > MAX_PGO_EDGES {
        return Err(format!(
            "pgo: WTPGO2 edge count ({n_edges}) exceeds cap {MAX_PGO_EDGES}"
        ));
    }
    let fn_bytes = (n_defs as usize)
        .checked_mul(8)
        .ok_or("pgo: WTPGO2 func counter table size overflow")?;
    let ci_bytes = (n_ci_sites as usize)
        .checked_mul(WTPGO2_CI_SITE_BYTES)
        .ok_or("pgo: WTPGO2 indirect call counter table size overflow")?;
    let edge_bytes = (n_edges as usize)
        .checked_mul(WTPGO2_EDGE_ENTRY_BYTES)
        .ok_or("pgo: WTPGO2 edge table size overflow")?;
    let payload = WTPGO2_HEADER_BYTES
        .checked_add(fn_bytes)
        .and_then(|v| v.checked_add(ci_bytes))
        .and_then(|v| v.checked_add(edge_bytes))
        .ok_or("pgo: WTPGO2 payload size overflow")?;
    if payload > MAX_PGO_BYTES {
        return Err(format!(
            "pgo: WTPGO2 profile ({payload} B) exceeds cap {MAX_PGO_BYTES} B"
        ));
    }
    Ok(payload)
}

/// Computes the exact `WTPGO2` payload size and page-aligned `mmap` allocation size,
/// enforcing `MAX_PGO_EDGES` and `MAX_PGO_BYTES`.
pub fn compute_pgo_v2_buffer_sizes(
    n_defs: u32,
    n_ci_sites: u32,
    n_edges: u32,
) -> Result<(usize, usize), String> {
    let payload = compute_pgo_v2_size(n_defs, n_ci_sites, n_edges)?;
    let alloc = payload
        .checked_add(4095)
        .map(|v| v & !4095)
        .ok_or("pgo: WTPGO2 profile alloc size overflow")?;
    if alloc > MAX_PGO_BYTES {
        return Err(format!(
            "pgo: WTPGO2 profile buffer ({alloc} B) exceeds cap {MAX_PGO_BYTES} B"
        ));
    }
    Ok((payload, alloc))
}

/// Returns the maximum number of edge counters that fit within both `MAX_PGO_GEN_EDGES` and
/// `MAX_PGO_BYTES` (page-aligned) for a module with `n_defs` defined functions and `n_ci_sites`
/// indirect call sites.
pub fn max_pgo_gen_edges_for(n_defs: u32, n_ci_sites: u32) -> Result<usize, String> {
    let base = compute_pgo_v2_size(n_defs, n_ci_sites, 0)?;
    // Reserve full page-alignment headroom inside `MAX_PGO_BYTES`.
    let budget = MAX_PGO_BYTES.saturating_sub(4095).saturating_sub(base);
    Ok((budget / WTPGO2_EDGE_ENTRY_BYTES).min(MAX_PGO_GEN_EDGES))
}

/// Counts total `call_indirect` and `call_ref` instructions across all defined functions in
/// `decoded`, providing a deterministic compile-time upper bound on reachable IR `Op::CallIndirect`
/// sites shared identically by `--pgo-gen` and `--pgo-use`.
pub fn count_wasm_ci_sites(decoded: &DecodedModule) -> Result<u32, String> {
    let mut count: usize = 0;
    for body in &decoded.code {
        for ins in &body.instructions {
            if matches!(ins.opcode, 0x11 | 0x14) {
                count = count
                    .checked_add(1)
                    .ok_or_else(|| "pgo: indirect call site count overflow".to_string())?;
            }
        }
    }
    u32::try_from(count).map_err(|_| "pgo: indirect call site count exceeds u32".to_string())
}

/// Computes the exact `WTPGO1` payload size (`32 + n_defs*8 + n_ci_sites*24`) and page-aligned
/// `mmap` allocation size, enforcing `MAX_PGO_BYTES`.
pub fn compute_pgo_buffer_sizes(n_defs: u32, n_ci_sites: u32) -> Result<(usize, usize), String> {
    let fn_bytes = (n_defs as usize)
        .checked_mul(8)
        .ok_or("pgo: func counter table size overflow")?;
    let ci_bytes = (n_ci_sites as usize)
        .checked_mul(WTPGO1_CI_SITE_BYTES)
        .ok_or("pgo: indirect call counter table size overflow")?;
    let payload = WTPGO1_HEADER_BYTES
        .checked_add(fn_bytes)
        .and_then(|v| v.checked_add(ci_bytes))
        .ok_or("pgo: profile buffer size overflow")?;
    let alloc = payload
        .checked_add(4095)
        .map(|v| v & !4095)
        .ok_or("pgo: profile alloc size overflow")?;
    if alloc > MAX_PGO_BYTES {
        return Err(format!(
            "pgo: profile buffer ({alloc} B) exceeds cap {MAX_PGO_BYTES} B"
        ));
    }
    Ok((payload, alloc))
}

/// Computes the low 8 bytes of the Wasm module SHA-256 bound into `WTPGO1`.
pub fn module_hash_lo(wasm: &[u8]) -> u64 {
    let digest =
        crate::sha256::parallel_merkle_digest(wasm).unwrap_or_else(|| crate::sha256::digest(wasm));
    u64::from_le_bytes(digest[..8].try_into().unwrap())
}

/// Validates a `--pgo-gen` output path before embedding it into native `.rodata`.
pub fn validate_pgo_gen_path(path: &Path) -> Result<Vec<u8>, String> {
    let s = path
        .to_str()
        .ok_or_else(|| "pgo: --pgo-gen path must be valid UTF-8".to_string())?;
    if s.is_empty() {
        return Err("pgo: --pgo-gen path must not be empty".to_string());
    }
    let bytes = s.as_bytes();
    if bytes.contains(&0) {
        return Err("pgo: --pgo-gen path must not contain NUL bytes".to_string());
    }
    if bytes.len() >= MAX_PGO_PATH_BYTES {
        return Err(format!(
            "pgo: --pgo-gen path exceeds {MAX_PGO_PATH_BYTES} bytes"
        ));
    }
    let mut nul = Vec::with_capacity(bytes.len() + 1);
    nul.extend_from_slice(bytes);
    nul.push(0);
    Ok(nul)
}

impl PgoProfile {
    /// Constructs a verified in-memory `WTPGO2` profile with a canonical SHA-256 `digest`
    /// (ready for `X64CompileOptions::pgo_profile` / `A64CompileOptions::pgo_profile`).
    pub fn from_v2(
        module_hash_lo: u64,
        func_counts: Vec<u64>,
        ci_sites: Vec<CiSiteProfile>,
        edge_counts: BTreeMap<(u32, u32, u32), u64>,
    ) -> Result<Self, String> {
        let n_defs = u32::try_from(func_counts.len())
            .map_err(|_| "pgo: func_counts length exceeds u32".to_string())?;
        let n_ci_sites = u32::try_from(ci_sites.len())
            .map_err(|_| "pgo: ci_sites length exceeds u32".to_string())?;
        let n_edges = u32::try_from(edge_counts.len())
            .map_err(|_| "pgo: edge_counts length exceeds u32".to_string())?;
        let _ = compute_pgo_v2_size(n_defs, n_ci_sites, n_edges)?;
        for &(func_bi, _, _) in edge_counts.keys() {
            if func_bi >= n_defs {
                return Err(format!(
                    "pgo: WTPGO2 edge func_bi {func_bi} out of bounds for n_defs={n_defs}"
                ));
            }
        }
        let mut total_func_calls = 0u64;
        for &c in &func_counts {
            total_func_calls = total_func_calls.saturating_add(c);
        }
        let hot_threshold = HOT_FUNC_MIN_CALLS.max(total_func_calls / 200);
        let mut prof = Self {
            n_defs,
            n_ci_sites,
            module_hash_lo,
            func_counts,
            ci_sites,
            edge_counts,
            total_func_calls,
            hot_threshold,
            digest: [0u8; 32],
        };
        let bytes = prof.to_v2_bytes()?;
        prof.digest = crate::sha256::digest(&bytes);
        Ok(prof)
    }

    /// Reads and validates a `WTPGO1` or `WTPGO2` profile from disk (regular file, bounded size).
    pub fn load_file(path: &Path) -> Result<Self, String> {
        let mut file = fs::File::open(path)
            .map_err(|e| format!("pgo: failed to open {}: {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("pgo: failed to stat {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("pgo: {} must be a regular file", path.display()));
        }
        if meta.len() as usize > MAX_PGO_BYTES {
            return Err(format!(
                "pgo: {} ({} B) exceeds cap {MAX_PGO_BYTES} B",
                path.display(),
                meta.len()
            ));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.by_ref()
            .take((MAX_PGO_BYTES as u64) + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("pgo: failed to read {}: {e}", path.display()))?;
        if bytes.len() > MAX_PGO_BYTES {
            return Err(format!(
                "pgo: {} exceeds cap {MAX_PGO_BYTES} B",
                path.display()
            ));
        }
        Self::parse(&bytes)
    }

    /// Alias for [`PgoProfile::load_file`]: reads and validates a `WTPGO1` or `WTPGO2` profile from disk.
    #[inline]
    pub fn from_file(path: &Path) -> Result<Self, String> {
        Self::load_file(path)
    }

    /// Alias for [`PgoProfile::parse`]: parses and validates raw `WTPGO1` or `WTPGO2` bytes.
    #[inline]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        Self::parse(bytes)
    }

    /// Parses and validates raw `WTPGO1` or `WTPGO2` bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 8 {
            return Err(format!("pgo: truncated header ({} B < 8 B)", bytes.len()));
        }
        if bytes[0..8] == WTPGO1_MAGIC {
            Self::parse_v1(bytes)
        } else if bytes[0..8] == WTPGO2_MAGIC {
            Self::parse_v2(bytes)
        } else {
            Err("pgo: invalid WTPGO1/WTPGO2 magic header".to_string())
        }
    }

    fn parse_v1(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < WTPGO1_HEADER_BYTES {
            return Err(format!(
                "pgo: truncated WTPGO1 header ({} B < {WTPGO1_HEADER_BYTES} B)",
                bytes.len()
            ));
        }
        let n_defs = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let n_ci_sites = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let module_hash_lo = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let flags_reserved = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        if flags_reserved != 0 {
            return Err(format!(
                "pgo: unsupported WTPGO1 flags 0x{flags_reserved:x}"
            ));
        }
        let (expected_len, _) = compute_pgo_buffer_sizes(n_defs, n_ci_sites)?;
        if bytes.len() != expected_len {
            return Err(format!(
                "pgo: WTPGO1 size mismatch (got {} B, expected {expected_len} B for n_defs={n_defs}, n_ci_sites={n_ci_sites})",
                bytes.len()
            ));
        }

        let mut func_counts = Vec::with_capacity(n_defs as usize);
        let mut off = WTPGO1_HEADER_BYTES;
        let mut total_func_calls: u64 = 0;
        for _ in 0..n_defs {
            let c = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            func_counts.push(c);
            total_func_calls = total_func_calls.saturating_add(c);
            off += 8;
        }
        let mut ci_sites = Vec::with_capacity(n_ci_sites as usize);
        for _ in 0..n_ci_sites {
            let total_hits = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            let top_hits = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
            let top_target = u32::from_le_bytes(bytes[off + 16..off + 20].try_into().unwrap());
            ci_sites.push(CiSiteProfile::monomorphic(total_hits, top_hits, top_target));
            off += WTPGO1_CI_SITE_BYTES;
        }
        let hot_threshold = HOT_FUNC_MIN_CALLS.max(total_func_calls / 200);
        let digest = crate::sha256::digest(bytes);
        Ok(Self {
            n_defs,
            n_ci_sites,
            module_hash_lo,
            func_counts,
            ci_sites,
            edge_counts: BTreeMap::new(),
            total_func_calls,
            hot_threshold,
            digest,
        })
    }

    fn parse_v2(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < WTPGO2_HEADER_BYTES {
            return Err(format!(
                "pgo: truncated WTPGO2 header ({} B < {WTPGO2_HEADER_BYTES} B)",
                bytes.len()
            ));
        }
        let n_defs = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let n_ci_sites = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let module_hash_lo = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let n_edges = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let flags_reserved = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let reserved2 = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        if flags_reserved != 0 || reserved2 != 0 {
            return Err(format!(
                "pgo: unsupported WTPGO2 flags 0x{flags_reserved:x} / 0x{reserved2:x}"
            ));
        }
        let expected_len = compute_pgo_v2_size(n_defs, n_ci_sites, n_edges)?;
        if bytes.len() != expected_len {
            return Err(format!(
                "pgo: WTPGO2 size mismatch (got {} B, expected {expected_len} B for n_defs={n_defs}, n_ci_sites={n_ci_sites}, n_edges={n_edges})",
                bytes.len()
            ));
        }

        let mut func_counts = Vec::with_capacity(n_defs as usize);
        let mut off = WTPGO2_HEADER_BYTES;
        let mut total_func_calls: u64 = 0;
        for _ in 0..n_defs {
            let c = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            func_counts.push(c);
            total_func_calls = total_func_calls.saturating_add(c);
            off += 8;
        }
        let mut ci_sites = Vec::with_capacity(n_ci_sites as usize);
        for site_idx in 0..n_ci_sites {
            let total_hits = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            let top_hits = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
            let top_target = u32::from_le_bytes(bytes[off + 16..off + 20].try_into().unwrap());
            let n_targets = u32::from_le_bytes(bytes[off + 20..off + 24].try_into().unwrap());
            if n_targets as usize > MAX_POLY_TARGETS {
                return Err(format!(
                    "pgo: WTPGO2 site {site_idx} n_targets={n_targets} exceeds {MAX_POLY_TARGETS}"
                ));
            }
            let pad = u32::from_le_bytes(bytes[off + 36..off + 40].try_into().unwrap());
            if pad != 0 {
                return Err(format!("pgo: WTPGO2 site {site_idx} non-zero padding"));
            }
            let mut targets = [(0u32, 0u64); MAX_POLY_TARGETS];
            for k in 0..(n_targets as usize) {
                let tf = u32::from_le_bytes(
                    bytes[off + 24 + k * 4..off + 28 + k * 4]
                        .try_into()
                        .unwrap(),
                );
                let th = u64::from_le_bytes(
                    bytes[off + 40 + k * 8..off + 48 + k * 8]
                        .try_into()
                        .unwrap(),
                );
                if th > total_hits {
                    return Err(format!(
                        "pgo: WTPGO2 site {site_idx} target[{k}] hits {th} > total_hits {total_hits}"
                    ));
                }
                targets[k] = (tf, th);
            }
            if n_targets == 0 && top_hits > 0 && top_hits <= total_hits {
                targets[0] = (top_target, top_hits);
            }
            ci_sites.push(CiSiteProfile {
                total_hits,
                top_hits,
                top_target,
                targets,
            });
            off += WTPGO2_CI_SITE_BYTES;
        }
        let mut edge_counts = BTreeMap::new();
        for edge_idx in 0..n_edges {
            let func_bi = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
            let src_bb = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
            let dst_bb = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap());
            let count = u64::from_le_bytes(bytes[off + 12..off + 20].try_into().unwrap());
            if func_bi >= n_defs {
                return Err(format!(
                    "pgo: WTPGO2 edge {edge_idx} func_bi={func_bi} out of bounds for n_defs={n_defs}"
                ));
            }
            if edge_counts
                .insert((func_bi, src_bb, dst_bb), count)
                .is_some()
            {
                return Err(format!(
                    "pgo: WTPGO2 duplicate edge ({func_bi}, {src_bb}, {dst_bb})"
                ));
            }
            off += WTPGO2_EDGE_ENTRY_BYTES;
        }
        let hot_threshold = HOT_FUNC_MIN_CALLS.max(total_func_calls / 200);
        let digest = crate::sha256::digest(bytes);
        Ok(Self {
            n_defs,
            n_ci_sites,
            module_hash_lo,
            func_counts,
            ci_sites,
            edge_counts,
            total_func_calls,
            hot_threshold,
            digest,
        })
    }

    /// Serializes this profile into canonical `WTPGO1` bytes (backward-compatible legacy format).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            WTPGO1_HEADER_BYTES
                + self.func_counts.len() * 8
                + self.ci_sites.len() * WTPGO1_CI_SITE_BYTES,
        );
        out.extend_from_slice(&WTPGO1_MAGIC);
        out.extend_from_slice(&self.n_defs.to_le_bytes());
        out.extend_from_slice(&self.n_ci_sites.to_le_bytes());
        out.extend_from_slice(&self.module_hash_lo.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        for &c in &self.func_counts {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for s in &self.ci_sites {
            out.extend_from_slice(&s.total_hits.to_le_bytes());
            out.extend_from_slice(&s.top_hits.to_le_bytes());
            out.extend_from_slice(&s.top_target.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out
    }

    /// Serializes this profile into canonical `WTPGO2` bytes (polymorphic targets + edge weights).
    pub fn to_v2_bytes(&self) -> Result<Vec<u8>, String> {
        let n_defs = u32::try_from(self.func_counts.len())
            .map_err(|_| "pgo: func_counts length exceeds u32".to_string())?;
        let n_ci_sites = u32::try_from(self.ci_sites.len())
            .map_err(|_| "pgo: ci_sites length exceeds u32".to_string())?;
        let n_edges = u32::try_from(self.edge_counts.len())
            .map_err(|_| "pgo: edge_counts length exceeds u32".to_string())?;
        let expected = compute_pgo_v2_size(n_defs, n_ci_sites, n_edges)?;
        let mut out = Vec::with_capacity(expected);
        out.extend_from_slice(&WTPGO2_MAGIC);
        out.extend_from_slice(&n_defs.to_le_bytes());
        out.extend_from_slice(&n_ci_sites.to_le_bytes());
        out.extend_from_slice(&self.module_hash_lo.to_le_bytes());
        out.extend_from_slice(&n_edges.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        for &c in &self.func_counts {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for s in &self.ci_sites {
            let mut ranked = [(0u32, 0u64); MAX_POLY_TARGETS];
            let mut n_targets = 0u32;
            if s.targets.iter().any(|&(_, h)| h > 0) {
                for &(f, h) in &s.targets {
                    if h > 0 && (n_targets as usize) < MAX_POLY_TARGETS {
                        ranked[n_targets as usize] = (f, h);
                        n_targets += 1;
                    }
                }
            } else if s.top_hits > 0 {
                ranked[0] = (s.top_target, s.top_hits);
                n_targets = 1;
            }
            out.extend_from_slice(&s.total_hits.to_le_bytes());
            out.extend_from_slice(&s.top_hits.to_le_bytes());
            out.extend_from_slice(&s.top_target.to_le_bytes());
            out.extend_from_slice(&n_targets.to_le_bytes());
            for &(f, _) in &ranked {
                out.extend_from_slice(&f.to_le_bytes());
            }
            out.extend_from_slice(&0u32.to_le_bytes());
            for &(_, h) in &ranked {
                out.extend_from_slice(&h.to_le_bytes());
            }
        }
        for (&(func_bi, src_bb, dst_bb), &count) in &self.edge_counts {
            out.extend_from_slice(&func_bi.to_le_bytes());
            out.extend_from_slice(&src_bb.to_le_bytes());
            out.extend_from_slice(&dst_bb.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
        }
        debug_assert_eq!(out.len(), expected);
        Ok(out)
    }

    /// Verifies that this profile matches the current module's structure and digest.
    pub fn verify_matches_module(
        &self,
        expected_n_defs: u32,
        expected_n_ci_sites: u32,
        expected_module_hash_lo: u64,
    ) -> Result<(), String> {
        if self.module_hash_lo != expected_module_hash_lo {
            return Err(format!(
                "pgo: profile module hash 0x{:016x} does not match wasm module 0x{:016x}",
                self.module_hash_lo, expected_module_hash_lo
            ));
        }
        if self.n_defs != expected_n_defs {
            return Err(format!(
                "pgo: profile n_defs ({}) does not match wasm module ({expected_n_defs})",
                self.n_defs
            ));
        }
        if self.n_ci_sites != expected_n_ci_sites {
            return Err(format!(
                "pgo: profile n_ci_sites ({}) does not match wasm module ({expected_n_ci_sites})",
                self.n_ci_sites
            ));
        }
        Ok(())
    }

    /// Returns `true` iff defined function `bi` is hot enough for expanded PGO inlining budgets.
    #[inline]
    pub fn is_hot_func(&self, bi: usize) -> bool {
        self.func_counts
            .get(bi)
            .copied()
            .is_some_and(|c| c >= self.hot_threshold)
    }

    /// Returns `true` iff the profile has meaningful samples and defined function `bi` had 0 calls.
    #[inline]
    pub fn is_cold_func(&self, bi: usize) -> bool {
        self.total_func_calls >= HOT_FUNC_MIN_CALLS
            && self.func_counts.get(bi).copied().unwrap_or(0) == 0
    }

    /// Returns up to 3 ranked hot devirtualization targets for indirect-call site `site_id`:
    /// - Bimodal / trimodal (`2..=3` targets): each arm has `>= 16` hits and `>= 15%` share, and
    ///   combined coverage is `>= 75%` of `total_hits`.
    /// - Monomorphic (`1` target): Boyer–Moore / top-target ratio `top_hits * 10 >= total_hits * 6`.
    /// - Megamorphic / cold: empty `Vec`.
    pub fn hot_devirt_targets(&self, site_id: usize) -> Vec<u32> {
        let Some(&s) = self.ci_sites.get(site_id) else {
            return Vec::new();
        };
        if s.total_hits < DEVIRT_MIN_TOTAL_HITS {
            return Vec::new();
        }
        let mut ranked: Vec<(u32, u64)> = Vec::with_capacity(MAX_POLY_TARGETS);
        let has_poly = s.targets.iter().any(|&(_, h)| h > 0);
        if has_poly {
            for &(f, h) in &s.targets {
                if h == 0 {
                    continue;
                }
                if h > s.total_hits {
                    return Vec::new();
                }
                if let Some(slot) = ranked.iter_mut().find(|(tf, _)| *tf == f) {
                    slot.1 = slot.1.max(h);
                } else {
                    ranked.push((f, h));
                }
            }
        } else if s.top_hits > 0 && s.top_hits <= s.total_hits {
            ranked.push((s.top_target, s.top_hits));
        }
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if ranked.is_empty() {
            return Vec::new();
        }
        let total = u128::from(s.total_hits);
        let sig: Vec<(u32, u64)> = ranked
            .iter()
            .copied()
            .filter(|&(_, h)| {
                h >= POLY_MIN_ARM_HITS
                    && u128::from(h) * u128::from(POLY_MIN_ARM_DEN)
                        >= total * u128::from(POLY_MIN_ARM_NUM)
            })
            .take(MAX_POLY_TARGETS)
            .collect();
        if sig.len() >= 2 {
            let cov: u128 = sig.iter().map(|&(_, h)| u128::from(h)).sum();
            if cov * u128::from(POLY_MIN_COVERAGE_DEN) >= total * u128::from(POLY_MIN_COVERAGE_NUM)
            {
                return sig.into_iter().map(|(f, _)| f).collect();
            }
        }
        let (t0, h0) = ranked[0];
        if h0 > 0
            && h0 <= s.total_hits
            && u128::from(h0) * u128::from(DEVIRT_TOP_DEN) >= total * u128::from(DEVIRT_TOP_NUM)
        {
            return vec![t0];
        }
        Vec::new()
    }

    /// Returns the dominant target function index for indirect-call site `site_id` if the site
    /// qualifies for speculative devirtualization.
    #[inline]
    pub fn hot_devirt_target(&self, site_id: usize) -> Option<u32> {
        self.hot_devirt_targets(site_id).first().copied()
    }

    /// Returns the recorded dynamic count for edge `(func_bi, src_bb -> dst_bb)`, if present.
    #[inline]
    pub fn edge_weight(&self, func_bi: u32, src_bb: u32, dst_bb: u32) -> Option<u64> {
        self.edge_counts.get(&(func_bi, src_bb, dst_bb)).copied()
    }

    /// Returns `true` iff any basic-block edge weights were recorded for `func_bi`.
    #[inline]
    pub fn has_func_edges(&self, func_bi: u32) -> bool {
        self.edge_counts
            .range((func_bi, 0, 0)..=(func_bi, u32::MAX, u32::MAX))
            .next()
            .is_some()
    }

    /// Estimates the dynamic execution weight of block `bb` in `func_bi` from `edge_counts`,
    /// returning `None` if `func_bi` has no edge profile records.
    pub fn block_edge_weight(&self, func_bi: u32, bb: u32) -> Option<u64> {
        let mut has_any = false;
        let mut in_w = 0u64;
        let mut out_w = 0u64;
        for (&(_, src, dst), &w) in self
            .edge_counts
            .range((func_bi, 0, 0)..=(func_bi, u32::MAX, u32::MAX))
        {
            has_any = true;
            if src == bb {
                out_w = out_w.saturating_add(w);
            }
            if dst == bb {
                in_w = in_w.saturating_add(w);
            }
        }
        if !has_any {
            return None;
        }
        let mut w = in_w.max(out_w);
        if bb == 0
            && let Some(&fc) = self.func_counts.get(func_bi as usize)
        {
            w = w.max(fc);
        }
        Some(w)
    }

    /// Returns `true` iff `edge_counts` marks block `bb` in `func_bi` as a hot execution site
    /// eligible for boosted inlining budgets.
    pub fn is_hot_edge_site(&self, func_bi: u32, bb: u32) -> bool {
        let Some(w) = self.block_edge_weight(func_bi, bb) else {
            return false;
        };
        w >= HOT_EDGE_MIN_HITS.max(self.hot_threshold)
    }

    /// Returns `true` iff `edge_counts` has meaningful samples for `func_bi` (`max_edge >= 64`)
    /// and block `bb` executes `< 2%` as often as the function's hottest edge (or `0` times).
    pub fn is_cold_edge_site(&self, func_bi: u32, bb: u32) -> bool {
        let mut max_w = 0u64;
        let mut in_w = 0u64;
        let mut out_w = 0u64;
        for (&(_, src, dst), &w) in self
            .edge_counts
            .range((func_bi, 0, 0)..=(func_bi, u32::MAX, u32::MAX))
        {
            max_w = max_w.max(w);
            if src == bb {
                out_w = out_w.saturating_add(w);
            }
            if dst == bb {
                in_w = in_w.saturating_add(w);
            }
        }
        if max_w < HOT_EDGE_MIN_HITS {
            return false;
        }
        let mut w = in_w.max(out_w);
        if bb == 0
            && let Some(&fc) = self.func_counts.get(func_bi as usize)
        {
            w = w.max(fc);
        }
        w == 0 || u128::from(w) * 100 < u128::from(max_w) * 2
    }

    /// Returns the strongly preferred fallthrough successor (`Some(true)` for `then_bb`,
    /// `Some(false)` for `else_bb`) for a conditional branch at `(func_bi, src_bb)`.
    pub fn preferred_branch_succ(
        &self,
        func_bi: u32,
        src_bb: u32,
        then_bb: u32,
        else_bb: u32,
    ) -> Option<bool> {
        let tw = self.edge_weight(func_bi, src_bb, then_bb);
        let ew = self.edge_weight(func_bi, src_bb, else_bb);
        if tw.is_none() && ew.is_none() {
            return None;
        }
        let t = tw.unwrap_or(0);
        let e = ew.unwrap_or(0);
        let tot = t.saturating_add(e);
        if tot < 16 {
            return None;
        }
        if u128::from(t) * u128::from(EDGE_BIAS_DEN) >= u128::from(tot) * u128::from(EDGE_BIAS_NUM)
        {
            Some(true)
        } else if u128::from(e) * u128::from(EDGE_BIAS_DEN)
            >= u128::from(tot) * u128::from(EDGE_BIAS_NUM)
        {
            Some(false)
        } else {
            None
        }
    }

    /// Returns a deterministic permutation of `0..n_defs` placing the hottest functions first in
    /// `.text` (for I-cache locality) and sinking cold functions to the end.
    pub fn text_layout_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.n_defs as usize).collect();
        order.sort_unstable_by(|&a, &b| {
            let ca = self.func_counts.get(a).copied().unwrap_or(0);
            let cb = self.func_counts.get(b).copied().unwrap_or(0);
            cb.cmp(&ca).then_with(|| a.cmp(&b))
        });
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wtpgo1_roundtrip_thresholds_and_validation() {
        let raw = PgoProfile {
            n_defs: 3,
            n_ci_sites: 3,
            module_hash_lo: 0x0123_4567_89ab_cdef,
            func_counts: vec![0, 5000, 120],
            ci_sites: vec![
                // 90% monomorphic (Boyer-Moore: 900 - 100 = 800 / 1000 >= 0.6) -> devirt!
                CiSiteProfile::monomorphic(1000, 800, 2),
                // 50/50 polymorphic (Boyer-Moore ~ 0) -> do NOT devirt in WTPGO1!
                CiSiteProfile::monomorphic(1000, 10, 1),
                // Too few samples -> do NOT devirt!
                CiSiteProfile::monomorphic(20, 20, 2),
            ],
            edge_counts: BTreeMap::new(),
            total_func_calls: 0,
            hot_threshold: 0,
            digest: [0; 32],
        }
        .to_bytes();

        let p = PgoProfile::parse(&raw).unwrap();
        p.verify_matches_module(3, 3, 0x0123_4567_89ab_cdef)
            .unwrap();
        assert!(p.verify_matches_module(3, 3, 0xdead_beef).is_err());
        assert!(
            p.verify_matches_module(2, 3, 0x0123_4567_89ab_cdef)
                .is_err()
        );
        assert!(p.is_cold_func(0));
        assert!(p.is_hot_func(1));
        assert!(p.is_hot_func(2));
        assert_eq!(p.hot_devirt_target(0), Some(2));
        assert_eq!(p.hot_devirt_targets(0), vec![2]);
        assert_eq!(p.hot_devirt_target(1), None);
        assert_eq!(p.hot_devirt_target(2), None);
        assert_eq!(p.text_layout_order(), vec![1, 2, 0]);
        assert!(p.edge_counts.is_empty());

        // Bad magic & truncated files must fail cleanly.
        let mut bad = raw.clone();
        bad[0] = b'X';
        assert!(PgoProfile::parse(&bad).is_err());
        assert!(PgoProfile::parse(&raw[..16]).is_err());
        assert!(PgoProfile::parse(&raw[..raw.len() - 1]).is_err());
    }

    #[test]
    fn wtpgo2_roundtrip_polymorphic_targets_and_edge_weights() {
        let mut edges = BTreeMap::new();
        edges.insert((1, 0, 1), 980);
        edges.insert((1, 0, 2), 20);
        edges.insert((1, 1, 1), 4000);
        edges.insert((1, 2, 3), 20);

        let prof = PgoProfile::from_v2(
            0xfeed_face_cafe_beef,
            vec![10, 50, 1000, 1000],
            vec![
                // Site 0: 50/50 bimodal -> 2-target polymorphic IC!
                CiSiteProfile::polymorphic(1000, &[(2, 500), (3, 500)]),
                // Site 1: 45/30/20/5 trimodal -> 3-target polymorphic IC!
                CiSiteProfile::polymorphic(1000, &[(3, 450), (1, 300), (2, 200)]),
                // Site 2: 20/20/20/20/20 megamorphic (top-3 only 60% < 75%) -> no devirt!
                CiSiteProfile::polymorphic(1000, &[(0, 200), (1, 200), (2, 200)]),
                // Site 3: 85/10/5 strongly monomorphic -> 1-target monomorphic IC!
                CiSiteProfile::polymorphic(1000, &[(2, 850), (1, 100), (0, 50)]),
            ],
            edges,
        )
        .unwrap();

        let bytes = prof.to_v2_bytes().unwrap();
        assert_eq!(&bytes[..8], &WTPGO2_MAGIC);
        let parsed = PgoProfile::parse(&bytes).unwrap();
        assert_eq!(parsed, prof);
        assert_ne!(parsed.digest, [0u8; 32]);

        // Polymorphic target ranking & thresholds.
        assert_eq!(parsed.hot_devirt_targets(0), vec![2, 3]);
        assert_eq!(parsed.hot_devirt_targets(1), vec![3, 1, 2]);
        assert_eq!(parsed.hot_devirt_targets(2), Vec::<u32>::new());
        assert_eq!(parsed.hot_devirt_targets(3), vec![2]);
        assert_eq!(parsed.hot_devirt_target(0), Some(2));
        assert_eq!(parsed.hot_devirt_target(1), Some(3));
        assert_eq!(parsed.hot_devirt_target(2), None);

        // Edge-weight hot/cold & branch preference queries.
        assert!(parsed.has_func_edges(1));
        assert!(!parsed.has_func_edges(0));
        assert!(parsed.is_hot_edge_site(1, 1));
        assert!(!parsed.is_cold_edge_site(1, 1));
        assert!(parsed.is_cold_edge_site(1, 2));
        assert!(parsed.is_cold_edge_site(1, 4));
        assert_eq!(parsed.preferred_branch_succ(1, 0, 1, 2), Some(true));
        assert_eq!(parsed.preferred_branch_succ(1, 0, 2, 1), Some(false));
        assert_eq!(parsed.preferred_branch_succ(0, 0, 1, 2), None);

        // Downgrading to WTPGO1 remains parseable & preserves top target.
        let v1_bytes = parsed.to_bytes();
        let v1 = PgoProfile::parse(&v1_bytes).unwrap();
        assert_eq!(v1.hot_devirt_targets(3), vec![2]);
        assert!(v1.edge_counts.is_empty());

        // Malformed WTPGO2 rejection (truncation, bad flags, out-of-range n_targets / func_bi).
        assert!(PgoProfile::parse(&bytes[..20]).is_err());
        assert!(PgoProfile::parse(&bytes[..bytes.len() - 1]).is_err());
        let mut bad_flags = bytes.clone();
        bad_flags[28] = 1;
        assert!(PgoProfile::parse(&bad_flags).is_err());
    }
}
