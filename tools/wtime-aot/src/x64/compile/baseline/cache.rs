//! Independent baseline functions cannot inline callees or elide checks
//! based on their effects. After shell and ABI checks, body equality is
//! sufficient. Use the existing verified relocation format and delta writer.
use super::{Asm, Compiler, Plan, Program};
use crate::x64::inc_cache::{
    CachedBytes, CachedFn, CachedSafepoint, CachedSlice, IncCacheData, X64ValIndexData,
};
use crate::x64::module::BodyAdmitSummary;
use std::sync::{Arc, Mutex};

pub(in crate::x64::compile) struct Reuse {
    hashes: Arc<Vec<[u8; 32]>>,
    data: IncCacheData,
}

pub(in crate::x64::compile) fn empty_cache(key: [u8; 32]) -> IncCacheData {
    IncCacheData {
        abi_hash: key,
        global_words: 0,
        hit_inline_cap: false,
        funcs: Vec::new(),
        pools: Default::default(),
        backing: None,
        base_checksum: None,
        delta_dirty: Vec::new(),
    }
}

impl Reuse {
    pub fn new(key: [u8; 32], hashes: Arc<Vec<[u8; 32]>>, prior: Option<IncCacheData>) -> Self {
        Self {
            hashes,
            data: prior.unwrap_or_else(|| empty_cache(key)),
        }
    }
    pub fn hit(&self, i: usize) -> bool {
        self.data
            .funcs
            .get(i)
            .is_some_and(|f| f.raw_body_hash == self.hashes[i] && !f.code.is_empty())
    }
    pub fn index(
        &self,
        shell_hash: [u8; 32],
        summaries: Vec<BodyAdmitSummary>,
        prior: Option<&X64ValIndexData>,
    ) -> X64ValIndexData {
        let mut index = X64ValIndexData {
            shell_hash,
            abi_hash: self.data.abi_hash,
            topo_bottom_up: Vec::new(),
            in_cycle: Vec::new(),
            bodies: Vec::with_capacity(summaries.len()),
            dyn_table_ops: Vec::new(),
            g_reads: Vec::new(),
            g_writes: Vec::new(),
            ci_pairs: Vec::new(),
        };
        for (i, s) in summaries.into_iter().enumerate() {
            if let Some(old) = prior
                && old.bodies[i].raw_body_hash == self.hashes[i]
            {
                index.push_from_prev(old, i);
            } else {
                index.push_from_summary(s, self.hashes[i]);
            }
        }
        index
    }
}

pub(in crate::x64::compile) fn snapshot(
    raw_body_hash: [u8; 32],
    asm: Asm,
) -> Result<CachedFn, String> {
    let jt_entries = asm
        .try_export_jt_entries()
        .ok_or("x64: cannot snapshot jump table")?;
    Ok(record(raw_body_hash, asm, jt_entries))
}

pub(in crate::x64::compile) fn snapshot_ref(key: [u8; 32], asm: &Asm) -> Result<CachedFn, String> {
    let entries = asm
        .try_export_jt_entries()
        .ok_or("x64: cannot snapshot jump table")?;
    let mut copy = Asm::with_capacity(0);
    copy.code = asm.code.clone();
    copy.relocs = asm.relocs.clone();
    copy.local_rodata = asm.local_rodata.clone();
    copy.pre_relax_code_len = asm.pre_relax_code_len;
    copy.safepoints = asm.safepoints.clone();
    Ok(record(key, copy, entries))
}

fn record(raw_body_hash: [u8; 32], asm: Asm, jt_entries: Vec<(u32, u32, u32)>) -> CachedFn {
    CachedFn {
        raw_body_hash,
        was_inlinable: false,
        ctx_local_flags: 0,
        pre_inline_callees: CachedSlice::empty(),
        inlined_callees: CachedSlice::empty(),
        inline_added_insts: 0,
        writes_mem: true,
        grows_mem: true,
        writes_all_globals: true,
        written_globals: CachedSlice::empty(),
        writes_all_tables: true,
        written_tables: 0,
        writes_gc: true,
        allocs_gc: true,
        direct_callees: CachedSlice::empty(),
        own_stack_bytes: 0,
        local_may_trap: true,
        calls_import_or_indirect: true,
        max_helper_bytes: 0,
        direct_def_callees: CachedSlice::empty(),
        tail_callees: CachedSlice::empty(),
        callee_effects_hash: [0; 32],
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        callee_trap_hash: [0; 32],
        pre_relax_code_len: asm.pre_relax_code_len.max(asm.code.len() as u32),
        code: CachedBytes::Owned(asm.code),
        relocs: CachedSlice::Owned(asm.relocs),
        local_rodata: CachedBytes::Owned(asm.local_rodata),
        jt_entries: CachedSlice::Owned(jt_entries),
        safepoints: CachedSlice::Owned(
            asm.safepoints
                .into_iter()
                .map(CachedSafepoint::from_record)
                .collect(),
        ),
        debug_info: asm.debug_info,
        jt_labels: Vec::new(),
        jt_patches: Vec::new(),
    }
}

impl Compiler<'_> {
    pub(in crate::x64::compile) fn rebuild(
        &self,
        workers: usize,
        programs: Vec<Program>,
        cache: Reuse,
    ) -> Result<IncCacheData, String> {
        let mut dirty = Vec::new();
        for i in 0..cache.hashes.len() {
            if cache.hit(i) {
                let f = &cache.data.funcs[i];
                self.budget.charge_code(f.pre_relax_code_len as usize)?;
                self.budget.charge_rodata(f.local_rodata.len())?;
            } else {
                dirty.push(i);
            }
        }
        let plan = Plan {
            programs: programs.into_iter().map(Mutex::new).collect(),
            ..Plan::default()
        };
        let results = self.compile_batch(&plan, &dirty, workers.min(dirty.len()));
        let mut data = cache.data;
        let mut count = 0;
        for (&i, slot) in dirty.iter().zip(results) {
            if let Some(out) = slot.into_inner() {
                let f = snapshot(cache.hashes[i], out?.0)?;
                if data.base_checksum.is_some() {
                    data.funcs[i] = f;
                    data.delta_dirty.push(i);
                } else {
                    data.funcs.push(f);
                }
                count += 1;
            }
        }
        if count != dirty.len() {
            return Err("x64: missing incremental body".into());
        }
        data.delta_dirty.sort_unstable();
        data.delta_dirty.dedup();
        if std::env::var_os("WTIME_AOT_TIMINGS").is_some_and(|v| v == "1") {
            eprintln!(
                "wtime-aot x64 baseline: reused={} compiled={count}",
                data.funcs.len() - count
            );
        }
        Ok(data)
    }
}
