//! Recompile changed definitions and reuse compatible cached machine code.

use super::{RodataConsts, ValidatedBacking, X64CompileError, X64CompileOptions};
use crate::x64::asm::Asm;
use crate::x64::ir::{IrFunc, OptIrScratch, lower_wasm_to_ir_with_budget_and_scratch};
use crate::x64::layout::CtxLayout;
use crate::x64::lower::lower_ir_to_x64_with_outline;
use crate::x64::module::{CompileBudget, X64Module};
use crate::x64::regalloc::{
    AllocConfig, AllocResult, RegallocScratch, allocate_with_config_and_scratch,
};
use crate::x64::{inc_cache, opt, verify_alloc_with_config, verify_ir};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use wtime_types::ErrorKind;

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(super) fn try_compile_defs_incremental(
    validated: &mut ValidatedBacking,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    opts: &X64CompileOptions,
    cross_inlines: &std::collections::BTreeMap<u32, IrFunc>,
    alloc_cfg: AllocConfig,
    n_workers: usize,
    abi_hash: [u8; 32],
    body_hashes: &[[u8; 32]],
    mut prev_cache: inc_cache::IncCacheData,
    prev_topo_cycle: Option<(&[usize], &[bool])>,
    budget: &CompileBudget,
    ns_lower5a: &AtomicU64,
    ns_opt5c: &AtomicU64,
    ns_regalloc: &AtomicU64,
    ns_emit: &AtomicU64,
    d_inline_effects: &mut std::time::Duration,
    d_elide: &mut std::time::Duration,
) -> Result<
    Option<(
        Option<Vec<Asm>>,
        Option<std::sync::Arc<inc_cache::IncCacheData>>,
        usize,
        Option<(Vec<usize>, Vec<bool>)>,
    )>,
    X64CompileError,
> {
    let n_imports = module.imports.len();
    let n_defs = validated.decoded().code.len();
    let n_total = n_imports + n_defs;
    let map_worker_err = |err: String| -> X64CompileError {
        if budget.check_deadline().is_ok()
            && (err.contains("exceeds cap") || err.contains("exceeds frame cap"))
        {
            X64CompileError::AdmissionRejected(err)
        } else {
            X64CompileError::Failed(err)
        }
    };

    let Some(mut changed) = inc_cache::try_vec_with_capacity(n_defs) else {
        return Ok(None);
    };
    changed.resize(n_defs, false);
    let mut changed_indices = Vec::new();
    for bi in 0..n_defs {
        if prev_cache.funcs[bi].raw_body_hash != body_hashes[bi] {
            changed[bi] = true;
            if changed_indices.len() == changed_indices.capacity()
                && changed_indices.try_reserve(1).is_err()
            {
                return Ok(None);
            }
            changed_indices.push(bi);
        }
    }
    if changed_indices.len() > n_defs / 2 {
        return Ok(None);
    }
    if opts.effective_pgo_profile().is_some() && !changed_indices.is_empty() {
        return Ok(None);
    }

    // Helper: ensure any skipped bodies in `indices` are decoded & validated on demand, then
    // lower them into `raw_irs` in parallel with preallocated fallible output slots.
    let lower_subset = |validated: &mut ValidatedBacking,
                        indices: &[usize],
                        raw_irs: &mut [Option<Box<IrFunc>>]|
     -> Result<bool, X64CompileError> {
        if indices.is_empty() {
            return Ok(true);
        }
        for &bi in indices {
            validated
                .ensure_body_validated(bi)
                .map_err(|e| match e.kind {
                    ErrorKind::DisabledFeature | ErrorKind::ResourceLimit => {
                        X64CompileError::AdmissionRejected(format!("x64: {e}"))
                    }
                    _ => X64CompileError::Failed(format!("invalid wasm: {e}")),
                })?;
        }
        let decoded = validated.decoded();
        let Some(mut slots_vec) =
            inc_cache::try_vec_with_capacity::<Option<(usize, IrFunc)>>(indices.len())
        else {
            return Ok(false);
        };
        for _ in 0..indices.len() {
            slots_vec.push(None);
        }
        let out_slots = Mutex::new(slots_vec);
        let next_pos = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        let workers = n_workers.min(indices.len());
        let run_worker = || {
            let mut opt_scratch = OptIrScratch::default();
            let mut loc_ssa = 0u64;
            loop {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                if pos >= indices.len() {
                    break;
                }
                let bi = indices[pos];
                let func_index = n_imports + bi;
                let ts = Instant::now();
                let res = lower_wasm_to_ir_with_budget_and_scratch(
                    decoded,
                    module,
                    func_index,
                    opts.opt,
                    Some(budget),
                    &mut opt_scratch,
                )
                .and_then(|mut ir| {
                    opt::prune_early_block_params(&mut ir, Some(budget))?;
                    if opts.opt
                        && opts.pgo_gen_path.is_none()
                        && opts.effective_pgo_profile().is_none()
                    {
                        let _ = opt::devirtualize_static_single_target_indirect_calls_in_func(
                            &mut ir, module,
                        )?;
                    }
                    if opts.opt && opts.pgo_gen_path.is_none() && !cross_inlines.is_empty() {
                        let _ = opt::inline_cross_module_leaves_in_func(
                            &mut ir,
                            cross_inlines,
                            Some(budget),
                        )?;
                    }
                    Ok(ir)
                });
                loc_ssa = loc_ssa.saturating_add(ts.elapsed().as_nanos() as u64);
                match res {
                    Ok(ir) => {
                        out_slots.lock().unwrap_or_else(|g| g.into_inner())[pos] = Some((bi, ir));
                    }
                    Err(e) => {
                        failed.store(true, Ordering::Release);
                        let mut guard = first_err.lock().unwrap_or_else(|g| g.into_inner());
                        if guard.as_ref().is_none_or(|(prev_bi, _)| bi < *prev_bi) {
                            *guard = Some((bi, e));
                        }
                        break;
                    }
                }
            }
            ns_lower5a.fetch_add(loc_ssa, Ordering::Relaxed);
        };
        std::thread::scope(|s| {
            for _ in 1..workers {
                let _ = std::thread::Builder::new().spawn_scoped(s, run_worker);
            }
            run_worker();
        });
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
            return Err(map_worker_err(err));
        }
        for (bi, ir) in out_slots
            .into_inner()
            .unwrap_or_else(|g| g.into_inner())
            .into_iter()
            .flatten()
        {
            raw_irs[bi] = Some(Box::new(ir));
        }
        Ok(true)
    };

    let Some(mut raw_irs) = inc_cache::try_vec_with_capacity::<Option<Box<IrFunc>>>(n_defs) else {
        return Ok(None);
    };
    raw_irs.resize_with(n_defs, || None);
    if !lower_subset(validated, &changed_indices, &mut raw_irs)? {
        return Ok(None);
    }

    // Recompute exact module pre-inline call graph & SCCs using cached edges for unchanged
    // functions, skipping both `cur_edges` allocation and Tarjan SCC when `!any_callees_changed`
    // and cached `(topo_bottom_up, in_cycle)` is available!
    let ti = Instant::now();
    let (Some(mut pre_callees_changed), Some(mut new_inlinable), Some(mut cur_call_counts)) = (
        inc_cache::try_vec_with_capacity::<Option<Vec<(u32, u32)>>>(n_defs),
        inc_cache::try_vec_with_capacity::<bool>(n_defs),
        inc_cache::try_vec_with_capacity::<u32>(n_defs),
    ) else {
        return Ok(None);
    };
    new_inlinable.resize(n_defs, false);
    cur_call_counts.resize(n_defs, 0u32);

    let mut any_callees_changed = false;
    for bi in 0..n_defs {
        let prev_cs = prev_cache.funcs[bi]
            .pre_inline_callees
            .as_slice(&prev_cache.pools.pre_inline_callees);
        let cur_cs: &[(u32, u32)] = if changed[bi] {
            let ir = raw_irs[bi].as_deref().unwrap();
            new_inlinable[bi] = opt::is_inlinable_ir(ir);
            let Some(cs) = opt::try_collect_pre_inline_callees(ir, n_imports, n_defs) else {
                return Ok(None);
            };
            if cs.as_slice() != prev_cs {
                any_callees_changed = true;
            }
            pre_callees_changed.push(Some(cs));
            pre_callees_changed[bi].as_deref().unwrap()
        } else {
            new_inlinable[bi] = prev_cache.funcs[bi].was_inlinable;
            pre_callees_changed.push(None);
            prev_cs
        };
        for &(c, cnt) in cur_cs {
            cur_call_counts[c as usize] = cur_call_counts[c as usize].saturating_add(cnt);
        }
    }

    let mut rev_callers_opt: Option<Vec<Vec<usize>>> = None;
    fn ensure_rev_callers<'a>(
        slot: &'a mut Option<Vec<Vec<usize>>>,
        prev_funcs: &[inc_cache::CachedFn],
        pre_pool: &[(u32, u32)],
        changed_callees: &[Option<Vec<(u32, u32)>>],
    ) -> Option<&'a [Vec<usize>]> {
        if slot.is_none() {
            let n_defs = prev_funcs.len();
            let mut rev = inc_cache::try_vec_with_capacity::<Vec<usize>>(n_defs)?;
            for _ in 0..n_defs {
                rev.push(Vec::new());
            }
            for bi in 0..n_defs {
                let row: &[(u32, u32)] = changed_callees[bi]
                    .as_deref()
                    .unwrap_or_else(|| prev_funcs[bi].pre_inline_callees.as_slice(pre_pool));
                for &(c, _) in row {
                    let r = &mut rev[c as usize];
                    if r.len() == r.capacity() && r.try_reserve(1).is_err() {
                        return None;
                    }
                    r.push(bi);
                }
            }
            *slot = Some(rev);
        }
        slot.as_deref()
    }

    let (in_cycle, topo_bottom_up) =
        if !any_callees_changed && let Some((prev_topo, prev_cyc)) = prev_topo_cycle {
            let Some(t) = inc_cache::try_copy_slice(prev_topo) else {
                return Ok(None);
            };
            let Some(c) = inc_cache::try_copy_slice(prev_cyc) else {
                return Ok(None);
            };
            (c, t)
        } else {
            let Some(pair) = opt::try_call_graph_sccs_from_pair_lookup(n_defs, |bi| {
                pre_callees_changed[bi].as_deref().unwrap_or_else(|| {
                    prev_cache.funcs[bi]
                        .pre_inline_callees
                        .as_slice(&prev_cache.pools.pre_inline_callees)
                })
            }) else {
                return Ok(None);
            };
            pair
        };

    // Seed initial dirty set from changed bodies, cycle transitions, single-site transitions, and inlined-callee deps.
    let (Some(mut dirty), Some(mut cycle_or_body_changed)) = (
        inc_cache::try_copy_slice(&changed),
        inc_cache::try_vec_with_capacity(n_defs),
    ) else {
        return Ok(None);
    };
    cycle_or_body_changed.resize(n_defs, false);
    if any_callees_changed {
        let Some(mut prev_call_counts) = inc_cache::try_vec_with_capacity::<u32>(n_defs) else {
            return Ok(None);
        };
        prev_call_counts.resize(n_defs, 0u32);
        for bi in 0..n_defs {
            for &(c, cnt) in prev_cache.funcs[bi]
                .pre_inline_callees
                .as_slice(&prev_cache.pools.pre_inline_callees)
            {
                prev_call_counts[c as usize] = prev_call_counts[c as usize].saturating_add(cnt);
            }
        }
        let Some((prev_in_cycle, _)) = opt::try_call_graph_sccs_from_pair_lookup(n_defs, |bi| {
            prev_cache.funcs[bi]
                .pre_inline_callees
                .as_slice(&prev_cache.pools.pre_inline_callees)
        }) else {
            return Ok(None);
        };
        for bi in 0..n_defs {
            let single_flipped = (prev_call_counts[bi] == 1) != (cur_call_counts[bi] == 1);
            if changed[bi] || in_cycle[bi] != prev_in_cycle[bi] || single_flipped {
                cycle_or_body_changed[bi] = true;
            }
        }
    } else {
        // Pre-inline call graph is 100% identical to cached run: zero cycle or call-count transitions.
        for bi in 0..n_defs {
            if changed[bi] {
                cycle_or_body_changed[bi] = true;
            }
        }
    }
    let Some(mut queue) = inc_cache::try_vec_with_capacity(n_defs) else {
        return Ok(None);
    };
    for (bi, is_dirty) in dirty.iter_mut().enumerate() {
        if !*is_dirty {
            let c_fn = &prev_cache.funcs[bi];
            let inline_dep_dirty = c_fn
                .inlined_callees
                .as_slice(&prev_cache.pools.inlined_callees)
                .iter()
                .any(|&c| cycle_or_body_changed[c as usize]);
            let callee_inlinable_changed = c_fn
                .pre_inline_callees
                .as_slice(&prev_cache.pools.pre_inline_callees)
                .iter()
                .any(|&(c, _)| {
                    let cu = c as usize;
                    cycle_or_body_changed[cu]
                        && (prev_cache.funcs[cu].was_inlinable || new_inlinable[cu])
                });
            if inline_dep_dirty || callee_inlinable_changed {
                *is_dirty = true;
            }
        }
        if *is_dirty {
            queue.push(bi);
        }
    }
    // Propagate dirty upward through callers of any dirty potentially-inlinable callee.
    if queue
        .iter()
        .any(|&c| prev_cache.funcs[c].was_inlinable || new_inlinable[c])
    {
        let Some(rev_callers) = ensure_rev_callers(
            &mut rev_callers_opt,
            &prev_cache.funcs,
            &prev_cache.pools.pre_inline_callees,
            &pre_callees_changed,
        ) else {
            return Ok(None);
        };
        while let Some(c) = queue.pop() {
            if prev_cache.funcs[c].was_inlinable || new_inlinable[c] {
                for &caller in &rev_callers[c] {
                    if !dirty[caller] {
                        dirty[caller] = true;
                        queue.push(caller);
                    }
                }
            }
        }
    }

    let mut dirty_count = dirty.iter().filter(|&&d| d).count();
    if dirty_count > n_defs / 2 {
        return Ok(None);
    }

    // Compact pointer-sized sparse overlays for dirty functions only (8 B/slot instead of
    // multi-hundred-byte inline structs, avoiding ~4+ MiB of page-faults on small 1-fn edits!).
    let (
        Some(mut opt_irs),
        Some(mut opt_allocs),
        Some(mut inline_track_dirty),
        Some(mut own_effects_dirty),
        Some(mut ctx_info_dirty),
        Some(mut elide_inputs_dirty),
        Some(mut compiled_dirty),
    ) = (
        inc_cache::try_vec_with_capacity::<Option<Box<IrFunc>>>(n_defs),
        inc_cache::try_vec_with_capacity::<Option<Box<AllocResult>>>(n_defs),
        inc_cache::try_vec_with_capacity::<Option<Box<(Vec<u32>, u32, bool)>>>(n_defs),
        inc_cache::try_vec_with_capacity::<Option<Box<opt::FnOwnEffects>>>(n_defs),
        inc_cache::try_vec_with_capacity::<Option<(u8, Vec<u32>)>>(n_defs),
        inc_cache::try_vec_with_capacity::<Option<Box<opt::FnElideInput>>>(n_defs),
        inc_cache::try_vec_with_capacity::<bool>(n_defs),
    )
    else {
        return Ok(None);
    };
    opt_irs.resize_with(n_defs, || None);
    opt_allocs.resize_with(n_defs, || None);
    inline_track_dirty.resize_with(n_defs, || None);
    own_effects_dirty.resize_with(n_defs, || None);
    ctx_info_dirty.resize_with(n_defs, || None);
    elide_inputs_dirty.resize_with(n_defs, || None);
    compiled_dirty.resize(n_defs, false);

    // Fixed-point loop: compile dirty functions, check if transitive effects or stack/trap elision
    // changed for any clean caller, and promote those callers if so (almost always 1 iteration!).
    let (effects, ctx_switch_flags, elide_out) = loop {
        budget.check_deadline().map_err(X64CompileError::Failed)?;
        if dirty_count > n_defs / 2 {
            return Ok(None);
        }

        // Collect newly dirty functions (not yet inlined/optimized in this loop).
        // Every warm-only preparation buffer uses fallible allocation so low memory returns
        // `Ok(None)` cleanly and retries on the cold path.
        let (Some(mut need_lower), Some(mut cone_q)) = (
            inc_cache::try_vec_with_capacity(n_defs),
            inc_cache::try_vec_with_capacity(n_defs),
        ) else {
            return Ok(None);
        };
        need_lower.resize(n_defs, false);
        for bi in 0..n_defs {
            if dirty[bi] && !compiled_dirty[bi] {
                need_lower[bi] = true;
                cone_q.push(bi);
            }
        }
        // Pull transitive inlinable callees needed as read-only inputs for newly dirty callers.
        let mut any_inlinable_callee = false;
        while let Some(u) = cone_q.pop() {
            let row: &[(u32, u32)] = pre_callees_changed[u].as_deref().unwrap_or_else(|| {
                prev_cache.funcs[u]
                    .pre_inline_callees
                    .as_slice(&prev_cache.pools.pre_inline_callees)
            });
            for &(c_u32, _) in row {
                let c = c_u32 as usize;
                if c != u && !in_cycle[c] && (prev_cache.funcs[c].was_inlinable || new_inlinable[c])
                {
                    any_inlinable_callee = true;
                    if !need_lower[c] {
                        need_lower[c] = true;
                        cone_q.push(c);
                    }
                }
            }
        }

        let Some(mut to_lower) = inc_cache::try_vec_with_capacity(n_defs) else {
            return Ok(None);
        };
        for bi in 0..n_defs {
            if need_lower[bi] && raw_irs[bi].is_none() {
                to_lower.push(bi);
            }
        }
        if !lower_subset(validated, &to_lower, &mut raw_irs)? {
            return Ok(None);
        }

        // Fast path: when no newly-dirty caller invokes any non-cycle inlinable callee, skip
        // allocating a full `n_defs`-slot `work_irs` table and running the inliner altogether!
        let (Some(mut newly_dirty_list), Some(mut newly_inlinable)) = (
            inc_cache::try_vec_with_capacity(n_defs),
            inc_cache::try_vec_with_capacity(n_defs),
        ) else {
            return Ok(None);
        };
        let mut work_q_vec: Vec<(usize, IrFunc)> = Vec::new();
        if !any_inlinable_callee {
            for bi in 0..n_defs {
                if dirty[bi] && !compiled_dirty[bi] {
                    let Some(cloned) = raw_irs[bi].as_deref().and_then(IrFunc::try_clone) else {
                        return Ok(None);
                    };
                    let Some(own_eff) = opt::try_compute_fn_own_effects(&cloned, module, n_total)
                    else {
                        return Ok(None);
                    };
                    if layout.is_store {
                        let Some(ci) = opt::try_extract_ctx_switch_info(&cloned, n_total) else {
                            return Ok(None);
                        };
                        ctx_info_dirty[bi] = Some(ci);
                    }
                    let was_inl = opt::is_inlinable_ir(&cloned);
                    own_effects_dirty[bi] = Some(Box::new(own_eff));
                    inline_track_dirty[bi] = Some(Box::new((Vec::new(), 0, was_inl)));
                    if was_inl && !new_inlinable[bi] {
                        new_inlinable[bi] = true;
                        newly_inlinable.push(bi);
                    }
                    newly_dirty_list.push(bi);
                    if work_q_vec.len() == work_q_vec.capacity()
                        && work_q_vec.try_reserve(1).is_err()
                    {
                        return Ok(None);
                    }
                    work_q_vec.push((bi, cloned));
                }
            }
        } else {
            let Some(mut work_irs) = inc_cache::try_vec_with_capacity::<Option<IrFunc>>(n_defs)
            else {
                return Ok(None);
            };
            for bi in 0..n_defs {
                if need_lower[bi] {
                    let Some(cloned) = raw_irs[bi].as_deref().and_then(IrFunc::try_clone) else {
                        return Ok(None);
                    };
                    work_irs.push(Some(cloned));
                } else {
                    work_irs.push(None);
                }
            }

            // Sum `inline_added_insts` of all functions NOT in `work_irs` so module cap check is exact.
            let mut outside_added = 0usize;
            for bi in 0..n_defs {
                if !need_lower[bi] {
                    let add = if let Some(ref tr) = inline_track_dirty[bi] {
                        tr.1 as usize
                    } else {
                        prev_cache.funcs[bi].inline_added_insts as usize
                    };
                    outside_added = outside_added.saturating_add(add);
                }
            }
            let Some(mut track) = opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
                &mut work_irs,
                &in_cycle,
                &topo_bottom_up,
                &cur_call_counts,
                module,
                outside_added,
                opt::InlineMode::WarmSpeculative,
                n_workers,
                None,
                None,
                None,
                None,
                opts.optimize_for_size,
                Some(budget),
            )
            .map_err(map_worker_err)?
            else {
                return Ok(None);
            };
            if track.hit_module_cap || !track.tracking_complete {
                return Ok(None);
            }

            for bi in 0..n_defs {
                if dirty[bi] && !compiled_dirty[bi] {
                    let ir = work_irs[bi].take().unwrap();
                    let Some(own_eff) = opt::try_compute_fn_own_effects(&ir, module, n_total)
                    else {
                        return Ok(None);
                    };
                    if layout.is_store {
                        let Some(ci) = opt::try_extract_ctx_switch_info(&ir, n_total) else {
                            return Ok(None);
                        };
                        ctx_info_dirty[bi] = Some(ci);
                    }
                    own_effects_dirty[bi] = Some(Box::new(own_eff));
                    inline_track_dirty[bi] = Some(Box::new((
                        std::mem::take(&mut track.inlined_callees[bi]),
                        track.added_insts[bi],
                        track.was_inlinable[bi],
                    )));
                    if track.was_inlinable[bi] && !new_inlinable[bi] {
                        new_inlinable[bi] = true;
                        newly_inlinable.push(bi);
                    }
                    newly_dirty_list.push(bi);
                    if work_q_vec.len() == work_q_vec.capacity()
                        && work_q_vec.try_reserve(1).is_err()
                    {
                        return Ok(None);
                    }
                    work_q_vec.push((bi, ir));
                }
            }
        }
        let mut promoted = false;
        if !newly_inlinable.is_empty() {
            let Some(rev_callers) = ensure_rev_callers(
                &mut rev_callers_opt,
                &prev_cache.funcs,
                &prev_cache.pools.pre_inline_callees,
                &pre_callees_changed,
            ) else {
                return Ok(None);
            };
            let (Some(mut seen_promo), Some(mut promo_q)) = (
                inc_cache::try_vec_with_capacity(n_defs),
                inc_cache::try_vec_with_capacity(n_defs),
            ) else {
                return Ok(None);
            };
            seen_promo.resize(n_defs, false);
            for bi in newly_inlinable {
                seen_promo[bi] = true;
                promo_q.push(bi);
            }
            while let Some(u) = promo_q.pop() {
                for &caller in &rev_callers[u] {
                    if !dirty[caller] {
                        dirty[caller] = true;
                        dirty_count += 1;
                        promoted = true;
                    } else if compiled_dirty[caller] {
                        compiled_dirty[caller] = false;
                        promoted = true;
                    }
                    if !seen_promo[caller]
                        && (prev_cache.funcs[caller].was_inlinable || new_inlinable[caller])
                    {
                        seen_promo[caller] = true;
                        promo_q.push(caller);
                    }
                }
            }
        }

        let own_effects_changed = dirty.iter().enumerate().any(|(bi, &d)| {
            d && own_effects_dirty[bi].as_deref().is_some_and(|e| {
                e.as_ref() != prev_cache.funcs[bi].own_effects_ref(&prev_cache.pools)
            })
        });
        let ctx_info_changed = layout.is_store
            && dirty.iter().enumerate().any(|(bi, &d)| {
                d && ctx_info_dirty[bi].as_ref().is_some_and(|(fl, tcs)| {
                    *fl != prev_cache.funcs[bi].ctx_local_flags
                        || tcs.as_slice()
                            != prev_cache.funcs[bi]
                                .tail_callees
                                .as_slice(&prev_cache.pools.tail_callees)
                })
            });
        let deps_changed = own_effects_changed || ctx_info_changed;
        if !deps_changed && promoted {
            // Clean callers were promoted for inlining; recompute before computing effects.
            continue;
        }
        // Recompute exact transitive effects: when `!deps_changed`, no clean function's effects
        // or Store context-switch flags can change, so compute ONLY on the call-graph cone
        // reachable from `dirty` functions (mathematically identical for all dirty functions!).
        let Some(effects) = (if deps_changed {
            opt::try_compute_module_effects_from_lookup(
                n_defs,
                |bi| {
                    own_effects_dirty[bi].as_deref().map_or_else(
                        || prev_cache.funcs[bi].own_effects_ref(&prev_cache.pools),
                        opt::FnOwnEffects::as_ref,
                    )
                },
                Some(&topo_bottom_up),
                module,
                Some(budget),
            )
            .map_err(map_worker_err)?
        } else {
            let Some(mut dirty_roots) = inc_cache::try_vec_with_capacity(dirty_count) else {
                return Ok(None);
            };
            for (bi, &d) in dirty.iter().enumerate() {
                if d {
                    dirty_roots.push(bi);
                }
            }
            opt::try_compute_module_effects_subset_from_lookup(
                n_defs,
                &dirty_roots,
                |bi| {
                    own_effects_dirty[bi].as_deref().map_or_else(
                        || prev_cache.funcs[bi].own_effects_ref(&prev_cache.pools),
                        opt::FnOwnEffects::as_ref,
                    )
                },
                module,
                Some(budget),
            )
            .map_err(map_worker_err)?
        }) else {
            return Ok(None);
        };
        let ctx_switch_flags: Option<std::sync::Arc<[u8]>> = if layout.is_store {
            let Some(flags) =
                opt::try_compute_context_switching_flags_from_lookup(n_imports, n_defs, |bi| {
                    let (fl, tcs): (u8, &[u32]) = if let Some((f, ref t)) = ctx_info_dirty[bi] {
                        (f, t.as_slice())
                    } else {
                        (
                            prev_cache.funcs[bi].ctx_local_flags,
                            prev_cache.funcs[bi]
                                .tail_callees
                                .as_slice(&prev_cache.pools.tail_callees),
                        )
                    };
                    let dcs: &[u32] = own_effects_dirty[bi].as_deref().map_or_else(
                        || {
                            prev_cache.funcs[bi]
                                .direct_callees
                                .as_slice(&prev_cache.pools.direct_callees)
                        },
                        |e| e.direct_callees.as_slice(),
                    );
                    (fl, tcs, dcs)
                })
            else {
                return Ok(None);
            };
            Some(flags)
        } else {
            None
        };
        if deps_changed {
            for (bi, is_dirty) in dirty.iter_mut().enumerate() {
                if !*is_dirty {
                    let h = inc_cache::hash_callee_effects_with_ctx(
                        prev_cache.funcs[bi]
                            .direct_callees
                            .as_slice(&prev_cache.pools.direct_callees),
                        &effects,
                        ctx_switch_flags.as_deref(),
                    );
                    if h != prev_cache.funcs[bi].callee_effects_hash {
                        *is_dirty = true;
                        dirty_count += 1;
                        promoted = true;
                    }
                }
            }
        }
        if promoted {
            // Re-run loop to include promoted callers BEFORE running Stage 2 opt!
            continue;
        }
        if let Some(ref flags) = ctx_switch_flags {
            for (_, ir) in &mut work_q_vec {
                ir.context_switching_funcs = Some(std::sync::Arc::clone(flags));
            }
        }

        // Run Stage 2 opt + regalloc ONLY on `newly_dirty_list` (parallel when >1),
        // reusing worker-local `Stage2Scratch`.
        if !newly_dirty_list.is_empty() {
            let Some(mut out_slots_vec) = inc_cache::try_vec_with_capacity::<
                Option<(usize, IrFunc, AllocResult)>,
            >(newly_dirty_list.len()) else {
                return Ok(None);
            };
            for _ in 0..newly_dirty_list.len() {
                out_slots_vec.push(None);
            }
            super::super::sort::sort_by_u32_key(&mut work_q_vec, |(_, ir)| {
                ir.val_tys.len().min(u32::MAX as usize) as u32
            });
            let work_q = Mutex::new(work_q_vec);
            let out_slots = Mutex::new(out_slots_vec);
            let next_out = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
            let workers = n_workers.min(newly_dirty_list.len());
            let run_worker = || {
                let mut scratch = opt::Stage2Scratch::default();
                let mut ra_scratch = RegallocScratch::default();
                let mut loc_ssa = 0u64;
                let mut loc_ra = 0u64;
                loop {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    let item = work_q.lock().unwrap_or_else(|g| g.into_inner()).pop();
                    let Some((bi, mut ir)) = item else {
                        break;
                    };
                    let step_res: Result<AllocResult, String> = (|| {
                        let ts = Instant::now();
                        opt::optimize_func_stage2_with_fuel(
                            &mut ir,
                            module,
                            &effects,
                            opts.spectre_mitigations,
                            opts.optimize_for_size,
                            layout.consume_fuel,
                            Some(budget),
                            &mut scratch,
                        )?;
                        loc_ssa = loc_ssa.saturating_add(ts.elapsed().as_nanos() as u64);
                        if opts.opt && opts.isa.has_avx2 {
                            opt::schedule_paired_roots(&mut ir);
                        }
                        if opts.verify {
                            verify_ir(&ir, module)?;
                        }
                        let tr = Instant::now();
                        let alloc_cfg = alloc_cfg.for_function(&ir);
                        let alloc = allocate_with_config_and_scratch(
                            &ir,
                            alloc_cfg,
                            Some(budget),
                            &mut ra_scratch,
                        )?;
                        loc_ra = loc_ra.saturating_add(tr.elapsed().as_nanos() as u64);
                        if opts.verify {
                            verify_alloc_with_config(&ir, &alloc, alloc_cfg)?;
                        }
                        Ok(alloc)
                    })();
                    match step_res {
                        Ok(alloc) => {
                            let idx = next_out.fetch_add(1, Ordering::Relaxed);
                            out_slots.lock().unwrap_or_else(|g| g.into_inner())[idx] =
                                Some((bi, ir, alloc));
                        }
                        Err(e) => {
                            failed.store(true, Ordering::Release);
                            let mut guard = first_err.lock().unwrap_or_else(|g| g.into_inner());
                            if guard.as_ref().is_none_or(|(prev_bi, _)| bi < *prev_bi) {
                                *guard = Some((bi, e));
                            }
                            break;
                        }
                    }
                }
                ns_opt5c.fetch_add(loc_ssa, Ordering::Relaxed);
                ns_regalloc.fetch_add(loc_ra, Ordering::Relaxed);
            };
            std::thread::scope(|s| {
                for _ in 1..workers {
                    let _ = std::thread::Builder::new().spawn_scoped(s, run_worker);
                }
                run_worker();
            });
            if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
                return Err(map_worker_err(err));
            }
            for (bi, ir, alloc) in out_slots
                .into_inner()
                .unwrap_or_else(|g| g.into_inner())
                .into_iter()
                .flatten()
            {
                let Some(elide_in) =
                    opt::try_compute_fn_elide_input(&ir, &alloc, n_imports, n_defs)
                else {
                    return Ok(None);
                };
                elide_inputs_dirty[bi] = Some(Box::new(elide_in));
                opt_irs[bi] = Some(Box::new(ir));
                opt_allocs[bi] = Some(Box::new(alloc));
                compiled_dirty[bi] = true;
            }
        }

        // Recompute exact Step 8a/8b stack & trap elision over ALL functions without cloning clean summaries.
        let te = Instant::now();
        let Some(elide_out) = opt::try_run_stack_and_trap_elision_from_lookup(
            n_defs,
            |bi| {
                elide_inputs_dirty[bi].as_deref().map_or_else(
                    || prev_cache.funcs[bi].elide_input_ref(&prev_cache.pools),
                    opt::FnElideInput::as_ref,
                )
            },
            module,
            Some(budget),
        )
        .map_err(map_worker_err)?
        else {
            return Ok(None);
        };
        *d_elide += te.elapsed();

        let elide_inputs_changed = dirty.iter().enumerate().any(|(bi, &d)| {
            d && elide_inputs_dirty[bi].as_deref().is_some_and(|e| {
                e.as_ref() != prev_cache.funcs[bi].elide_input_ref(&prev_cache.pools)
            })
        });
        let mut promoted_elide = false;
        if elide_inputs_changed {
            for (bi, is_dirty) in dirty.iter_mut().enumerate() {
                if !*is_dirty {
                    let c_fn = &prev_cache.funcs[bi];
                    let trap_h = inc_cache::hash_callee_traps(
                        c_fn.direct_def_callees
                            .as_slice(&prev_cache.pools.elide_callees),
                        n_imports,
                        &elide_out.fn_can_trap,
                    );
                    if c_fn.needs_stack_check != elide_out.needs_stack_check[bi]
                        || c_fn.elided_callee_stack_bytes != elide_out.elided_callee_stack_bytes[bi]
                        || c_fn.callee_trap_hash != trap_h
                    {
                        *is_dirty = true;
                        dirty_count += 1;
                        promoted_elide = true;
                    }
                }
            }
        }
        if promoted_elide {
            continue;
        }
        break (effects, ctx_switch_flags, elide_out);
    };
    *d_inline_effects += ti.elapsed();

    // Reserve `final_asms` BEFORE emitting so allocation failure skips emission cleanly.
    let (Some(mut dirty_indices), Some(mut dirty_asms), Some(mut final_asms)) = (
        inc_cache::try_vec_with_capacity(n_defs),
        inc_cache::try_vec_with_capacity::<Option<Box<Asm>>>(n_defs),
        inc_cache::try_vec_with_capacity(n_defs),
    ) else {
        return Ok(None);
    };
    dirty_asms.resize_with(n_defs, || None);
    for (bi, &is_dirty) in dirty.iter().enumerate() {
        if is_dirty {
            dirty_indices.push(bi);
        }
    }
    for &bi in &dirty_indices {
        let ir = opt_irs[bi].as_deref_mut().unwrap();
        ir.needs_stack_check = elide_out.needs_stack_check[bi];
        ir.elided_callee_stack_bytes = elide_out.elided_callee_stack_bytes[bi];
    }

    // Emit machine code ONLY for `dirty_indices` with preallocated fallible output slots
    // and `spawn_scoped` fallback.
    if !dirty_indices.is_empty() {
        let Some(mut out_slots_vec) =
            inc_cache::try_vec_with_capacity::<Option<(usize, Asm)>>(dirty_indices.len())
        else {
            return Ok(None);
        };
        for _ in 0..dirty_indices.len() {
            out_slots_vec.push(None);
        }
        let out_slots = Mutex::new(out_slots_vec);
        let next_pos = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        let fn_can_trap_ref = if layout.consume_fuel {
            None
        } else {
            Some(elide_out.fn_can_trap.as_slice())
        };
        let workers = n_workers.min(dirty_indices.len());
        let run_worker = || {
            let mut loc_em = 0u64;
            loop {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                if pos >= dirty_indices.len() {
                    break;
                }
                let bi = dirty_indices[pos];
                let te = Instant::now();
                let res = lower_ir_to_x64_with_outline(
                    opt_irs[bi].as_deref().unwrap(),
                    opt_allocs[bi].as_deref().unwrap(),
                    module,
                    layout,
                    ro,
                    opts.isa,
                    fn_can_trap_ref,
                    Some(budget),
                    None,
                    None,
                    false,
                    opts.optimize_for_size,
                );
                loc_em = loc_em.saturating_add(te.elapsed().as_nanos() as u64);
                match res {
                    Ok(asm) => {
                        out_slots.lock().unwrap_or_else(|g| g.into_inner())[pos] = Some((bi, asm));
                    }
                    Err(e) => {
                        failed.store(true, Ordering::Release);
                        let mut guard = first_err.lock().unwrap_or_else(|g| g.into_inner());
                        if guard.as_ref().is_none_or(|(prev_bi, _)| bi < *prev_bi) {
                            *guard = Some((bi, e));
                        }
                        break;
                    }
                }
            }
            ns_emit.fetch_add(loc_em, Ordering::Relaxed);
        };
        std::thread::scope(|s| {
            for _ in 1..workers {
                let _ = std::thread::Builder::new().spawn_scoped(s, run_worker);
            }
            run_worker();
        });
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
            return Err(map_worker_err(err));
        }
        for (bi, asm) in out_slots
            .into_inner()
            .unwrap_or_else(|g| g.into_inner())
            .into_iter()
            .flatten()
        {
            dirty_asms[bi] = Some(Box::new(asm));
        }
    }

    // Assemble zero-copy `Arc<IncCacheData>` directly (moving both clean `CachedFn`s and dirty
    // `Asm`s with ZERO cloning of 7+ MiB of unchanged machine code!).
    // 1. Charge exact pre-relaxation code/rodata bytes for unchanged functions in deterministic order.
    let mut reused = 0usize;
    for (bi, prev_cached) in prev_cache.funcs.iter().enumerate() {
        if !dirty[bi] {
            budget
                .charge_code(prev_cached.pre_relax_code_len as usize)
                .map_err(map_worker_err)?;
            budget
                .charge_rodata(prev_cached.local_rodata.len())
                .map_err(map_worker_err)?;
            reused += 1;
        }
    }
    let prev_backing = prev_cache.backing.take();
    let prev_pools = std::mem::take(&mut prev_cache.pools);
    let prev_base_checksum = prev_cache.base_checksum;
    let mut merged_delta_dirty = std::mem::take(&mut prev_cache.delta_dirty);
    let prev_backing_slice = prev_backing.as_deref().map(Vec::as_slice);
    let Some(mut updated_funcs) = inc_cache::try_vec_with_capacity::<inc_cache::CachedFn>(n_defs)
    else {
        for (bi, prev_cached) in prev_cache.funcs.drain(..).enumerate() {
            if dirty[bi] {
                final_asms.push(*dirty_asms[bi].take().unwrap());
            } else {
                final_asms.push(prev_cached.into_asm(prev_backing_slice, &prev_pools));
            }
        }
        return Ok(Some((Some(final_asms), None, reused, None)));
    };
    let mut save_ok = true;
    for (bi, prev_cached) in prev_cache.funcs.drain(..).enumerate() {
        if dirty[bi] {
            let asm = *dirty_asms[bi].take().unwrap();
            if save_ok {
                let (inlined_callees, inline_added_insts, was_inlinable) =
                    *inline_track_dirty[bi].take().unwrap();
                let (
                    writes_mem,
                    grows_mem,
                    writes_all_globals,
                    written_globals,
                    writes_all_tables,
                    written_tables,
                    writes_gc,
                    allocs_gc,
                    direct_callees,
                ) = if let Some(b) = own_effects_dirty[bi].take() {
                    let mut e = *b;
                    if let Some(ir) = opt_irs[bi].as_deref() {
                        opt::append_post_stage2_direct_callees(ir, &mut e.direct_callees);
                    }
                    (
                        e.writes_mem,
                        e.grows_mem,
                        e.writes_all_globals,
                        inc_cache::CachedSlice::Owned(e.written_globals),
                        e.writes_all_tables,
                        e.written_tables,
                        e.writes_gc,
                        e.allocs_gc,
                        inc_cache::CachedSlice::Owned(e.direct_callees),
                    )
                } else {
                    let dc = if let Some(ir) = opt_irs[bi].as_deref() {
                        let base = prev_cached
                            .direct_callees
                            .as_slice(&prev_pools.direct_callees);
                        let mut merged = base.to_vec();
                        let orig_len = merged.len();
                        opt::append_post_stage2_direct_callees(ir, &mut merged);
                        if merged.len() > orig_len {
                            inc_cache::CachedSlice::Owned(merged)
                        } else {
                            prev_cached.direct_callees
                        }
                    } else {
                        prev_cached.direct_callees
                    };
                    (
                        prev_cached.writes_mem,
                        prev_cached.grows_mem,
                        prev_cached.writes_all_globals,
                        prev_cached.written_globals,
                        prev_cached.writes_all_tables,
                        prev_cached.written_tables,
                        prev_cached.writes_gc,
                        prev_cached.allocs_gc,
                        dc,
                    )
                };
                let (
                    own_stack_bytes,
                    local_may_trap,
                    calls_import_or_indirect,
                    max_helper_bytes,
                    direct_def_callees,
                ) = if let Some(b) = elide_inputs_dirty[bi].take() {
                    let e = *b;
                    (
                        e.own_stack_bytes,
                        e.local_may_trap,
                        e.calls_import_or_indirect,
                        e.max_helper_bytes,
                        inc_cache::CachedSlice::Owned(e.direct_def_callees),
                    )
                } else {
                    (
                        prev_cached.own_stack_bytes,
                        prev_cached.local_may_trap,
                        prev_cached.calls_import_or_indirect,
                        prev_cached.max_helper_bytes,
                        prev_cached.direct_def_callees,
                    )
                };
                let (ctx_local_flags, tail_callees) =
                    if let Some((fl, tcs)) = ctx_info_dirty[bi].take() {
                        (fl, inc_cache::CachedSlice::Owned(tcs))
                    } else {
                        (prev_cached.ctx_local_flags, prev_cached.tail_callees)
                    };
                let pre_inline = pre_callees_changed[bi].take().map_or(
                    prev_cached.pre_inline_callees,
                    inc_cache::CachedSlice::Owned,
                );
                let Some(jt_entries) = asm.try_export_jt_entries() else {
                    save_ok = false;
                    // Recover already-moved clean/dirty entries into `final_asms`!
                    for prev_u in updated_funcs.drain(..) {
                        final_asms.push(prev_u.into_asm(prev_backing_slice, &prev_pools));
                    }
                    final_asms.push(asm);
                    continue;
                };
                let callee_effects_hash = inc_cache::hash_callee_effects_with_ctx(
                    direct_callees.as_slice(&prev_pools.direct_callees),
                    &effects,
                    ctx_switch_flags.as_deref(),
                );
                let callee_trap_hash = inc_cache::hash_callee_traps(
                    direct_def_callees.as_slice(&prev_pools.elide_callees),
                    n_imports,
                    &elide_out.fn_can_trap,
                );
                let pre_relax_code_len = asm.pre_relax_code_len.max(asm.code.len() as u32);
                let cached_safepoints = if asm.safepoints.is_empty() {
                    inc_cache::CachedSlice::empty()
                } else {
                    inc_cache::CachedSlice::Owned(
                        asm.safepoints
                            .into_iter()
                            .map(inc_cache::CachedSafepoint::from_record)
                            .collect(),
                    )
                };
                updated_funcs.push(inc_cache::CachedFn {
                    raw_body_hash: body_hashes[bi],
                    was_inlinable,
                    ctx_local_flags,
                    pre_inline_callees: pre_inline,
                    inlined_callees: inc_cache::CachedSlice::Owned(inlined_callees),
                    inline_added_insts,
                    writes_mem,
                    grows_mem,
                    writes_all_globals,
                    written_globals,
                    writes_all_tables,
                    written_tables,
                    writes_gc,
                    allocs_gc,
                    direct_callees,
                    own_stack_bytes,
                    local_may_trap,
                    calls_import_or_indirect,
                    max_helper_bytes,
                    direct_def_callees,
                    tail_callees,
                    callee_effects_hash,
                    needs_stack_check: elide_out.needs_stack_check[bi],
                    elided_callee_stack_bytes: elide_out.elided_callee_stack_bytes[bi],
                    callee_trap_hash,
                    pre_relax_code_len,
                    code: inc_cache::CachedBytes::Owned(asm.code),
                    relocs: inc_cache::CachedSlice::Owned(asm.relocs),
                    local_rodata: inc_cache::CachedBytes::Owned(asm.local_rodata),
                    jt_entries: inc_cache::CachedSlice::Owned(jt_entries),
                    safepoints: cached_safepoints,
                    debug_info: asm.debug_info,
                    jt_labels: Vec::new(),
                    jt_patches: Vec::new(),
                });
            } else {
                final_asms.push(asm);
            }
        } else if save_ok {
            updated_funcs.push(prev_cached);
        } else {
            final_asms.push(prev_cached.into_asm(prev_backing_slice, &prev_pools));
        }
    }

    if save_ok {
        if prev_base_checksum.is_some() {
            if merged_delta_dirty.try_reserve(dirty_indices.len()).is_ok() {
                merged_delta_dirty.extend_from_slice(&dirty_indices);
                super::super::sort::sort_by_u32_key(&mut merged_delta_dirty, |&i| i as u32);
                merged_delta_dirty.dedup();
            } else {
                merged_delta_dirty.clear();
            }
        } else {
            merged_delta_dirty.clear();
        }
        let updated = std::sync::Arc::new(inc_cache::IncCacheData {
            abi_hash,
            global_words: module.globals.len().div_ceil(64),
            hit_inline_cap: false,
            funcs: updated_funcs,
            pools: prev_pools,
            backing: prev_backing,
            base_checksum: if prev_base_checksum.is_some() && !merged_delta_dirty.is_empty() {
                prev_base_checksum
            } else {
                None
            },
            delta_dirty: merged_delta_dirty,
        });
        Ok(Some((
            None,
            Some(updated),
            reused,
            Some((topo_bottom_up, in_cycle)),
        )))
    } else {
        Ok(Some((Some(final_asms), None, reused, None)))
    }
}
