//! Coordinate validation, parallel function compilation, cache publication, and linking.

use super::incremental::try_compile_defs_incremental;
use super::prepare::{PreparedModule, prepare_module};
use super::{
    PendingIncCacheSave, StartupBuild, ValidatedBacking, X64CompileError, X64CompileOptions,
    hash_raw_spans_parallel, parallel_try_map, resolve_jobs, val_body_entry_from_summary,
};
use crate::x64::asm::Asm;
use crate::x64::ir::{IrFunc, OptIrScratch, lower_wasm_to_ir_with_budget_and_scratch};
use crate::x64::layout::StoreContextRestore;
use crate::x64::lower::lower_ir_to_x64_with_outline;
use crate::x64::module::{CompileBudget, x64_validate_features, x64_validate_limits};
use crate::x64::regalloc::{
    AllocConfig, AllocResult, RegallocScratch, allocate_with_config_and_scratch,
};
use crate::x64::{
    NativeOutlinePlan, inc_cache, module, opt, runtime, verify_alloc_with_config, verify_ir,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use wtime_types::ErrorKind;

pub(super) fn compile_wasm_to_x64_so_inner(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<StartupBuild<'_>>,
) -> Result<(Vec<u8>, Option<PendingIncCacheSave>), X64CompileError> {
    let capture_blocks = startup.is_some();
    let optimize_for_size = opts.opt && opts.optimize_for_size;
    let cache_key_salt = opts.cache_key_salt.map(|salt| {
        if optimize_for_size {
            inc_cache::size_cache_salt(salt)
        } else {
            salt
        }
    });
    let plan = startup.as_ref().and_then(|(plan, _)| *plan);
    let t_total = Instant::now();
    let budget = CompileBudget::new(opts.deadline);
    let check_dl = || budget.check_deadline().map_err(X64CompileError::Failed);
    check_dl()?;
    if opts.guard_pages && opts.spectre_mitigations {
        return Err(X64CompileError::Failed(
            "x64: --guard-pages cannot be combined with --spectre-mitigations".into(),
        ));
    }

    let default_hooks = matches!(opts.hooks.cpuid, runtime::CpuidSource::Real)
        && matches!(opts.hooks.rdssp, runtime::RdsspSource::Real)
        && matches!(opts.hooks.syscall_fault, runtime::SyscallFault::None);
    let inc_enabled = opts.inc_cache_dir.is_some()
        && opts.cache_key_salt.is_some()
        && opts.opt
        && default_hooks
        && opts.pgo_gen_path.is_none()
        && opts.pgo_use.is_none();

    // 1. Validate Wasm under Stage 1's strict feature profile and resource limits.
    //    Unlock up to 16 parallel decode/validate workers for large modules (>= 256 KiB).
    //    When a Merkle-verified companion `.vidx` cache matches the module shell (`shell_hash`)
    //    and <= 50% of bodies changed, skip decoding/validating unchanged bodies and overlap
    //    loading the `x64-inc` `.bin` file with shell validation + admission!
    let t0 = Instant::now();
    let mut vlimits = x64_validate_limits();
    vlimits.compile_threads = if wasm.len() >= 256 * 1024 {
        resolve_jobs(opts.jobs).min(8)
    } else {
        1
    };
    let mut shell_hash_opt: Option<[u8; 32]> = None;
    let mut body_spans_opt: Option<Vec<(usize, usize)>> = None;
    let mut pre_body_hashes: Option<std::sync::Arc<Vec<[u8; 32]>>> = None;
    let mut pre_vidx: Option<inc_cache::ValIndexData> = None;
    type PreRawWait = std::sync::Arc<(
        Mutex<Option<Option<inc_cache::RawIncCache>>>,
        std::sync::Condvar,
    )>;
    let mut pre_raw_state: Option<([u8; 32], PreRawWait)> = None;
    let mut pre_admit_skip: Vec<bool> = Vec::new();

    if inc_enabled
        && let (Some(cache_dir), Some(salt)) = (opts.inc_cache_dir.as_deref(), cache_key_salt)
        && let Some((sh, spans)) = inc_cache::scan_wasm_shell_and_body_spans(
            wasm,
            &salt,
            opts.isa,
            opts.opt,
            opts.optimize_for_size,
            opts.spectre_mitigations,
            opts.verify,
            opts.target,
        )
    {
        shell_hash_opt = Some(sh);
        let n_defs_hint = spans.len();
        if n_defs_hint > 0 && inc_cache::has_val_index(cache_dir, &sh) {
            let n_hash_workers = resolve_jobs(opts.jobs).min(n_defs_hint);
            let deadline_opt = opts.deadline;
            // Overlap `.vidx` load + immediate background `x64-inc` `.bin` preload with parallel
            // body hashing so the 9+ MiB `.bin` read+Merkle verify starts at t~0.5ms instead of
            // waiting for `hash_raw_spans_parallel` to finish!
            let ((vidx_opt, early_raw), hashes_opt) = std::thread::scope(|s| {
                let dir_ref = cache_dir;
                let h_vidx = std::thread::Builder::new()
                    .spawn_scoped(s, move || {
                        let vidx = inc_cache::load_val_index(dir_ref, &sh, n_defs_hint);
                        let mut early: Option<([u8; 32], PreRawWait)> = None;
                        if let Some(ref v) = vidx {
                            let raw_wait = deadline_opt.map(|dl| {
                                dl.saturating_duration_since(Instant::now())
                                    .saturating_sub(std::time::Duration::from_millis(250))
                                    .min(std::time::Duration::from_millis(250))
                            });
                            if raw_wait.is_none_or(|w| !w.is_zero()) {
                                let st = std::sync::Arc::new((
                                    Mutex::new(None::<Option<inc_cache::RawIncCache>>),
                                    std::sync::Condvar::new(),
                                ));
                                let st_bg = std::sync::Arc::clone(&st);
                                let dir_buf = dir_ref.to_path_buf();
                                let abi_hint = v.abi_hash;
                                if std::thread::Builder::new()
                                    .spawn(move || {
                                        let raw =
                                            inc_cache::load_inc_cache_raw(&dir_buf, &abi_hint);
                                        let (lk, cv) = &*st_bg;
                                        *lk.lock().unwrap_or_else(|g| g.into_inner()) = Some(raw);
                                        cv.notify_all();
                                    })
                                    .is_ok()
                                {
                                    early = Some((abi_hint, st));
                                }
                            }
                        }
                        (vidx, early)
                    })
                    .ok();
                let hashes = hash_raw_spans_parallel(wasm, &spans, n_hash_workers);
                let vidx_pair = h_vidx.and_then(|h| h.join().ok()).unwrap_or_else(|| {
                    (inc_cache::load_val_index(cache_dir, &sh, n_defs_hint), None)
                });
                (vidx_pair, hashes)
            });
            if let Some(hashes) = hashes_opt {
                if let Some(vidx) = vidx_opt {
                    let changed_cnt = hashes
                        .iter()
                        .zip(&vidx.bodies)
                        .filter(|(bh, vb)| *bh != &vb.raw_body_hash)
                        .count();
                    if changed_cnt <= n_defs_hint / 2 {
                        pre_raw_state = early_raw;
                        pre_vidx = Some(vidx);
                    }
                }
                pre_body_hashes = Some(std::sync::Arc::new(hashes));
            }
        } else if n_defs_hint > 0 {
            // Cold cache (no `.vidx`): defer body hashing so it never blocks validation!
            body_spans_opt = Some(spans);
        }
    }

    let map_val_err = |e: wtime_types::Error| match e.kind {
        ErrorKind::DisabledFeature | ErrorKind::ResourceLimit => {
            X64CompileError::AdmissionRejected(format!("x64: {e}"))
        }
        _ => X64CompileError::Failed(format!("invalid wasm: {e}")),
    };

    let mut validated: ValidatedBacking =
        if let (Some(vidx), Some(bhs)) = (pre_vidx.as_ref(), pre_body_hashes.as_ref()) {
            let bhs_slice = bhs.as_slice();
            let bodies_ref = &vidx.bodies;
            let inc_mod = wtime_validate::validate_incremental(
                wasm,
                &x64_validate_features(),
                &vlimits,
                |idx, _slice| {
                    let vb = bodies_ref.get(idx)?;
                    if bhs_slice.get(idx)? == &vb.raw_body_hash {
                        Some(wtime_validate::CachedBodyMetrics {
                            total_locals: vb.total_locals,
                            insn_count: vb.insn_count as usize,
                            imm_elems: vb.imm_elems as usize,
                            saw_data_count_op: vb.saw_data_count_op,
                        })
                    } else {
                        None
                    }
                },
            )
            .map_err(map_val_err)?;
            pre_admit_skip = (0..bodies_ref.len())
                .map(|idx| !inc_mod.is_body_validated(idx))
                .collect();
            ValidatedBacking::Incremental(inc_mod)
        } else {
            ValidatedBacking::Full(
                wtime_validate::validate(wasm, &x64_validate_features(), &vlimits)
                    .map_err(map_val_err)?,
            )
        };
    let d_validate = t0.elapsed();
    check_dl()?;

    // 2. Enforce admission contract & build lean X64Module metadata.
    let t0 = Instant::now();
    let pre_vidx_admit = pre_vidx
        .as_ref()
        .filter(|v| pre_admit_skip.len() == v.bodies.len())
        .map(|v| (v.bodies.as_slice(), pre_admit_skip.as_slice()));
    let (mut module, mut admit_summaries) = module::admit_x64_module_for_target_with_summaries(
        validated.decoded(),
        opts.target,
        Some(&budget),
        pre_vidx_admit,
        inc_enabled,
    )
    .map_err(|e| {
        if budget.check_deadline().is_err() {
            X64CompileError::Failed(e)
        } else {
            X64CompileError::AdmissionRejected(e)
        }
    })?;
    let d_admit = t0.elapsed();
    check_dl()?;

    let PreparedModule {
        layout,
        ro,
        first_outline_helper,
        pgo_n_ci_sites,
        image,
    } = prepare_module(
        wasm,
        validated.decoded(),
        &module,
        opts,
        defined_order,
        outline,
        plan,
        &budget,
        optimize_for_size,
    )?;
    let n_defs = image.data_order.len();
    let n_imports = module.imports.len();

    // 5. Compile all defined functions through the Stage 2 multi-phase pipeline (parallel IR lower ->
    //    module-wide inlining + effect analysis -> parallel Stage 2 IR opt + regalloc ->
    //    coupled Step 8a/8b stack & trap-check elision -> parallel x64 codegen) into an indexed
    //    `Vec<Option<Asm>>` for 100% deterministic `.text`/`.rodata` layout.
    let n_workers = resolve_jobs(opts.jobs).min(n_defs.max(1));
    let ns_lower5a = AtomicU64::new(0);
    let ns_opt5c = AtomicU64::new(0);
    let ns_regalloc = AtomicU64::new(0);
    let ns_emit = AtomicU64::new(0);
    let mut d_inline_effects = std::time::Duration::ZERO;
    let mut d_elide = std::time::Duration::ZERO;

    let mut compiled: Vec<Option<Asm>> = Vec::new();
    let mut new_inc_cache: Option<std::sync::Arc<inc_cache::IncCacheData>> = None;
    let mut new_val_index: Option<inc_cache::ValIndexData> = None;
    type DeferredValIndex = (
        [u8; 32],
        [u8; 32],
        Vec<usize>,
        Vec<bool>,
        Vec<module::BodyAdmitSummary>,
        std::sync::Arc<Vec<[u8; 32]>>,
    );
    type DeferredExtraDrop = (Vec<Vec<(u32, u32)>>, Option<opt::ModuleEffects>);
    let mut deferred_val_index: Option<DeferredValIndex> = None;
    let mut inc_reused_count: usize = 0;
    let mut deferred_cold_drop: Option<(Vec<IrFunc>, Vec<AllocResult>)> = None;
    let mut deferred_extra_drop: Option<DeferredExtraDrop> = None;

    let map_worker_err = |err: String| -> X64CompileError {
        if budget.check_deadline().is_ok()
            && (err.contains("exceeds cap") || err.contains("exceeds frame cap"))
        {
            X64CompileError::AdmissionRejected(err)
        } else {
            X64CompileError::Failed(err)
        }
    };

    let alloc_cfg = AllocConfig {
        coalesce_joins: opts.opt
            && layout.is_store
            && layout.store_context_restore == StoreContextRestore::Shared,
        allow_r12: layout.pinned_global.is_none(),
        allow_r13: layout.fixed_mem_bytes.is_some() && layout.pinned_global_2.is_none(),
        allow_r14: opts.opt && module.memory.is_none(),
        has_bmi2: opts.isa.has_bmi2,
        allow_xmm16_31: opts.isa.has_avx512,
        is_store: layout.is_store,
        n_imports,
        host_ro_mem_mask: if opts.opt && !layout.is_store {
            layout
                .extra_mem_host_ro
                .iter()
                .enumerate()
                .fold(0, |mask, (idx, &is_ro)| mask | (u64::from(is_ro) << idx))
        } else {
            0
        },
    };

    type IncCtx = (
        [u8; 32],
        Option<std::sync::Arc<Vec<[u8; 32]>>>,
        Option<inc_cache::IncCacheData>,
    );
    let mut inc_ctx: Option<IncCtx> = if let (Some(cache_dir), Some(salt)) =
        (opts.inc_cache_dir.as_deref(), cache_key_salt)
        && opts.opt
        && default_hooks
        && opts.pgo_gen_path.is_none()
        && opts.pgo_use.is_none()
        && !module.uses_gc
        && n_defs > 0
    {
        let abi_hash = inc_cache::compute_abi_hash(
            &salt,
            opts.isa,
            opts.opt,
            opts.verify,
            opts.spectre_mitigations,
            n_defs,
            &module,
            &layout,
            &ro,
        );
        let global_words = module.globals.len().div_ceil(64);
        let shared_rodata_len = image.rodata.len();
        let raw_wait = opts.deadline.map(|dl| {
            dl.saturating_duration_since(Instant::now())
                .saturating_sub(std::time::Duration::from_millis(250))
                .min(std::time::Duration::from_millis(250))
        });
        let can_read_cache = raw_wait.is_none_or(|w| !w.is_zero());

        // Reuse pre-computed `body_hashes` and pre-spawned `load_inc_cache_raw` when available!
        // On a cold cache miss where neither `.vidx` nor `.bin` exists on disk, defer body hashing
        // to overlap with Phase 5b instead of blocking Phase 5a!
        if let Some(bhs) = pre_body_hashes.take() {
            let raw = if let Some((hint_abi, st)) = pre_raw_state.take()
                && hint_abi == abi_hash
            {
                let (lk, cv) = &*st;
                let guard = lk.lock().unwrap_or_else(|g| g.into_inner());
                match raw_wait {
                    None => {
                        let mut g = cv
                            .wait_while(guard, |opt| opt.is_none())
                            .unwrap_or_else(|e| e.into_inner());
                        g.take().flatten()
                    }
                    Some(wait) => {
                        let (mut g, _) = cv
                            .wait_timeout_while(guard, wait, |opt| opt.is_none())
                            .unwrap_or_else(|e| e.into_inner());
                        g.take().flatten()
                    }
                }
            } else if can_read_cache {
                inc_cache::load_inc_cache_raw(cache_dir, &abi_hash)
            } else {
                None
            };
            let loaded = raw.and_then(|raw_inc| {
                inc_cache::decode_verified_inc_cache(
                    std::sync::Arc::new(raw_inc.base),
                    raw_inc.delta.as_deref(),
                    &abi_hash,
                    n_imports,
                    n_defs,
                    global_words,
                    shared_rodata_len,
                    &bhs,
                )
            });
            Some((abi_hash, Some(bhs), loaded))
        } else if !can_read_cache || !inc_cache::has_inc_cache(cache_dir, &abi_hash) {
            Some((abi_hash, None, None))
        } else if let Some(mut body_hashes) = inc_cache::try_vec_with_capacity(n_defs) {
            body_hashes.resize(n_defs, [0u8; 32]);
            let raw_state = std::sync::Arc::new((
                Mutex::new(None::<Option<inc_cache::RawIncCache>>),
                std::sync::Condvar::new(),
            ));
            let spawned_raw = {
                let dir_buf = cache_dir.to_path_buf();
                let st_bg = std::sync::Arc::clone(&raw_state);
                std::thread::Builder::new()
                    .spawn(move || {
                        let raw = inc_cache::load_inc_cache_raw(&dir_buf, &abi_hash);
                        let (lk, cv) = &*st_bg;
                        *lk.lock().unwrap_or_else(|g| g.into_inner()) = Some(raw);
                        cv.notify_all();
                    })
                    .is_ok()
            };

            let dec_ref = validated.decoded();
            let hash_slice = |start_bi: usize, dst: &mut [[u8; 32]]| {
                for (j, slot) in dst.iter_mut().enumerate() {
                    let sp = dec_ref.code[start_bi + j].span;
                    *slot = crate::sha256::digest(&dec_ref.bytes[sp.start..sp.end]);
                }
            };
            let workers = n_workers.min(16).min(n_defs);
            let per_worker = n_defs.div_ceil(workers);
            let mut unspawned: [Option<(usize, usize)>; 16] = [None; 16];
            let mut n_unspawned = 0usize;
            std::thread::scope(|hs| {
                let mut rem = body_hashes.as_mut_slice();
                let mut bi = 0usize;
                while !rem.is_empty() {
                    let take = per_worker.min(rem.len());
                    let (slice, rest) = rem.split_at_mut(take);
                    let start_bi = bi;
                    rem = rest;
                    bi += take;
                    if rem.is_empty() {
                        hash_slice(start_bi, slice);
                    } else if std::thread::Builder::new()
                        .spawn_scoped(hs, move || hash_slice(start_bi, slice))
                        .is_err()
                    {
                        unspawned[n_unspawned] = Some((start_bi, take));
                        n_unspawned += 1;
                    }
                }
            });
            for &(start_bi, take) in unspawned[..n_unspawned].iter().flatten() {
                hash_slice(start_bi, &mut body_hashes[start_bi..start_bi + take]);
            }
            let raw = if spawned_raw {
                let (lk, cv) = &*raw_state;
                let guard = lk.lock().unwrap_or_else(|g| g.into_inner());
                match raw_wait {
                    None => {
                        let mut g = cv
                            .wait_while(guard, |opt| opt.is_none())
                            .unwrap_or_else(|e| e.into_inner());
                        g.take().flatten()
                    }
                    Some(wait) => {
                        let (mut g, _) = cv
                            .wait_timeout_while(guard, wait, |opt| opt.is_none())
                            .unwrap_or_else(|e| e.into_inner());
                        g.take().flatten()
                    }
                }
            } else if raw_wait.is_none() {
                inc_cache::load_inc_cache_raw(cache_dir, &abi_hash)
            } else {
                None
            };
            let body_hashes = std::sync::Arc::new(body_hashes);
            let loaded = raw.and_then(|raw_inc| {
                inc_cache::decode_verified_inc_cache(
                    std::sync::Arc::new(raw_inc.base),
                    raw_inc.delta.as_deref(),
                    &abi_hash,
                    n_imports,
                    n_defs,
                    global_words,
                    shared_rodata_len,
                    &body_hashes,
                )
            });
            Some((abi_hash, Some(body_hashes), loaded))
        } else {
            None
        }
    } else {
        None
    };
    check_dl()?;

    let mut used_incremental = false;
    if let Some((abi_hash, Some(ref body_hashes), ref mut prev_opt)) = inc_ctx
        && let Some(prev_cache) = prev_opt.take()
    {
        // Run speculative incremental compilation on a forked `CompileBudget` inheriting
        // the current shared code and rodata charges so warm emission enforces the exact
        // combined pre-relaxation caps while any fallback (`Ok(None)`) discards warm-only
        // charges cleanly before cold retry.
        let warm_budget = budget.fork_snapshot();
        let prev_topo_cycle = pre_vidx.as_ref().and_then(|v| {
            (v.topo_bottom_up.len() == n_defs && v.in_cycle.len() == n_defs)
                .then_some((v.topo_bottom_up.as_slice(), v.in_cycle.as_slice()))
        });
        if let Some((inc_asms, updated_cache, reused, topo_cycle_opt)) =
            try_compile_defs_incremental(
                &mut validated,
                &module,
                &layout,
                &ro,
                opts,
                alloc_cfg,
                n_workers,
                abi_hash,
                body_hashes.as_slice(),
                prev_cache,
                prev_topo_cycle,
                &warm_budget,
                &ns_lower5a,
                &ns_opt5c,
                &ns_regalloc,
                &ns_emit,
                &mut d_inline_effects,
                &mut d_elide,
            )?
        {
            if let Some(asms) = inc_asms {
                compiled = asms.into_iter().map(Some).collect();
            }
            if let (Some(sh), Some((topo_bu, in_cyc))) = (shell_hash_opt, topo_cycle_opt)
                && admit_summaries.len() == n_defs
            {
                let mut v_bodies = Vec::with_capacity(n_defs);
                let mut prev_bodies = pre_vidx.take().map(|v| v.bodies);
                for (bi, admit) in admit_summaries.drain(..).enumerate() {
                    if let Some(ref mut pbs) = prev_bodies
                        && pbs[bi].raw_body_hash == body_hashes[bi]
                    {
                        v_bodies.push(std::mem::replace(
                            &mut pbs[bi],
                            inc_cache::ValBodyEntry {
                                raw_body_hash: [0u8; 32],
                                total_locals: 0,
                                insn_count: 0,
                                imm_elems: 0,
                                saw_data_count_op: false,
                                uses_exceptions: false,
                                uses_bulk_data: false,
                                uses_bulk_elem: false,
                                uses_gc: false,
                                uses_threads: false,
                                written_extra_mems: 0,
                                dyn_table_ops: Vec::new(),
                                sig_arity: 0,
                                br_table_entries: 0,
                                g_reads: Vec::new(),
                                g_writes: Vec::new(),
                                ci_pairs: Vec::new(),
                            },
                        ));
                    } else {
                        v_bodies.push(val_body_entry_from_summary(admit, body_hashes[bi]));
                    }
                }
                new_val_index = Some(inc_cache::ValIndexData {
                    shell_hash: sh,
                    abi_hash,
                    topo_bottom_up: topo_bu,
                    in_cycle: in_cyc,
                    bodies: v_bodies,
                });
            }
            new_inc_cache = updated_cache;
            inc_reused_count = reused;
            used_incremental = true;
        }
    }

    if n_defs > 0 && !used_incremental {
        compiled.resize_with(n_defs, || None);
        // If incremental validation skipped bodies and the warm path fell back, perform full
        // validation + admission cleanly before cold compilation so every body is decoded.
        if validated.is_incremental() {
            validated = ValidatedBacking::Full(
                wtime_validate::validate(wasm, &x64_validate_features(), &vlimits)
                    .map_err(map_val_err)?,
            );
            let (m_full, sums_full) = module::admit_x64_module_for_target_with_summaries(
                validated.decoded(),
                opts.target,
                Some(&budget),
                None,
                inc_enabled,
            )
            .map_err(|e| {
                if budget.check_deadline().is_err() {
                    X64CompileError::Failed(e)
                } else {
                    X64CompileError::AdmissionRejected(e)
                }
            })?;
            module = m_full;
            admit_summaries = sums_full;
        }
        let decoded = validated.decoded();
        // Phase 5a (parallel, LPT-ordered biggest bodies first): Wasm -> initial SSA IR,
        // fused with scratch-reused early block-param pruning AND L1-hot pre-inline summary collection.
        let mut order_5a: Vec<usize> = (0..n_defs).collect();
        order_5a.sort_unstable_by(|&a, &b| {
            decoded.code[b]
                .instructions
                .len()
                .cmp(&decoded.code[a].instructions.len())
                .then_with(|| a.cmp(&b))
        });
        let next_pos = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        type Phase5aItem = (usize, IrFunc, Option<(usize, bool, Vec<(u32, u32)>)>);
        let worker_irs: Mutex<Vec<Vec<Phase5aItem>>> = Mutex::new(Vec::with_capacity(n_workers));
        let run_5a = || {
            let mut local_out: Vec<Phase5aItem> = Vec::new();
            let mut opt_scratch = OptIrScratch::default();
            let mut cfg_dom = opt::CfgDom::default();
            let mut cfg_sc = opt::CfgScratch::default();
            let mut prune_sc = opt::PruneScratch::default();
            let mut loc_ssa = 0u64;
            loop {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                if pos >= n_defs {
                    break;
                }
                let bi = order_5a[pos];
                let func_index = n_imports + bi;
                let ts = Instant::now();
                let res = lower_wasm_to_ir_with_budget_and_scratch(
                    decoded,
                    &module,
                    func_index,
                    opts.opt,
                    Some(&budget),
                    &mut opt_scratch,
                )
                .and_then(|mut ir| {
                    if opts.opt {
                        opt::prune_early_block_params_with_scratch(
                            &mut ir,
                            Some(&budget),
                            &mut cfg_dom,
                            &mut cfg_sc,
                            &mut prune_sc,
                        )?;
                    }
                    let pre = if opts.opt {
                        opt::try_collect_pre_inline_summary(&ir, n_imports, n_defs)
                    } else {
                        None
                    };
                    Ok((ir, pre))
                });
                loc_ssa = loc_ssa.saturating_add(ts.elapsed().as_nanos() as u64);
                match res {
                    Ok((ir, pre)) => local_out.push((bi, ir, pre)),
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
            worker_irs
                .lock()
                .unwrap_or_else(|g| g.into_inner())
                .push(local_out);
        };
        std::thread::scope(|s| {
            for _ in 1..n_workers {
                let _ = std::thread::Builder::new().spawn_scoped(s, run_5a);
            }
            run_5a();
        });
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
            return Err(map_worker_err(err));
        }
        let mut ir_slots: Vec<Option<IrFunc>> = (0..n_defs).map(|_| None).collect();
        let mut pre_inline_callees: Vec<Vec<(u32, u32)>> = if opts.opt {
            vec![Vec::new(); n_defs]
        } else {
            Vec::new()
        };
        let mut pre_inst_counts: Vec<usize> = if opts.opt {
            vec![0usize; n_defs]
        } else {
            Vec::new()
        };
        let mut pre_was_inlinable: Vec<bool> = if opts.opt {
            vec![false; n_defs]
        } else {
            Vec::new()
        };
        let mut pre_summary_complete = opts.opt;
        for batch in worker_irs.into_inner().unwrap_or_else(|g| g.into_inner()) {
            for (bi, ir, pre) in batch {
                ir_slots[bi] = Some(ir);
                if opts.opt {
                    if let Some((ic, inl, cs)) = pre {
                        pre_inst_counts[bi] = ic;
                        pre_was_inlinable[bi] = inl;
                        pre_inline_callees[bi] = cs;
                    } else {
                        pre_summary_complete = false;
                    }
                }
            }
        }
        let mut irs: Vec<IrFunc> = ir_slots
            .into_iter()
            .enumerate()
            .map(|(bi, o)| {
                o.ok_or_else(|| X64CompileError::Failed(format!("x64: missing IR {bi}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        check_dl()?;

        if layout.pgo_gen.is_some() {
            opt::instrument_pgo(&mut irs, pgo_n_ci_sites).map_err(X64CompileError::Failed)?;
            pre_summary_complete = false;
        } else if let Some(ref prof) = opts.pgo_use
            && opts.opt
        {
            let devirted = opt::devirtualize_hot_indirect_calls(&mut irs, &module, prof)
                .map_err(X64CompileError::Failed)?;
            if devirted > 0 {
                pre_summary_complete = false;
            }
        }

        let mut capture_cache = inc_ctx.is_some() && pre_summary_complete;
        if !capture_cache {
            inc_ctx = None;
        }

        // Phase 5b (module-wide, only when `opts.opt`): budgeted small-leaf inlining + interprocedural effects.
        // Overlap deferred cold `body_hashes` computation (when `.vidx`/`.bin` were absent) with Phase 5b!
        let need_deferred_hashes = matches!(&inc_ctx, Some((_, None, _)));
        let mut validated_early_dropped = false;
        if n_defs >= 256
            && (!need_deferred_hashes || body_spans_opt.as_ref().is_some_and(|s| s.len() == n_defs))
        {
            // `validated` (`DecodedModule`, ~70+ MiB) is never read again after Phase 5a on the
            // cold path! Free it asynchronously during Phase 5b so Phase 5c/5e reuse its pages
            // instead of faulting tens of thousands of fresh kernel pages.
            let dummy = ValidatedBacking::Full(
                wtime_validate::validate(b"\0asm\x01\0\0\0", &x64_validate_features(), &vlimits)
                    .expect("empty wasm valid"),
            );
            let old_val = std::mem::replace(&mut validated, dummy);
            validated_early_dropped = true;
            let _ = std::thread::Builder::new().spawn(move || drop(old_val));
        }
        let mut inline_track: Option<opt::InlineTrack> = None;
        let mut own_effects_vec: Vec<opt::FnOwnEffects> = Vec::new();
        let mut cold_topo_cycle: Option<(Vec<usize>, Vec<bool>)> = None;
        let (effects, deferred_hashes_res) = std::thread::scope(|s_5b| {
            let h_hashes = if need_deferred_hashes {
                let spans_ref = body_spans_opt.as_deref();
                let dec_ref = (!validated_early_dropped).then(|| validated.decoded());
                let n_hw = n_workers.clamp(1, 4);
                std::thread::Builder::new()
                    .spawn_scoped(s_5b, move || {
                        if let Some(spans) = spans_ref
                            && spans.len() == n_defs
                        {
                            hash_raw_spans_parallel(wasm, spans, n_hw)
                        } else if let Some(dec_ref) = dec_ref {
                            let mut out = inc_cache::try_vec_with_capacity(n_defs)?;
                            out.resize(n_defs, [0u8; 32]);
                            for (bi, slot) in out.iter_mut().enumerate() {
                                let sp = dec_ref.code[bi].span;
                                *slot = crate::sha256::digest(&dec_ref.bytes[sp.start..sp.end]);
                            }
                            Some(out)
                        } else {
                            None
                        }
                    })
                    .ok()
            } else {
                None
            };

            let eff_res: Result<Option<opt::ModuleEffects>, X64CompileError> = (|| {
                if opts.opt {
                    let ti = Instant::now();
                    let cache_prep = if capture_cache {
                        (|| {
                            let mut counts = inc_cache::try_vec_with_capacity(n_defs)?;
                            counts.resize(n_defs, 0u32);
                            for cs in &pre_inline_callees {
                                for &(c, cnt) in cs {
                                    counts[c as usize] = counts[c as usize].saturating_add(cnt);
                                }
                            }
                            let (in_cycle, topo) =
                                opt::try_call_graph_sccs_from_pair_lookup(n_defs, |i| {
                                    pre_inline_callees[i].as_slice()
                                })?;
                            let opt_irs: Vec<Option<IrFunc>> =
                                inc_cache::try_vec_with_capacity(n_defs)?;
                            Some((counts, in_cycle, topo, opt_irs))
                        })()
                    } else {
                        None
                    };
                    if let Some((total_call_counts, in_cycle, topo, mut opt_irs)) = cache_prep {
                        for ir in std::mem::take(&mut irs) {
                            opt_irs.push(Some(ir));
                        }
                        let tr = opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
                            &mut opt_irs,
                            &in_cycle,
                            &topo,
                            &total_call_counts,
                            &module,
                            0,
                            opt::InlineMode::ColdCaptureCache,
                            n_workers,
                            Some(&pre_inline_callees),
                            Some(&pre_inst_counts),
                            Some(&pre_was_inlinable),
                            None,
                            optimize_for_size,
                            Some(&budget),
                        )
                        .map_err(map_worker_err)?
                        .ok_or_else(|| {
                            X64CompileError::Failed("x64: out of memory during inlining".into())
                        })?;
                        irs = opt_irs.into_iter().map(|o| o.unwrap()).collect();
                        if tr.tracking_complete {
                            inline_track = Some(tr);
                        } else {
                            capture_cache = false;
                            inc_ctx = None;
                        }
                        let n_total = n_imports + n_defs;
                        let mut eff_opt: Option<opt::ModuleEffects> = None;
                        if capture_cache
                            && let Some(own_eff) = parallel_try_map(n_defs, n_workers, |bi| {
                                opt::try_compute_fn_own_effects(&irs[bi], &module, n_total)
                            })
                            && let Some(eff) = opt::try_compute_module_effects_from_lookup(
                                own_eff.len(),
                                |i| &own_eff[i],
                                Some(&topo),
                                &module,
                                Some(&budget),
                            )
                            .map_err(map_worker_err)?
                        {
                            own_effects_vec = own_eff;
                            eff_opt = Some(eff);
                        }
                        if let Some(eff) = eff_opt {
                            cold_topo_cycle = Some((topo, in_cycle));
                            d_inline_effects = ti.elapsed();
                            Ok(Some(eff))
                        } else {
                            capture_cache = false;
                            inc_ctx = None;
                            let eff = opt::compute_module_effects(&irs, &module, Some(&budget))
                                .map_err(map_worker_err)?;
                            d_inline_effects = ti.elapsed();
                            Ok(Some(eff))
                        }
                    } else {
                        capture_cache = false;
                        inc_ctx = None;
                        if layout.pgo_gen.is_some() {
                            // Keep exact un-inlined call-entry counts during `--pgo-gen` training runs!
                            let eff = opt::compute_module_effects(&irs, &module, Some(&budget))
                                .map_err(map_worker_err)?;
                            d_inline_effects = ti.elapsed();
                            Ok(Some(eff))
                        } else if pre_summary_complete && opts.pgo_use.is_none() {
                            let mut counts = vec![0u32; n_defs];
                            for cs in &pre_inline_callees {
                                for &(c, cnt) in cs {
                                    counts[c as usize] = counts[c as usize].saturating_add(cnt);
                                }
                            }
                            let (in_cycle, topo) =
                                opt::try_call_graph_sccs_from_pair_lookup(n_defs, |i| {
                                    pre_inline_callees[i].as_slice()
                                })
                                .unwrap_or_else(|| {
                                    let edges: Vec<Vec<usize>> = pre_inline_callees
                                        .iter()
                                        .map(|cs| cs.iter().map(|&(c, _)| c as usize).collect())
                                        .collect();
                                    opt::call_graph_sccs_from_edges(&edges)
                                });
                            let mut opt_irs: Vec<Option<IrFunc>> =
                                std::mem::take(&mut irs).into_iter().map(Some).collect();
                            opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
                                &mut opt_irs,
                                &in_cycle,
                                &topo,
                                &counts,
                                &module,
                                0,
                                opt::InlineMode::ColdNoCache,
                                n_workers,
                                Some(&pre_inline_callees),
                                Some(&pre_inst_counts),
                                Some(&pre_was_inlinable),
                                None,
                                optimize_for_size,
                                Some(&budget),
                            )
                            .map_err(map_worker_err)?;
                            irs = opt_irs.into_iter().map(|o| o.unwrap()).collect();
                            let n_total = n_imports + n_defs;
                            let own_eff = parallel_try_map(n_defs, n_workers, |bi| {
                                opt::try_compute_fn_own_effects(&irs[bi], &module, n_total)
                            });
                            let eff = if let Some(ref own_eff) = own_eff
                                && let Some(e) = opt::try_compute_module_effects_from_lookup(
                                    own_eff.len(),
                                    |i| &own_eff[i],
                                    Some(&topo),
                                    &module,
                                    Some(&budget),
                                )
                                .map_err(map_worker_err)?
                            {
                                e
                            } else {
                                opt::compute_module_effects(&irs, &module, Some(&budget))
                                    .map_err(map_worker_err)?
                            };
                            d_inline_effects = ti.elapsed();
                            Ok(Some(eff))
                        } else {
                            opt::inline_small_helpers_with_policy(
                                &mut irs,
                                &module,
                                opts.pgo_use.as_ref(),
                                optimize_for_size,
                                Some(&budget),
                            )
                            .map_err(map_worker_err)?;
                            let eff = opt::compute_module_effects(&irs, &module, Some(&budget))
                                .map_err(map_worker_err)?;
                            d_inline_effects = ti.elapsed();
                            Ok(Some(eff))
                        }
                    }
                } else {
                    Ok(None)
                }
            })();

            let deferred = h_hashes.and_then(|h| h.join().ok()).flatten();
            (eff_res, deferred)
        });
        let effects = effects?;
        if let Some((_, ref mut bhs_slot, _)) = inc_ctx
            && bhs_slot.is_none()
        {
            if let Some(dh) = deferred_hashes_res {
                *bhs_slot = Some(std::sync::Arc::new(dh));
            } else if let Some(spans) = body_spans_opt.as_deref()
                && spans.len() == n_defs
                && let Some(dh) = hash_raw_spans_parallel(wasm, spans, n_workers)
            {
                *bhs_slot = Some(std::sync::Arc::new(dh));
            } else {
                inc_ctx = None;
            }
        }
        check_dl()?;

        // Cached native functions must continue to preserve context when a different
        // function is recompiled. The incremental path uses the conservative default.
        if layout.is_store && (module.uses_gc || opts.inc_cache_dir.is_none()) {
            opt::mark_context_switching_functions(&mut irs, n_imports, &budget)
                .map_err(X64CompileError::Failed)?;
        }

        // Phase 5c (parallel, LPT-ordered + chunked batching for small fns): per-function Stage 2 IR opt,
        // optional `verify_ir`, register allocation, and optional `verify_alloc`.
        // Sort ascending by SSA value count so `.pop()` pops the largest functions FIRST (LPT).
        let mut queue_vec: Vec<(usize, IrFunc)> = irs.into_iter().enumerate().collect();
        queue_vec.sort_unstable_by(|(a_bi, a_ir), (b_bi, b_ir)| {
            a_ir.val_tys
                .len()
                .cmp(&b_ir.val_tys.len())
                .then_with(|| b_bi.cmp(a_bi))
        });
        let work_queue: Mutex<Vec<(usize, IrFunc)>> = Mutex::new(queue_vec);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        type Phase5cItem = (usize, IrFunc, AllocResult, Option<opt::FnElideInput>);
        let worker_allocs: Mutex<Vec<Vec<Phase5cItem>>> = Mutex::new(Vec::with_capacity(n_workers));
        let want_elide_in = opts.opt;
        let run_5c = || {
            let mut local_out: Vec<Phase5cItem> = Vec::new();
            let mut local_batch: Vec<(usize, IrFunc)> = Vec::with_capacity(16);
            let mut scratch = opt::Stage2Scratch::default();
            let mut ra_scratch = RegallocScratch::default();
            let mut loc_ssa = 0u64;
            let mut loc_ra = 0u64;
            'outer: loop {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                {
                    let mut q = work_queue.lock().unwrap_or_else(|g| g.into_inner());
                    let Some((bi, ir)) = q.pop() else {
                        break;
                    };
                    let small = ir.val_tys.len() <= 96;
                    local_batch.push((bi, ir));
                    if small {
                        // Drain a chunk of tiny functions per lock to eliminate Mutex contention.
                        let take = q.len().min(15);
                        let split = q.len() - take;
                        local_batch.extend(q.drain(split..));
                    }
                }
                for (bi, mut ir) in local_batch.drain(..) {
                    if failed.load(Ordering::Acquire) {
                        break 'outer;
                    }
                    let step_res: Result<(AllocResult, Option<opt::FnElideInput>), String> =
                        (|| {
                            if let Some(ref eff) = effects {
                                let ts = Instant::now();
                                opt::optimize_func_stage2_with_size(
                                    &mut ir,
                                    &module,
                                    eff,
                                    opts.spectre_mitigations,
                                    optimize_for_size,
                                    Some(&budget),
                                    &mut scratch,
                                )?;
                                loc_ssa = loc_ssa.saturating_add(ts.elapsed().as_nanos() as u64);
                            }
                            if opts.opt && opts.isa.has_avx2 {
                                opt::schedule_paired_roots(&mut ir);
                            }
                            if opts.verify {
                                verify_ir(&ir, &module)?;
                            }
                            let tr = Instant::now();
                            let alloc_cfg = alloc_cfg.for_function(&ir);
                            let alloc = allocate_with_config_and_scratch(
                                &ir,
                                alloc_cfg,
                                Some(&budget),
                                &mut ra_scratch,
                            )?;
                            loc_ra = loc_ra.saturating_add(tr.elapsed().as_nanos() as u64);
                            if opts.verify {
                                verify_alloc_with_config(&ir, &alloc, alloc_cfg)?;
                            }
                            let elide_in = if want_elide_in {
                                opt::try_compute_fn_elide_input(&ir, &alloc, n_imports, n_defs)
                            } else {
                                None
                            };
                            Ok((alloc, elide_in))
                        })();
                    match step_res {
                        Ok((alloc, elide_in)) => local_out.push((bi, ir, alloc, elide_in)),
                        Err(e) => {
                            failed.store(true, Ordering::Release);
                            let mut guard = first_err.lock().unwrap_or_else(|g| g.into_inner());
                            if guard.as_ref().is_none_or(|(prev_bi, _)| bi < *prev_bi) {
                                *guard = Some((bi, e));
                            }
                            break 'outer;
                        }
                    }
                }
            }
            ns_opt5c.fetch_add(loc_ssa, Ordering::Relaxed);
            ns_regalloc.fetch_add(loc_ra, Ordering::Relaxed);
            worker_allocs
                .lock()
                .unwrap_or_else(|g| g.into_inner())
                .push(local_out);
        };
        std::thread::scope(|s| {
            for _ in 1..n_workers {
                let _ = std::thread::Builder::new().spawn_scoped(s, run_5c);
            }
            run_5c();
        });
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
            return Err(map_worker_err(err));
        }
        let mut ir_slots: Vec<Option<IrFunc>> = (0..n_defs).map(|_| None).collect();
        let mut alloc_slots: Vec<Option<AllocResult>> = (0..n_defs).map(|_| None).collect();
        let mut elide_slots: Vec<Option<opt::FnElideInput>> = if want_elide_in {
            (0..n_defs).map(|_| None).collect()
        } else {
            Vec::new()
        };
        let mut all_elide_ok = want_elide_in;
        for batch in worker_allocs
            .into_inner()
            .unwrap_or_else(|g| g.into_inner())
        {
            for (bi, ir, alloc, elide_in) in batch {
                ir_slots[bi] = Some(ir);
                alloc_slots[bi] = Some(alloc);
                if want_elide_in {
                    if let Some(ei) = elide_in {
                        elide_slots[bi] = Some(ei);
                    } else {
                        all_elide_ok = false;
                    }
                }
            }
        }
        let mut irs: Vec<IrFunc> = ir_slots
            .into_iter()
            .enumerate()
            .map(|(bi, o)| {
                o.ok_or_else(|| X64CompileError::Failed(format!("x64: missing opt IR {bi}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let allocs: Vec<AllocResult> = alloc_slots
            .into_iter()
            .enumerate()
            .map(|(bi, o)| {
                o.ok_or_else(|| X64CompileError::Failed(format!("x64: missing alloc {bi}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        check_dl()?;

        // Phase 5d (module-wide, only when `opts.opt`): coupled Step 8a stack-check elision -> Step 8b trap-check elision.
        let mut elide_inputs_vec: Vec<opt::FnElideInput> = Vec::new();
        let fn_can_trap: Option<Vec<bool>> = if opts.opt {
            let te = Instant::now();
            let mut cached_elide: Option<Vec<bool>> = None;
            if all_elide_ok {
                let elide_in: Vec<opt::FnElideInput> =
                    elide_slots.into_iter().map(|o| o.unwrap()).collect();
                if let Some(out) = opt::try_run_stack_and_trap_elision_from_summaries(
                    &elide_in,
                    &module,
                    Some(&budget),
                )
                .map_err(map_worker_err)?
                {
                    elide_inputs_vec = elide_in;
                    for (bi, ir) in irs.iter_mut().enumerate() {
                        ir.needs_stack_check = out.needs_stack_check[bi];
                        ir.elided_callee_stack_bytes = out.elided_callee_stack_bytes[bi];
                    }
                    cached_elide = Some(out.fn_can_trap);
                }
            }
            let res = if let Some(v) = cached_elide {
                v
            } else {
                inc_ctx = None;
                opt::run_stack_and_trap_elision(&mut irs, &allocs, &module, Some(&budget))
                    .map_err(map_worker_err)?
            };
            d_elide = te.elapsed();
            Some(res)
        } else {
            None
        };
        check_dl()?;

        // Phase 5e (parallel, LPT-ordered): x86-64 machine code lowering fused with L1-hot
        // incremental metadata hashing when capturing `IncCacheData`.
        let mut order_5e: Vec<usize> = (0..n_defs).collect();
        order_5e.sort_unstable_by(|&a, &b| {
            irs[b]
                .val_tys
                .len()
                .cmp(&irs[a].val_tys.len())
                .then_with(|| a.cmp(&b))
        });
        let next_pos = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        type MetaSnap = (Vec<(u32, u32, u32)>, [u8; 32], [u8; 32], u32);
        type EmitWorkerBatch = Vec<(usize, Asm, Option<MetaSnap>)>;
        let worker_results: Mutex<Vec<EmitWorkerBatch>> = Mutex::new(Vec::with_capacity(n_workers));
        let fn_can_trap_ref = fn_can_trap.as_deref();
        let want_meta_snap = inc_ctx.is_some()
            && inline_track.is_some()
            && effects.is_some()
            && fn_can_trap.is_some();
        let eff_ref = effects.as_ref();
        let own_ref = &own_effects_vec;
        let elide_ref = &elide_inputs_vec;
        let run_5e = || {
            let mut local_out: Vec<(usize, Asm, Option<MetaSnap>)> = Vec::new();
            let mut loc_em = 0u64;
            loop {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                if pos >= n_defs {
                    break;
                }
                let bi = order_5e[pos];
                let te = Instant::now();
                let res = lower_ir_to_x64_with_outline(
                    &irs[bi],
                    &allocs[bi],
                    &module,
                    &layout,
                    &ro,
                    opts.isa,
                    fn_can_trap_ref,
                    Some(&budget),
                    outline.function(bi).map(|f| (f, first_outline_helper)),
                    plan.and_then(|p| p.function(bi)),
                    capture_blocks,
                    optimize_for_size,
                );
                loc_em = loc_em.saturating_add(te.elapsed().as_nanos() as u64);
                match res {
                    Ok(asm) => {
                        let snap = if want_meta_snap
                            && let (Some(eff), Some(can_trap)) = (eff_ref, fn_can_trap_ref)
                        {
                            asm.try_export_jt_entries().map(|jt_entries| {
                                let callee_effects_hash = inc_cache::hash_callee_effects(
                                    &own_ref[bi].direct_callees,
                                    eff,
                                );
                                let callee_trap_hash = inc_cache::hash_callee_traps(
                                    &elide_ref[bi].direct_def_callees,
                                    n_imports,
                                    can_trap,
                                );
                                let pre_relax_code_len =
                                    asm.pre_relax_code_len.max(asm.code.len() as u32);
                                (
                                    jt_entries,
                                    callee_effects_hash,
                                    callee_trap_hash,
                                    pre_relax_code_len,
                                )
                            })
                        } else {
                            None
                        };
                        local_out.push((bi, asm, snap));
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
            worker_results
                .lock()
                .unwrap_or_else(|g| g.into_inner())
                .push(local_out);
        };
        std::thread::scope(|s| {
            for _ in 1..n_workers {
                let _ = std::thread::Builder::new().spawn_scoped(s, run_5e);
            }
            run_5e();
        });
        if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
            return Err(map_worker_err(err));
        }
        let mut meta_slots: Vec<Option<MetaSnap>> = if want_meta_snap {
            (0..n_defs).map(|_| None).collect()
        } else {
            Vec::new()
        };
        let mut all_meta_ok = want_meta_snap;
        for batch in worker_results
            .into_inner()
            .unwrap_or_else(|g| g.into_inner())
        {
            for (bi, asm, snap) in batch {
                compiled[bi] = Some(asm);
                if want_meta_snap {
                    if let Some(sn) = snap {
                        meta_slots[bi] = Some(sn);
                    } else {
                        all_meta_ok = false;
                    }
                }
            }
        }

        // Build zero-copy `Arc<IncCacheData>` by moving `code`/`relocs`/`local_rodata` straight
        // out of `compiled` (zero 7+ MiB cloning!), so Phase 6 linking and background
        // `save_inc_cache` share the exact same immutable `Arc<IncCacheData>`.
        let mut bg_val_index_inputs: Option<DeferredValIndex> = None;
        if all_meta_ok
            && let (Some((abi_hash, Some(body_hashes), _)), Some(mut track)) =
                (&inc_ctx, inline_track)
            && let Some(mut cached_funcs) = inc_cache::try_vec_with_capacity(n_defs)
        {
            for (bi, ((own_eff, elide_in), snap_opt)) in own_effects_vec
                .into_iter()
                .zip(elide_inputs_vec)
                .zip(meta_slots)
                .enumerate()
            {
                let (jt_entries, callee_effects_hash, callee_trap_hash, pre_relax_code_len) =
                    snap_opt.unwrap();
                let asm = compiled[bi].take().unwrap();
                cached_funcs.push(inc_cache::CachedFn {
                    raw_body_hash: body_hashes[bi],
                    was_inlinable: track.was_inlinable[bi],
                    pre_inline_callees: std::mem::take(&mut pre_inline_callees[bi]),
                    inlined_callees: std::mem::take(&mut track.inlined_callees[bi]),
                    inline_added_insts: track.added_insts[bi],
                    own_effects: own_eff,
                    elide_input: elide_in,
                    callee_effects_hash,
                    needs_stack_check: irs[bi].needs_stack_check,
                    elided_callee_stack_bytes: irs[bi].elided_callee_stack_bytes,
                    callee_trap_hash,
                    pre_relax_code_len,
                    code: inc_cache::CachedBytes::Owned(asm.code),
                    relocs: asm.relocs,
                    local_rodata: inc_cache::CachedBytes::Owned(asm.local_rodata),
                    jt_entries,
                    jt_labels: Vec::new(),
                    jt_patches: Vec::new(),
                });
            }
            if let (Some(sh), Some((topo_bu, in_cyc))) = (shell_hash_opt, cold_topo_cycle.take())
                && admit_summaries.len() == n_defs
            {
                // Assemble `ValIndexData` off the critical path in the background save thread!
                bg_val_index_inputs = Some((
                    sh,
                    *abi_hash,
                    topo_bu,
                    in_cyc,
                    std::mem::take(&mut admit_summaries),
                    std::sync::Arc::clone(body_hashes),
                ));
            }
            new_inc_cache = Some(std::sync::Arc::new(inc_cache::IncCacheData {
                abi_hash: *abi_hash,
                global_words: module.globals.len().div_ceil(64),
                hit_inline_cap: track.hit_module_cap,
                funcs: cached_funcs,
                backing: None,
                base_checksum: None,
                delta_dirty: Vec::new(),
            }));
        }
        if n_defs >= 256 {
            deferred_cold_drop = Some((irs, allocs));
        }
        // Pass deferred `ValIndexData` build inputs into Phase 6 background save.
        if let Some((sh, abi_h, topo_bu, in_cyc, sums, bhs)) = bg_val_index_inputs {
            deferred_val_index = Some((sh, abi_h, topo_bu, in_cyc, sums, bhs));
        }
        if n_defs >= 256 {
            deferred_extra_drop = Some((pre_inline_callees, effects));
        }
    }
    check_dl()?;

    // 6. Deterministic merge & ELF64 linking (zero-copy directly from `Arc<IncCacheData>` when
    //    present, overlapped with best-effort incremental cache write and background deallocation).
    let t_link = Instant::now();
    let link_cache: Option<std::sync::Arc<inc_cache::IncCacheData>> = new_inc_cache.take();
    let save_val_idx = new_val_index.take();
    let save_deferred_vidx = deferred_val_index.take();
    let bg_extra_drop = deferred_extra_drop.take();
    let save_done: Option<std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>> =
        if let (Some(dir), Some(data_arc)) = (opts.inc_cache_dir.as_deref(), link_cache.as_ref()) {
            let dir_buf = dir.to_path_buf();
            let data_bg = std::sync::Arc::clone(data_arc);
            let done = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let done_bg = std::sync::Arc::clone(&done);
            let bg_validated = (n_defs >= 256).then_some(validated);
            let bg_cold_drop = deferred_cold_drop.take();
            if std::thread::Builder::new()
                .spawn(move || {
                    // Save `.bin` and `.vidx` concurrently so both finish well before ELF publish!
                    let dir_ref = &dir_buf;
                    let data_ref = &*data_bg;
                    std::thread::scope(|ss| {
                        let h_vidx = std::thread::Builder::new()
                            .spawn_scoped(ss, move || {
                                if let Some(ref vidx) = save_val_idx {
                                    inc_cache::save_val_index(dir_ref, vidx);
                                } else if let Some((sh, abi_h, topo_bu, in_cyc, sums, bhs)) =
                                    save_deferred_vidx
                                {
                                    let bodies: Vec<inc_cache::ValBodyEntry> = sums
                                        .into_iter()
                                        .zip(bhs.iter())
                                        .map(|(a, &bh)| val_body_entry_from_summary(a, bh))
                                        .collect();
                                    let vidx = inc_cache::ValIndexData {
                                        shell_hash: sh,
                                        abi_hash: abi_h,
                                        topo_bottom_up: topo_bu,
                                        in_cycle: in_cyc,
                                        bodies,
                                    };
                                    inc_cache::save_val_index(dir_ref, &vidx);
                                }
                            })
                            .ok();
                        inc_cache::save_inc_cache(dir_ref, data_ref);
                        if let Some(h) = h_vidx {
                            let _ = h.join();
                        }
                    });
                    let (lk, cv) = &*done_bg;
                    *lk.lock().unwrap_or_else(|g| g.into_inner()) = true;
                    cv.notify_all();
                    drop(bg_extra_drop);
                    drop(bg_cold_drop);
                    drop(bg_validated);
                })
                .is_ok()
            {
                Some(done)
            } else {
                None
            }
        } else {
            if n_defs >= 256 {
                let bg_validated = validated;
                let bg_cold_drop = deferred_cold_drop.take();
                let _ = std::thread::Builder::new().spawn(move || {
                    drop(bg_extra_drop);
                    drop(bg_cold_drop);
                    drop(bg_validated);
                });
            }
            None
        };

    let (img, text_len, guest_text_len, rodata_len) = image.link(
        compiled,
        link_cache,
        &layout,
        &module,
        opts,
        defined_order,
        outline,
        startup,
        &budget,
        n_workers,
        optimize_for_size,
    )?;
    let d_link = t_link.elapsed();

    if std::env::var_os("WTIME_AOT_TIMINGS").is_some_and(|v| v == "1") {
        let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let l5a_ms = (ns_lower5a.load(Ordering::Relaxed) as f64) / 1e6;
        let o5c_ms = (ns_opt5c.load(Ordering::Relaxed) as f64) / 1e6;
        let ssa_ms = l5a_ms + o5c_ms;
        let ra_ms = (ns_regalloc.load(Ordering::Relaxed) as f64) / 1e6;
        let em_ms = (ns_emit.load(Ordering::Relaxed) as f64) / 1e6;
        eprintln!(
            "wtime-aot x64 timings: validate={:.2}ms admit={:.2}ms ssa_opt={:.2}ms(cpu) [l5a={:.2}+o5c={:.2}] inline_eff={:.2}ms regalloc={:.2}ms(cpu) elide={:.2}ms emit={:.2}ms(cpu) link={:.2}ms total={:.2}ms (fns={} reused={} workers={} text={}B guest_text={}B rodata={}B)",
            d_validate.as_secs_f64() * 1000.0,
            d_admit.as_secs_f64() * 1000.0,
            ssa_ms,
            l5a_ms,
            o5c_ms,
            d_inline_effects.as_secs_f64() * 1000.0,
            ra_ms,
            d_elide.as_secs_f64() * 1000.0,
            em_ms,
            d_link.as_secs_f64() * 1000.0,
            total_ms,
            n_defs,
            inc_reused_count,
            n_workers,
            text_len,
            guest_text_len,
            rodata_len,
        );
    }

    Ok((img, save_done))
}
