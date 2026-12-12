//! Persist a hot set for exactly one Wasm input and compiler configuration.
//! A nonempty record marks an observed hot function. Store pre-link bytes
//! only, never process addresses. Disk access runs on the promotion worker.
use super::{TierPatch, TieringPlan, baseline};
use crate::x64::{
    asm::Asm,
    inc_cache::{self, IncCacheData},
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(super) struct TierCache {
    dir: PathBuf,
    key: OnceLock<[u8; 32]>,
}

impl TieringPlan {
    /// Enable persistence in a trusted, private directory. Use a fresh
    /// instance for every attachment. Each restore links new addresses.
    pub fn enable_cache(&mut self, dir: &Path) -> Result<(), String> {
        self.cache = Some(TierCache {
            dir: crate::build::ensure_private_dir(dir)?,
            key: OnceLock::new(),
        });
        Ok(())
    }

    /// Whether a worker should try to restore previously hot functions.
    pub fn cache_enabled(&self) -> bool {
        self.cache.is_some()
    }

    /// Load the previous hot set for this exact input, if available.
    /// Call once before the first promotion of a new instance. Missing or
    /// malformed cache entries leave ordinary counter-based tiering active.
    pub fn restore_hot(&self) -> Result<Option<TierPatch<'_>>, String> {
        let Some(data) = self.cache.as_ref().and_then(|c| c.read(self)) else {
            return Ok(None);
        };
        let mut bodies = Vec::new();
        for (i, f) in data.funcs.into_iter().enumerate() {
            if f.code.is_empty() {
                continue;
            }
            self.budget.charge_code(f.pre_relax_code_len as usize)?;
            self.budget.charge_rodata(f.local_rodata.len())?;
            bodies.push((
                i,
                f.into_asm(data.backing.as_deref().map(Vec::as_slice), &data.pools),
            ));
        }
        if bodies.is_empty() {
            return Ok(None);
        }
        if std::env::var_os("WTIME_AOT_TIMINGS").is_some_and(|v| v == "1") {
            eprintln!("wtime-aot x64 tier: restored={}", bodies.len());
        }
        TierPatch::new(&self.targets, self.module.imports.len(), bodies).map(Some)
    }
}

impl TierCache {
    fn key(&self, plan: &TieringPlan) -> [u8; 32] {
        *self.key.get_or_init(|| {
            let mut h = crate::sha256::Sha256::new();
            h.update(b"wtime/x64/tier/v1");
            h.update(&crate::build::generator_fingerprint::GENERATOR_BUILD_SHA256);
            // Hashing an entire game on one core can cost as much time as
            // recompiling a small hot set. Use the promotion worker limit.
            let bytes = &plan.validated.decoded().bytes;
            if let Some(root) = crate::sha256::merkle_digest_with_workers(
                b"wtime/x64/tier/wasm/v1",
                bytes,
                crate::sha256::MERKLE_CHUNK_BYTES,
                super::resolve_jobs(plan.opts.jobs).min(4),
            ) {
                h.update(&[1]);
                h.update(&root);
            } else {
                h.update(&[0]);
                h.update(bytes);
            }
            inc_cache::compute_abi_hash(
                &h.finish(),
                plan.opts.isa,
                plan.opts.opt,
                plan.opts.verify,
                plan.opts.spectre_mitigations,
                plan.slots.len,
                &plan.module,
                &plan.layout,
                &plan.ro,
            )
        })
    }

    fn read(&self, plan: &TieringPlan) -> Option<IncCacheData> {
        let key = self.key(plan);
        let raw = inc_cache::load_inc_cache_raw(&self.dir, &key)?;
        // The digest covers every body, including inlined helpers. Preserve
        // definition ordinals for relocation bounds even for cold entries.
        let hashes = vec![key; plan.slots.len];
        let data = inc_cache::decode_verified_inc_cache(
            std::sync::Arc::new(raw.base),
            raw.delta.as_deref(),
            &key,
            plan.module.imports.len(),
            plan.slots.len,
            0,
            plan.shared_rodata_len,
            plan.targets.helpers.len(),
            &hashes,
        )?;
        data.funcs
            .iter()
            .all(|f| f.raw_body_hash == key)
            .then_some(data)
    }

    pub(super) fn save(&self, plan: &TieringPlan, bodies: &[(usize, Asm)]) {
        let key = self.key(plan);
        let mut data = self
            .read(plan)
            .unwrap_or_else(|| baseline::empty_cache(key));
        if data.funcs.is_empty() {
            let Ok(empty) = baseline::snapshot(key, Asm::new()) else {
                return;
            };
            data.funcs.resize(plan.slots.len, empty);
        }
        for (i, asm) in bodies {
            // Snapshot before relocation. A cache failure must leave the
            // live code intact for the caller's ordinary link path.
            let Ok(f) = baseline::snapshot_ref(key, asm) else {
                return;
            };
            data.funcs[*i] = f;
            data.delta_dirty.push(*i);
        }
        data.delta_dirty.sort_unstable();
        data.delta_dirty.dedup();
        inc_cache::save_inc_cache(&self.dir, &data);
    }
}
