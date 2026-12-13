//! Coordinate validation, parallel function compilation, cache publication, and linking.

use super::incremental::try_compile_defs_incremental;
use super::prepare::{PreparedModule, prepare_module};
use super::{
    Mode, PendingIncCacheSave, StartupBuild, ValidatedBacking, X64CompileError, X64CompileOptions,
    hash_raw_spans_parallel, parallel_try_map, resolve_jobs,
};
use crate::x64::asm::Asm;
use crate::x64::ir::{IrFunc, OptIrScratch, lower_wasm_to_ir_with_budget_and_scratch};
use crate::x64::lower::lower_ir_to_x64_with_outline;
use crate::x64::module::{CompileBudget, x64_validate_features, x64_validate_limits};
use crate::x64::regalloc::{
    AllocConfig, AllocResult, RegallocScratch, allocate_with_config_pgo_and_scratch,
};
use crate::x64::{
    NativeOutlinePlan, inc_cache, module, opt, runtime, verify_alloc_with_config, verify_ir,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use wtime_types::ErrorKind;

/// Fixed cache salt used when `WtimeAotSession` compiles in RAM without an explicit CLI salt.
const SESSION_DEFAULT_SALT: [u8; 32] = *b"WTIME-AOT-RESIDENT-SESSION-SALT1";

pub(super) fn compile_wasm_to_x64_so_inner(
    wasm: &[u8],
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    startup: Option<StartupBuild<'_>>,
    mut precomputed: Option<inc_cache::PrecomputedWasmScan>,
    mode: Mode<'_>,
) -> Result<(Vec<u8>, Option<PendingIncCacheSave>), X64CompileError> {
    let (baseline, session, tiering) = match mode {
        Mode::Baseline => (true, None, None),
        Mode::Tiering(pass) => (true, None, Some(pass)),
        Mode::Optimizing(session) => (false, session, None),
    };
    let capture_blocks = startup.is_some();
    let optimize_for_size = opts.opt && opts.optimize_for_size;
    let raw_salt = opts
        .cache_key_salt
        .or_else(|| session.map(|_| SESSION_DEFAULT_SALT));
    let cache_key_salt = raw_salt.map(|salt| {
        let options = inc_cache::compute_x64_shell_salt(salt, opts);
        if baseline {
            let mut hash = crate::sha256::Sha256::new();
            hash.update(b"wtime/x64/baseline/v1");
            hash.update(&options);
            hash.finish()
        } else {
            options
        }
    });
    let plan = startup.as_ref().and_then(|(plan, _)| *plan);
    let t_total = Instant::now();
    let budget = CompileBudget::with_limits(opts.deadline, opts.fn_limits);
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
    let inc_enabled = ((opts.inc_cache_dir.is_some() && opts.cache_key_salt.is_some())
        || session.is_some())
        && (!baseline
            || (precomputed.is_some()
                && super::baseline::eligible_options(opts)
                && opts.effective_pgo_profile().is_none()))
        && opts.opt
        && default_hooks
        && opts.pgo_gen_path.is_none();

    // 1. Validate Wasm under Stage 1's strict feature profile and resource limits.
    //    Unlock up to 16 parallel decode/validate workers for large modules (>= 256 KiB).
    //    When a Merkle-verified companion `.vidx` cache matches the module shell (`shell_hash`)
    //    and <= 50% of bodies changed, skip decoding/validating unchanged bodies and overlap
    //    loading the `x64-inc` `.bin` file with shell validation + admission!
    let t0 = Instant::now();
    let mut vlimits = x64_validate_limits();
    vlimits.compile_threads = if wasm.len() >= 256 * 1024 {
        resolve_jobs(opts.jobs).min(16)
    } else {
        1
    };
    let mut shell_hash_opt: Option<[u8; 32]> = None;
    let mut body_spans_opt: Option<Vec<(usize, usize)>> = None;
    let mut pre_body_hashes: Option<std::sync::Arc<Vec<[u8; 32]>>> = None;
    let mut pre_vidx: Option<std::sync::Arc<inc_cache::X64ValIndexData>> = None;
    type PreRawWait = std::sync::Arc<(
        Mutex<Option<Option<inc_cache::RawIncCache>>>,
        std::sync::Condvar,
    )>;
    let mut pre_raw_state: Option<([u8; 32], PreRawWait)> = None;
    let mut pre_admit_skip: Vec<bool> = Vec::new();

    if inc_enabled
        && opts.effective_pgo_profile().is_none()
        && let Some(salt) = cache_key_salt
    {
        if let Some(pre) = precomputed.take() {
            let sh = inc_cache::finalize_shell_hash(
                &pre.raw_shell_digest,
                &salt,
                opts.isa,
                opts.opt,
                opts.optimize_for_size,
                opts.spectre_mitigations,
                opts.verify,
                opts.target,
            );
            shell_hash_opt = Some(sh);
            let n_defs_hint = pre.spans.len();
            if n_defs_hint > 0 {
                let ram_vidx = session
                    .and_then(|s| s.get_vidx(&sh))
                    .filter(|v| v.bodies.len() == n_defs_hint);
                if let Some(vidx) = ram_vidx {
                    let changed_cnt = pre
                        .body_hashes
                        .iter()
                        .zip(&vidx.bodies)
                        .filter(|(bh, vb)| *bh != &vb.raw_body_hash)
                        .count();
                    if changed_cnt <= n_defs_hint / 2 {
                        pre_vidx = Some(vidx);
                    }
                } else if let Some(cache_dir) = opts.inc_cache_dir.as_deref()
                    && inc_cache::has_val_index(cache_dir, &sh)
                    && let Some(vidx) = inc_cache::load_val_index(cache_dir, &sh, n_defs_hint)
                {
                    let changed_cnt = pre
                        .body_hashes
                        .iter()
                        .zip(&vidx.bodies)
                        .filter(|(bh, vb)| *bh != &vb.raw_body_hash)
                        .count();
                    if changed_cnt <= n_defs_hint / 2 {
                        let raw_wait = opts.deadline.map(|dl| {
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
                            let dir_buf = cache_dir.to_path_buf();
                            let abi_hint = vidx.abi_hash;
                            if std::thread::Builder::new()
                                .spawn(move || {
                                    let raw = inc_cache::load_inc_cache_raw(&dir_buf, &abi_hint);
                                    let (lk, cv) = &*st_bg;
                                    *lk.lock().unwrap_or_else(|g| g.into_inner()) = Some(raw);
                                    cv.notify_all();
                                })
                                .is_ok()
                            {
                                pre_raw_state = Some((abi_hint, st));
                            }
                        }
                        pre_vidx = Some(std::sync::Arc::new(vidx));
                    }
                }
                pre_body_hashes = Some(pre.body_hashes);
            }
        } else if let Some((sh, spans)) = inc_cache::scan_wasm_shell_and_body_spans(
            wasm,
            &salt,
            opts.isa,
            opts.opt,
            opts.optimize_for_size,
            opts.spectre_mitigations,
            opts.verify,
            opts.target,
        ) {
            shell_hash_opt = Some(sh);
            let n_defs_hint = spans.len();
            if n_defs_hint > 0 {
                let ram_vidx = session
                    .and_then(|s| s.get_vidx(&sh))
                    .filter(|v| v.bodies.len() == n_defs_hint);
                if let Some(vidx) = ram_vidx {
                    let n_hash_workers = resolve_jobs(opts.jobs).min(n_defs_hint);
                    if let Some(hashes) = hash_raw_spans_parallel(wasm, &spans, n_hash_workers) {
                        let changed_cnt = hashes
                            .iter()
                            .zip(&vidx.bodies)
                            .filter(|(bh, vb)| *bh != &vb.raw_body_hash)
                            .count();
                        if changed_cnt <= n_defs_hint / 2 {
                            pre_vidx = Some(vidx);
                        }
                        pre_body_hashes = Some(std::sync::Arc::new(hashes));
                    } else {
                        body_spans_opt = Some(spans);
                    }
                } else if let Some(cache_dir) = opts.inc_cache_dir.as_deref()
                    && inc_cache::has_val_index(cache_dir, &sh)
                {
                    let n_hash_workers = resolve_jobs(opts.jobs).min(n_defs_hint);
                    let deadline_opt = opts.deadline;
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
                                                let raw = inc_cache::load_inc_cache_raw(
                                                    &dir_buf, &abi_hint,
                                                );
                                                let (lk, cv) = &*st_bg;
                                                *lk.lock().unwrap_or_else(|g| g.into_inner()) =
                                                    Some(raw);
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
                                pre_vidx = Some(std::sync::Arc::new(vidx));
                            }
                        }
                        pre_body_hashes = Some(std::sync::Arc::new(hashes));
                    }
                } else {
                    // Cold cache (no `.vidx` in RAM or on disk): defer body hashing so it never blocks validation!
                    body_spans_opt = Some(spans);
                }
            }
        }
    }

    let map_val_err = |e: wtime_types::Error| match e.kind {
        ErrorKind::DisabledFeature | ErrorKind::ResourceLimit => {
            X64CompileError::AdmissionRejected(format!("x64: {e}"))
        }
        _ => X64CompileError::Failed(format!("invalid wasm: {e}")),
    };

    // Keep cold SSA input compact until each worker needs it. Incremental
    // hits use the validation index. Larger baseline builds retain only
    // admission facts and decode individual bodies on demand.
    let mut programs = Vec::new();
    let compact = wasm.len() <= 12 * 1024 * 1024;
    let projected = if (baseline || (compact && !capture_blocks))
        && pre_vidx.is_none()
        && wasm.len() >= 256 * 1024
        && super::baseline::eligible_options(opts)
        && opts.effective_pgo_profile().is_none()
    {
        // At most one six-byte operation per byte of input gives up to
        // 72 MiB of operation data. Reserve for two bytes per instruction
        // and grow as needed. Larger modules keep only admission facts.
        if compact {
            use super::ops::Program;
            wtime_validate::try_validate_streaming_with(
                wasm,
                &x64_validate_features(),
                &vlimits,
                |bytes| Program::new(bytes.div_ceil(2)),
                Program::visit,
            )
            .map(|(projection, ops)| {
                programs = ops;
                projection
            })
        } else {
            wtime_validate::try_validate_streaming_with(
                wasm,
                &x64_validate_features(),
                &vlimits,
                |_| (),
                |_, ins| module::needs_admission(ins),
            )
            .map(|(projection, _)| projection)
        }
    } else {
        None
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
        } else if let Some(projection) = projected {
            ValidatedBacking::Projected(projection)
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
        .as_deref()
        .filter(|v| pre_admit_skip.len() == v.bodies.len())
        .map(|v| (v, pre_admit_skip.as_slice()));
    let (mut module, mut admit_summaries) = module::admit_x64_module_for_target_with_x64_vidx(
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
    // Projection drops simple instructions. Aggregate validation limits must
    // use the original counts, including on the next incremental build.
    if let ValidatedBacking::Projected(p) = &validated {
        for (summary, &count) in admit_summaries.iter_mut().zip(p.instruction_counts()) {
            summary.insn_count = count as u32;
        }
    }
    let use_direct = baseline && super::baseline::eligible(&module, opts);
    let inc_enabled = inc_enabled && (!baseline || use_direct);
    let d_admit = t0.elapsed();
    check_dl()?;

    let PreparedModule {
        mut layout,
        ro,
        first_outline_helper,
        pgo_n_ci_sites,
        pgo_tables,
        mut image,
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
        tiering.is_some(),
    )?;
    let n_defs = image.data_order.len();
    let n_imports = module.imports.len();
    // Capture Wasm body byte offsets before `validated` can be asynchronously dropped in Phase 5b.
    let fn_wasm_body_offs: Vec<u32> = if opts.debug_info {
        validated
            .decoded()
            .code
            .iter()
            .map(|b| (b.span.start as u32).max(1))
            .collect()
    } else {
        Vec::new()
    };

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
    let mut new_val_index: Option<inc_cache::X64ValIndexData> = None;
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
        coalesce_joins: opts.opt,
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
        consume_fuel: layout.consume_fuel,
    };

    type IncCtx = (
        [u8; 32],
        Option<std::sync::Arc<Vec<[u8; 32]>>>,
        Option<inc_cache::IncCacheData>,
    );
    let mut inc_ctx: Option<IncCtx> = if inc_enabled
        && let Some(salt) = cache_key_salt
        && n_defs > 0
    {
        // A direct body can depend on shell facts such as minimum memory
        // size. Reuse it only within the same validated module shell.
        let salt = if baseline {
            shell_hash_opt.unwrap_or(salt)
        } else {
            salt
        };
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
        // Independent bodies never consult interprocedural effects.
        let global_words = if baseline {
            0
        } else {
            module.globals.len().div_ceil(64)
        };
        let shared_rodata_len = image.rodata.len();
        let expected_num_helpers = image.helper_asms.len();

        // Resident RAM fast path (`WtimeAotSession`): zero disk I/O, O(1) Arc-backed clone!
        let ram_hit = session.and_then(|s| s.get_inc(&abi_hash)).filter(|c| {
            c.abi_hash == abi_hash
                && c.global_words == global_words
                && !c.hit_inline_cap
                && c.funcs.len() == n_defs
        });
        if let Some(ram_cache) = ram_hit {
            let bhs_opt = pre_body_hashes.take().or_else(|| {
                let dec_ref = validated.decoded();
                let spans: Vec<(usize, usize)> = dec_ref
                    .code
                    .iter()
                    .map(|b| (b.span.start, b.span.end))
                    .collect();
                hash_raw_spans_parallel(&dec_ref.bytes, &spans, n_workers).map(std::sync::Arc::new)
            });
            if let Some(bhs) = bhs_opt {
                Some((abi_hash, Some(bhs), Some((*ram_cache).clone())))
            } else {
                Some((abi_hash, None, None))
            }
        } else if let Some(cache_dir) = opts.inc_cache_dir.as_deref() {
            let raw_wait = opts.deadline.map(|dl| {
                dl.saturating_duration_since(Instant::now())
                    .saturating_sub(std::time::Duration::from_millis(250))
                    .min(std::time::Duration::from_millis(250))
            });
            let can_read_cache = raw_wait.is_none_or(|w| !w.is_zero());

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
                        expected_num_helpers,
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
                        expected_num_helpers,
                        &body_hashes,
                    )
                });
                Some((abi_hash, Some(body_hashes), loaded))
            } else {
                None
            }
        } else {
            // Resident session cold miss (no disk cache dir): populate RAM cache on completion.
            Some((abi_hash, pre_body_hashes.take(), None))
        }
    } else {
        None
    };
    check_dl()?;

    let cross_inlines = if !opts.cross_module_inlines.is_empty() {
        opt::prepare_cross_module_inlines(&opts.cross_module_inlines, &module, Some(&budget))
            .map_err(X64CompileError::Failed)?
    } else {
        std::collections::BTreeMap::new()
    };

    let mut used_incremental = false;
    if !baseline
        && programs.is_empty()
        && let Some((abi_hash, Some(ref body_hashes), ref mut prev_opt)) = inc_ctx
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
                &cross_inlines,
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
                let prev_vidx_opt = pre_vidx.take();
                let mut vidx = inc_cache::X64ValIndexData {
                    shell_hash: sh,
                    abi_hash,
                    topo_bottom_up: topo_bu,
                    in_cycle: in_cyc,
                    bodies: Vec::with_capacity(n_defs),
                    dyn_table_ops: Vec::new(),
                    g_reads: Vec::new(),
                    g_writes: Vec::new(),
                    ci_pairs: Vec::new(),
                };
                for (bi, admit) in admit_summaries.drain(..).enumerate() {
                    if let Some(ref pv) = prev_vidx_opt
                        && pv.bodies[bi].raw_body_hash == body_hashes[bi]
                    {
                        vidx.push_from_prev(pv, bi);
                    } else {
                        vidx.push_from_summary(admit, body_hashes[bi]);
                    }
                }
                new_val_index = Some(vidx);
            }
            new_inc_cache = updated_cache;
            inc_reused_count = reused;
            used_incremental = true;
        }
    }

    let use_direct = use_direct && n_defs > 0;
    let mut baseline_compile = std::time::Duration::ZERO;
    if use_direct {
        let t = Instant::now();
        let cache = inc_ctx.take().and_then(|(key, hashes, prior)| {
            Some(super::baseline::Reuse::new(key, hashes?, prior))
        });
        // A validation index can survive a missing, stale or corrupt code
        // cache. Materialize every skipped body that needs fresh code.
        if matches!(validated, ValidatedBacking::Incremental(_)) {
            for i in 0..n_defs {
                if cache.as_ref().is_none_or(|c| !c.hit(i)) {
                    check_dl()?;
                    validated.ensure_body_validated(i).map_err(map_val_err)?;
                }
            }
        }
        let compiler = super::baseline::Compiler {
            validated: &validated,
            module: &module,
            layout: &layout,
            ro: &ro,
            opts,
            config: alloc_cfg,
            budget: &budget,
        };
        if let Some(cache) = cache {
            if let Some(shell) = shell_hash_opt
                && admit_summaries.len() == n_defs
            {
                new_val_index = Some(cache.index(shell, admit_summaries, pre_vidx.as_deref()));
            }
            new_inc_cache = Some(std::sync::Arc::new(
                compiler
                    .rebuild(n_workers, programs, cache)
                    .map_err(map_worker_err)?,
            ));
        } else {
            compiled = compiler
                .compile(n_workers, programs)
                .map_err(map_worker_err)?;
        }
        baseline_compile = t.elapsed();
    } else if n_defs > 0 && !used_incremental {
        compiled.resize_with(n_defs, || None);
        // If the chosen pipeline needs complete bodies and we retained only a subset, repeat
        // validation + admission cleanly before cold compilation so every body is decoded.
        if programs.is_empty() && !matches!(validated, ValidatedBacking::Full(_)) {
            validated = ValidatedBacking::Full(
                wtime_validate::validate(wasm, &x64_validate_features(), &vlimits)
                    .map_err(map_val_err)?,
            );
            let (m_full, sums_full) = module::admit_x64_module_for_target_with_x64_vidx(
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
        let mut order_5a: Vec<(u32, u32)> = (0..n_defs)
            .map(|i| {
                (
                    u32::MAX
                        - programs
                            .get(i)
                            .map_or_else(|| decoded.code[i].instructions.len(), |p| p.ops.len())
                            as u32,
                    i as u32,
                )
            })
            .collect();
        super::super::sort::sort_u32_pairs(&mut order_5a);
        let next_pos = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        type Phase5aItem = (usize, IrFunc, Option<(usize, bool, Vec<(u32, u32)>)>);
        let worker_irs: Mutex<Vec<Vec<Phase5aItem>>> = Mutex::new(Vec::with_capacity(n_workers));
        let run_5a = || {
            let mut expanded = None;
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
                let bi = order_5a[pos].1 as usize;
                let func_index = n_imports + bi;
                let ts = Instant::now();
                let res = if let Some(program) = programs.get(bi) {
                    let body = expanded.get_or_insert_with(|| wtime_validate::FunctionBody {
                        span: decoded.code[bi].span,
                        locals: Vec::new(),
                        instructions: Vec::new(),
                        offsets: Vec::new(),
                    });
                    program.expand(&decoded.code[bi], body);
                    crate::x64::ir::lower_body(
                        body,
                        &module,
                        func_index,
                        opts.opt,
                        Some(&budget),
                        &mut opt_scratch,
                    )
                } else {
                    lower_wasm_to_ir_with_budget_and_scratch(
                        decoded,
                        &module,
                        func_index,
                        opts.opt,
                        Some(&budget),
                        &mut opt_scratch,
                    )
                }
                .and_then(|mut ir| {
                    if opts.opt {
                        opt::prune_early_block_params_with_scratch(
                            &mut ir,
                            Some(&budget),
                            &mut cfg_dom,
                            &mut cfg_sc,
                            &mut prune_sc,
                        )?;
                        if layout.pgo_gen.is_none() && opts.effective_pgo_profile().is_none() {
                            let _ = opt::devirtualize_static_single_target_indirect_calls_in_func(
                                &mut ir, &module,
                            )?;
                        }
                        if layout.pgo_gen.is_none() && !cross_inlines.is_empty() {
                            let _ = opt::inline_cross_module_leaves_in_func(
                                &mut ir,
                                &cross_inlines,
                                Some(&budget),
                            )?;
                        }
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
        drop(programs);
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
        } else if let Some(prof) = opts.effective_pgo_profile()
            && opts.opt
        {
            let devirted = opt::devirtualize_hot_indirect_calls(&mut irs, &module, prof)
                .map_err(X64CompileError::Failed)?;
            if devirted > 0 {
                if !cross_inlines.is_empty() {
                    for ir in &mut irs {
                        let _ = opt::inline_cross_module_leaves_in_func(
                            ir,
                            &cross_inlines,
                            Some(&budget),
                        )
                        .map_err(X64CompileError::Failed)?;
                    }
                }
                if inc_ctx.is_some() && pre_summary_complete {
                    for (bi, ir) in irs.iter().enumerate() {
                        if let Some((ic, inl, cs)) =
                            opt::try_collect_pre_inline_summary(ir, n_imports, n_defs)
                        {
                            pre_inst_counts[bi] = ic;
                            pre_was_inlinable[bi] = inl;
                            pre_inline_callees[bi] = cs;
                        } else {
                            pre_summary_complete = false;
                            break;
                        }
                    }
                } else {
                    pre_summary_complete = false;
                }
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
        let mut cold_ctx_info: Vec<(u8, Vec<u32>)> = Vec::new();
        let mut precomputed_ctx_flags: Option<std::sync::Arc<[u8]>> = None;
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
                            opts.effective_pgo_profile(),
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
                            && let Some(own_and_ctx) = parallel_try_map(n_defs, n_workers, |bi| {
                                opt::try_compute_fn_own_effects_and_ctx(
                                    &irs[bi],
                                    &module,
                                    n_total,
                                    layout.is_store,
                                )
                            })
                            && let Some(eff) = opt::try_compute_module_effects_from_lookup(
                                own_and_ctx.len(),
                                |i| own_and_ctx[i].0.as_ref(),
                                Some(&topo),
                                &module,
                                Some(&budget),
                            )
                            .map_err(map_worker_err)?
                        {
                            if layout.is_store {
                                precomputed_ctx_flags =
                                    opt::try_compute_context_switching_flags_from_lookup(
                                        n_imports,
                                        n_defs,
                                        |bi| {
                                            (
                                                own_and_ctx[bi].1.0,
                                                &own_and_ctx[bi].1.1,
                                                &own_and_ctx[bi].0.direct_callees,
                                            )
                                        },
                                    );
                            }
                            let mut own_eff = Vec::with_capacity(own_and_ctx.len());
                            if layout.is_store {
                                cold_ctx_info.reserve(own_and_ctx.len());
                            }
                            for (e, c) in own_and_ctx {
                                own_eff.push(e);
                                if layout.is_store {
                                    cold_ctx_info.push(c);
                                }
                            }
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
                        } else if pre_summary_complete && opts.effective_pgo_profile().is_none() {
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
                            let own_and_ctx = parallel_try_map(n_defs, n_workers, |bi| {
                                opt::try_compute_fn_own_effects_and_ctx(
                                    &irs[bi],
                                    &module,
                                    n_total,
                                    layout.is_store,
                                )
                            });
                            let eff = if let Some(ref own_and_ctx) = own_and_ctx
                                && let Some(e) = opt::try_compute_module_effects_from_lookup(
                                    own_and_ctx.len(),
                                    |i| own_and_ctx[i].0.as_ref(),
                                    Some(&topo),
                                    &module,
                                    Some(&budget),
                                )
                                .map_err(map_worker_err)?
                            {
                                if layout.is_store {
                                    precomputed_ctx_flags =
                                        opt::try_compute_context_switching_flags_from_lookup(
                                            n_imports,
                                            n_defs,
                                            |bi| {
                                                (
                                                    own_and_ctx[bi].1.0,
                                                    &own_and_ctx[bi].1.1,
                                                    &own_and_ctx[bi].0.direct_callees,
                                                )
                                            },
                                        );
                                }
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
                                opts.effective_pgo_profile(),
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

        if layout.is_store {
            if let Some(flags) = precomputed_ctx_flags.take() {
                for ir in &mut irs {
                    ir.context_switching_funcs = Some(flags.clone());
                }
            } else {
                opt::mark_context_switching_functions(&mut irs, n_imports, &budget)
                    .map_err(X64CompileError::Failed)?;
            }
        }
        let ctx_switch_flags_cold: Option<std::sync::Arc<[u8]>> = if layout.is_store {
            irs.first()
                .and_then(|ir| ir.context_switching_funcs.clone())
        } else {
            None
        };
        if layout.is_store && inc_ctx.is_some() && cold_ctx_info.len() != n_defs {
            let n_total = n_imports + n_defs;
            if let Some(info) = parallel_try_map(n_defs, n_workers, |bi| {
                opt::try_extract_ctx_switch_info(&irs[bi], n_total)
            }) {
                cold_ctx_info = info;
            } else {
                inc_ctx = None;
            }
        }

        // Phase 5c (parallel, LPT-ordered + chunked batching for small fns): per-function Stage 2 IR opt,
        // optional `verify_ir`, register allocation, optional `verify_alloc`, and — for compile-once
        // `StoreCdylib` modules where Step 8a/8b elision is a guaranteed no-op (`cannot_elide.fill(true)`)
        // — fused L1-hot x64 emission with immediate `IrFunc`/`AllocResult` deallocation!
        let fuse_emit_5c = module.target == module::X64Target::StoreCdylib
            && !capture_cache
            && layout.pgo_gen.is_none();
        // Sort ascending by SSA value count so `.pop()` pops the largest functions FIRST (LPT).
        let mut order_5c: Vec<(u32, u32)> = irs
            .iter()
            .enumerate()
            .map(|(bi, ir)| {
                (
                    ir.val_tys.len().min(u32::MAX as usize) as u32,
                    u32::MAX - bi as u32,
                )
            })
            .collect();
        super::super::sort::sort_u32_pairs(&mut order_5c);
        let mut ir_opts: Vec<Option<IrFunc>> = irs.into_iter().map(Some).collect();
        let mut queue_vec: Vec<(usize, IrFunc)> = Vec::with_capacity(order_5c.len());
        for (_, rev_bi) in order_5c {
            let bi = (u32::MAX - rev_bi) as usize;
            queue_vec.push((bi, ir_opts[bi].take().unwrap()));
        }
        let work_queue: Mutex<Vec<(usize, IrFunc)>> = Mutex::new(queue_vec);
        let failed = AtomicBool::new(false);
        let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
        type Phase5cItem = (usize, IrFunc, AllocResult, Option<opt::FnElideInput>);
        let worker_allocs: Mutex<Vec<Vec<Phase5cItem>>> = Mutex::new(Vec::with_capacity(n_workers));
        let worker_fused_asms: Mutex<Vec<Vec<(usize, Asm)>>> =
            Mutex::new(Vec::with_capacity(n_workers));
        let want_elide_in = opts.opt && !fuse_emit_5c;
        let run_5c = || {
            let mut local_out: Vec<Phase5cItem> = Vec::new();
            let mut local_asms: Vec<(usize, Asm)> = Vec::new();
            let mut local_batch: Vec<(usize, IrFunc)> = Vec::with_capacity(16);
            let mut scratch = opt::Stage2Scratch::default();
            let mut ra_scratch = RegallocScratch::default();
            let mut loc_ssa = 0u64;
            let mut loc_ra = 0u64;
            let mut loc_em = 0u64;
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
                    type Phase5cStepOut = (
                        Option<Asm>,
                        Option<(AllocResult, Option<opt::FnElideInput>)>,
                    );
                    let step_res: Result<Phase5cStepOut, String> = (|| {
                        if let Some(ref eff) = effects {
                            let ts = Instant::now();
                            opt::optimize_func_stage2_with_pgo(
                                &mut ir,
                                &module,
                                eff,
                                opts.spectre_mitigations,
                                optimize_for_size,
                                layout.consume_fuel,
                                opts.effective_pgo_profile(),
                                bi as u32,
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
                        let alloc = allocate_with_config_pgo_and_scratch(
                            &ir,
                            alloc_cfg,
                            opts.effective_pgo_profile(),
                            Some(&budget),
                            &mut ra_scratch,
                        )?;
                        loc_ra = loc_ra.saturating_add(tr.elapsed().as_nanos() as u64);
                        if opts.verify {
                            verify_alloc_with_config(&ir, &alloc, alloc_cfg)?;
                        }
                        if fuse_emit_5c {
                            ir.needs_stack_check = true;
                            ir.elided_callee_stack_bytes = 0;
                            let te = Instant::now();
                            let asm = lower_ir_to_x64_with_outline(
                                &ir,
                                &alloc,
                                &module,
                                &layout,
                                &ro,
                                opts.isa,
                                None,
                                Some(&budget),
                                outline.function(bi).map(|f| (f, first_outline_helper)),
                                plan.and_then(|p| p.function(bi)),
                                capture_blocks,
                                optimize_for_size,
                            )?;
                            loc_em = loc_em.saturating_add(te.elapsed().as_nanos() as u64);
                            Ok((Some(asm), None))
                        } else {
                            let elide_in = if want_elide_in {
                                opt::try_compute_fn_elide_input(&ir, &alloc, n_imports, n_defs)
                            } else {
                                None
                            };
                            Ok((None, Some((alloc, elide_in))))
                        }
                    })();
                    match step_res {
                        Ok((Some(asm), _)) => local_asms.push((bi, asm)),
                        Ok((_, Some((alloc, elide_in)))) => {
                            local_out.push((bi, ir, alloc, elide_in));
                        }
                        Ok((None, None)) => unreachable!(),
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
            if fuse_emit_5c {
                ns_emit.fetch_add(loc_em, Ordering::Relaxed);
                worker_fused_asms
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .push(local_asms);
            } else {
                worker_allocs
                    .lock()
                    .unwrap_or_else(|g| g.into_inner())
                    .push(local_out);
            }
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
        if fuse_emit_5c {
            for batch in worker_fused_asms
                .into_inner()
                .unwrap_or_else(|g| g.into_inner())
            {
                for (bi, asm) in batch {
                    compiled[bi] = Some(asm);
                }
            }
            if n_defs >= 256 {
                deferred_extra_drop = Some((pre_inline_callees, effects));
            }
        } else {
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
            if !own_effects_vec.is_empty() {
                for (bi, own_eff) in own_effects_vec.iter_mut().enumerate() {
                    opt::append_post_stage2_direct_callees(&irs[bi], &mut own_eff.direct_callees);
                }
            }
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

            // Finalize live `WTPGO2` conditional-branch edge counters right before lowering so
            // recorded `(func_bi, src_bb, dst_bb)` triples match post-Stage-2 CFG block IDs 1:1.
            if let Some(ref pgo_init) = layout.pgo_gen {
                let max_edges =
                    crate::pgo::max_pgo_gen_edges_for(pgo_init.n_defs, pgo_init.n_ci_sites)
                        .map_err(X64CompileError::AdmissionRejected)?;
                let (edges_meta, func_cond_edges) = opt::assign_pgo_v2_edges(&irs, max_edges);
                let n_edges = u32::try_from(edges_meta.len()).map_err(|_| {
                    X64CompileError::Failed("x64: WTPGO2 edge count exceeds u32".into())
                })?;
                let edge_meta_ro_off = if !edges_meta.is_empty() {
                    let pad = (4 - (image.rodata.len() & 3)) & 3;
                    let extra = pad + edges_meta.len() * 12;
                    budget
                        .charge_rodata(extra)
                        .map_err(X64CompileError::Failed)?;
                    image.rodata.resize(image.rodata.len() + pad, 0);
                    let off = u32::try_from(image.rodata.len()).map_err(|_| {
                        X64CompileError::Failed("x64: .rodata offset exceeds u32".into())
                    })?;
                    for &(fbi, sbb, dbb) in &edges_meta {
                        image.rodata.extend_from_slice(&fbi.to_le_bytes());
                        image.rodata.extend_from_slice(&sbb.to_le_bytes());
                        image.rodata.extend_from_slice(&dbb.to_le_bytes());
                    }
                    off
                } else {
                    0
                };
                layout
                    .finalize_pgo_v2_edges(n_edges, edge_meta_ro_off, func_cond_edges)
                    .map_err(X64CompileError::AdmissionRejected)?;
                if let Some(ref tables) = pgo_tables {
                    match opts.target {
                        module::X64Target::Cdylib => {
                            image.export_asms = crate::x64::runtime::emit_all_exports(
                                &module, &layout, &ro, tables, opts.isa, opts.hooks,
                            )
                            .map_err(X64CompileError::Failed)?;
                        }
                        module::X64Target::StandaloneExec => {
                            image.export_asms = vec![
                                crate::x64::standalone_rt::emit_standalone_entry(
                                    &module, &layout, &ro, tables, opts.isa, opts.hooks,
                                )
                                .map_err(X64CompileError::Failed)?,
                            ];
                        }
                        module::X64Target::StoreCdylib => {}
                    }
                }
            }

            // Phase 5e (parallel, LPT-ordered): x86-64 machine code lowering fused with L1-hot
            // incremental metadata hashing when capturing `IncCacheData`.
            let mut order_5e: Vec<(u32, u32)> = (0..n_defs)
                .map(|i| {
                    (
                        u32::MAX - irs[i].val_tys.len().min(u32::MAX as usize) as u32,
                        i as u32,
                    )
                })
                .collect();
            super::super::sort::sort_u32_pairs(&mut order_5e);
            let next_pos = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
            type MetaSnap = (Vec<(u32, u32, u32)>, [u8; 32], [u8; 32], u32);
            type EmitWorkerBatch = Vec<(usize, Asm, Option<MetaSnap>)>;
            let worker_results: Mutex<Vec<EmitWorkerBatch>> =
                Mutex::new(Vec::with_capacity(n_workers));
            let fn_can_trap_ref = fn_can_trap.as_deref();
            let lower_fn_can_trap = if layout.consume_fuel {
                None
            } else {
                fn_can_trap_ref
            };
            let want_meta_snap = inc_ctx.is_some()
                && inline_track.is_some()
                && effects.is_some()
                && fn_can_trap.is_some();
            let eff_ref = effects.as_ref();
            let ctx_flags_ref = ctx_switch_flags_cold.as_deref();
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
                    let bi = order_5e[pos].1 as usize;
                    let te = Instant::now();
                    let res = lower_ir_to_x64_with_outline(
                        &irs[bi],
                        &allocs[bi],
                        &module,
                        &layout,
                        &ro,
                        opts.isa,
                        lower_fn_can_trap,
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
                                    let callee_effects_hash =
                                        inc_cache::hash_callee_effects_with_ctx(
                                            &own_ref[bi].direct_callees,
                                            eff,
                                            ctx_flags_ref,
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
                    let (ctx_local_flags, tail_callees) = if bi < cold_ctx_info.len() {
                        let (fl, tcs) = std::mem::take(&mut cold_ctx_info[bi]);
                        (fl, inc_cache::CachedSlice::Owned(tcs))
                    } else {
                        (0u8, inc_cache::CachedSlice::empty())
                    };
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
                    cached_funcs.push(inc_cache::CachedFn {
                        raw_body_hash: body_hashes[bi],
                        was_inlinable: track.was_inlinable[bi],
                        ctx_local_flags,
                        pre_inline_callees: inc_cache::CachedSlice::Owned(std::mem::take(
                            &mut pre_inline_callees[bi],
                        )),
                        inlined_callees: inc_cache::CachedSlice::Owned(std::mem::take(
                            &mut track.inlined_callees[bi],
                        )),
                        inline_added_insts: track.added_insts[bi],
                        writes_mem: own_eff.writes_mem,
                        grows_mem: own_eff.grows_mem,
                        writes_all_globals: own_eff.writes_all_globals,
                        written_globals: inc_cache::CachedSlice::Owned(own_eff.written_globals),
                        writes_all_tables: own_eff.writes_all_tables,
                        written_tables: own_eff.written_tables,
                        writes_gc: own_eff.writes_gc,
                        allocs_gc: own_eff.allocs_gc,
                        direct_callees: inc_cache::CachedSlice::Owned(own_eff.direct_callees),
                        own_stack_bytes: elide_in.own_stack_bytes,
                        local_may_trap: elide_in.local_may_trap,
                        calls_import_or_indirect: elide_in.calls_import_or_indirect,
                        max_helper_bytes: elide_in.max_helper_bytes,
                        direct_def_callees: inc_cache::CachedSlice::Owned(
                            elide_in.direct_def_callees,
                        ),
                        tail_callees,
                        callee_effects_hash,
                        needs_stack_check: irs[bi].needs_stack_check,
                        elided_callee_stack_bytes: irs[bi].elided_callee_stack_bytes,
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
                }
                if let (Some(sh), Some((topo_bu, in_cyc))) =
                    (shell_hash_opt, cold_topo_cycle.take())
                    && admit_summaries.len() == n_defs
                {
                    // Assemble `X64ValIndexData` off the critical path in the background save thread!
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
                    pools: inc_cache::IncCachePools::default(),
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
    }
    check_dl()?;

    // 6. Deterministic merge & ELF64 linking (zero-copy directly from `Arc<IncCacheData>` when
    //    present, overlapped with best-effort incremental cache write and background deallocation).
    let t_link = Instant::now();
    let link_cache: Option<std::sync::Arc<inc_cache::IncCacheData>> = new_inc_cache.take();
    let mut save_val_idx = new_val_index.take();
    let mut save_deferred_vidx = deferred_val_index.take();
    let bg_extra_drop = deferred_extra_drop.take();
    if let Some(sess) = session {
        sess.set_last_reused_funcs(inc_reused_count);
        if let Some(ref data_arc) = link_cache {
            let compacted = inc_cache::IncCacheData::compact_for_session(data_arc);
            sess.put_inc(compacted.abi_hash, compacted);
        }
        if let Some(ref vidx) = save_val_idx {
            sess.put_vidx(vidx.shell_hash, std::sync::Arc::new(vidx.clone()));
        } else if let Some((sh, abi_h, topo_bu, in_cyc, sums, bhs)) = save_deferred_vidx.take() {
            let mut vidx = inc_cache::X64ValIndexData {
                shell_hash: sh,
                abi_hash: abi_h,
                topo_bottom_up: topo_bu,
                in_cycle: in_cyc,
                bodies: Vec::with_capacity(sums.len()),
                dyn_table_ops: Vec::new(),
                g_reads: Vec::new(),
                g_writes: Vec::new(),
                ci_pairs: Vec::new(),
            };
            for (a, &bh) in sums.into_iter().zip(bhs.iter()) {
                vidx.push_from_summary(a, bh);
            }
            if opts.inc_cache_dir.is_some() {
                save_val_idx = Some(vidx.clone());
            }
            sess.put_vidx(sh, std::sync::Arc::new(vidx));
        }
    }
    let (retained, validated) = if tiering.is_some() {
        (Some(validated), None)
    } else {
        (None, Some(validated))
    };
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
                                    let mut vidx = inc_cache::X64ValIndexData {
                                        shell_hash: sh,
                                        abi_hash: abi_h,
                                        topo_bottom_up: topo_bu,
                                        in_cycle: in_cyc,
                                        bodies: Vec::with_capacity(sums.len()),
                                        dyn_table_ops: Vec::new(),
                                        g_reads: Vec::new(),
                                        g_writes: Vec::new(),
                                        ci_pairs: Vec::new(),
                                    };
                                    for (a, &bh) in sums.into_iter().zip(bhs.iter()) {
                                        vidx.push_from_summary(a, bh);
                                    }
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

    let shared_rodata_len = image.rodata.len();
    let mut targets = None;
    let (img, text_len, guest_text_len, rodata_len) = image.link(
        compiled,
        link_cache,
        &layout,
        &module,
        opts,
        defined_order,
        outline,
        startup,
        &fn_wasm_body_offs,
        &budget,
        n_workers,
        optimize_for_size,
        tiering.is_some().then_some(&mut targets),
    )?;
    let d_link = t_link.elapsed();

    if std::env::var_os("WTIME_AOT_TIMINGS").is_some_and(|v| v == "1") {
        let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        if use_direct {
            eprintln!(
                "wtime-aot x64 timings: validate={:.2}ms admit={:.2}ms compile={:.2}ms link={:.2}ms total={total_ms:.2}ms (fns={n_defs} workers={n_workers} text={text_len}B guest_text={guest_text_len}B rodata={rodata_len}B)",
                d_validate.as_secs_f64() * 1000.0,
                d_admit.as_secs_f64() * 1000.0,
                baseline_compile.as_secs_f64() * 1000.0,
                d_link.as_secs_f64() * 1000.0,
            );
        } else {
            if baseline {
                eprintln!(
                    "wtime-aot x64 baseline: using regular pipeline for this module or configuration"
                );
            }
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
    }

    if let (Some(slot), Some(validated)) = (tiering, retained) {
        // Preserve the exact layout and shared constants used by the baseline.
        // Optimized bodies omit the dispatch prologue.
        let slots = layout.tier_slots.take().expect("counting baseline");
        *slot = Some(super::TieringPlan {
            cache: None,
            shared_rodata_len,
            validated,
            module,
            layout,
            slots,
            targets: targets.expect("baseline link targets"),
            ro,
            budget,
            config: alloc_cfg,
            opts: opts.clone(),
        });
    }
    Ok((img, save_done))
}
