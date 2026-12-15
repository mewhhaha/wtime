//! Per-function Stage 2 pass scheduling and scalar cleanup.

use super::cfg::{
    CfgCache, flatten_subst, rewrite_op_uses, rewrite_term_uses, split_short_circuit_branches,
    thread_short_circuit_joins,
};
use super::gvn::{
    OP_FLAG_BYTE_LOAD, OP_FLAG_BYTE_STORE, OP_FLAG_DIV_REM, OP_FLAG_F32_ARITH, OP_FLAG_F32_MEM,
    OP_FLAG_F64_ARITH, OP_FLAG_F64_LOAD, OP_FLAG_INT_STORE, OP_FLAG_SDIV, OP_FLAG_SELECT,
    OP_FLAG_SREM, OP_FLAG_UNCHECKED_MEM, OP_FLAG_V128_MEM, eval_gc_concrete_ref_test,
    run_dom_gvn_and_bce_with_scratch,
};
use super::inline::devirtualize_direct_indirect_calls_in_func;
use super::loop_control::{
    narrow_equality_filtered_loops, peel_boundary_clamped_loops, rotate_counted_loops,
    unroll_counted_loops_4x, unroll_small_constant_loops,
};
use super::loop_scalar::{
    fold_scaled_mem_addrs, forward_loop_carried_scaled_loads, lower_loop_magic_div_i32,
    optimize_sift_down_loops, run_licm_with_guarded_preheader, schedule_loop_block_list,
    schedule_loop_fp_chains, share_const_div_rem, split_live_ranges_for_regalloc,
    strength_reduce_loop_add_scaled,
};
use super::loop_vector::{
    vectorize_byte_blur3_loops, vectorize_byte_sum_loops, vectorize_f64_axpy_loops,
    vectorize_general_counted_loops, vectorize_pure_outer_loops,
};
use super::loop_versioning::{
    if_convert_two_ptr_merge_loops, version_checked_counted_loops, version_dynamic_counted_loops,
    version_host_ro_loops,
};
use super::slp::{
    narrow_checked_vector_loads, slp_fuse_byte_mask32, slp_fuse_f64x4, slp_fuse_v128_wide,
    slp_vectorize_f32_packs, slp_vectorize_f64x2, slp_vectorize_int,
};
use super::{
    HashMap, HashSet, ModuleEffects, PassResult, Res, Stage2Scratch, fx_map, fx_map_cap, fx_set,
    intern_v128_const,
};
use crate::x64::ir::{
    BlockId, CmpBranchKind, CmpOp, GcFieldLoadKind, Inst, IntBinOp, IrFunc, Op, OptIrScratch, Term,
    Ty, Val, ValRange, ValRefKind,
};
use crate::x64::module::{CompileBudget, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

/// Optimize an independent Store function without retaining module-wide IR.
/// Rotate before splitting branches so both GVN and loop analysis can use the
/// original dominator tree. Batch the remaining edits into one cleanup.
pub(in crate::x64) fn optimize_store_body(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    budget: &CompileBudget,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    let budget = Some(budget);
    let mut cfg = std::mem::take(&mut scratch.cfg);
    cfg.reset(true);
    cfg.prune(ir, budget)?;
    cfg.prune_nonempty_params(ir, budget)?;
    let gvn = run_gvn(ir, &mut cfg, module, effects, true, budget, scratch)?;
    if !gvn.changed_cfg
        && ir.blocks.len() <= 16_384
        && ir.blocks.iter().any(|b| b.is_loop_header)
        && rotate_counted_loops(ir, cfg.analysis(ir, budget)?, budget)?.0
    {
        cfg.invalidate_cfg();
    }
    if split_short_circuit_branches(ir) {
        cfg.invalidate_cfg();
    }
    fold_add_scaled(ir, scratch);
    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
    cfg.thread_empty_trampolines(ir);
    cfg.prune(ir, budget)?;
    scratch.cfg = cfg;
    Ok(())
}

/// Complete per-function Stage 2 IR optimization sequence (runs in parallel after inlining & effect analysis).
#[cfg(test)]
pub fn optimize_func_stage2(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    budget: Option<&CompileBudget>,
) -> Res<()> {
    let mut scratch = Stage2Scratch::default();
    optimize_func_stage2_with_scratch(ir, module, effects, budget, &mut scratch)
}

/// Complete per-function Stage 2 IR optimization sequence reusing worker-local `Stage2Scratch`.
#[cfg(test)]
pub fn optimize_func_stage2_with_scratch(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    optimize_func_stage2_with_options(ir, module, effects, false, budget, scratch)
}

/// Complete per-function Stage 2 IR optimization sequence with explicit Spectre hardening control.
///
/// When `spectre_mitigations` is `true`, bounds-check elimination, unchecked scaled loads/stores,
/// and unchecked vectorized/versioned loops are disabled so every linear-memory access lowers
/// through an explicit bounds check + branchless index clamp, while all Spectre-safe SSA
/// optimizations (inlining, CFG cleanup, diamond `CmpSelect`, LICM, pure/global GVN, constant-trip
/// unrolling, magic-constant division, and `AddScaled`) remain active.
pub fn optimize_func_stage2_with_options(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    spectre_mitigations: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    optimize_func_stage2_with_size(
        ir,
        module,
        effects,
        spectre_mitigations,
        false,
        budget,
        scratch,
    )
}

pub fn optimize_func_stage2_with_size(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    spectre_mitigations: bool,
    optimize_for_size: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    optimize_func_stage2_with_fuel(
        ir,
        module,
        effects,
        spectre_mitigations,
        optimize_for_size,
        false,
        budget,
        scratch,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn optimize_func_stage2_with_fuel(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    spectre_mitigations: bool,
    optimize_for_size: bool,
    consume_fuel: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    optimize_func_stage2_with_pgo(
        ir,
        module,
        effects,
        spectre_mitigations,
        optimize_for_size,
        consume_fuel,
        None,
        0,
        budget,
        scratch,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn optimize_func_stage2_with_pgo(
    ir: &mut IrFunc,
    module: &X64Module,
    effects: &ModuleEffects,
    spectre_mitigations: bool,
    optimize_for_size: bool,
    consume_fuel: bool,
    pgo: Option<&crate::pgo::PgoProfile>,
    func_bi: u32,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<()> {
    let allow_bce = !spectre_mitigations;
    // When a WTPGO2 edge profile is present for `func_bi` and every loop header in `ir` is
    // profiled as cold (<2% of hottest edge / 0 hits), suppress speculative loop expansion.
    let all_loops_cold_by_edges = pgo.is_some_and(|p| {
        if !p.has_func_edges(func_bi) {
            return false;
        }
        let mut saw_loop = false;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            if bb.is_loop_header {
                saw_loop = true;
                if !p.is_cold_edge_site(func_bi, bi as u32) {
                    return false;
                }
            }
        }
        saw_loop
    });
    // Giant functions (e.g. bundled JS module initializers / mega-dispatchers with >16k blocks)
    // are cold/once-executed control flow where per-loop expansion, SLP packing, and live-range
    // splitting add super-linear compile latency for negligible runtime gain.
    const HUGE_FN_OPT_BLOCKS: usize = 16_384;
    let huge_fn = ir.blocks.len() > HUGE_FN_OPT_BLOCKS;
    let expand_loops = !optimize_for_size && !all_loops_cold_by_edges && !huge_fn;
    // When native fuel metering is enabled, preserve IR loop headers instead of collapsing loops
    // into opaque native loop super-ops so every backedge charges fuel deterministically.
    let allow_loop_superops = expand_loops && allow_bce && !consume_fuel;
    let pack_slp = allow_bce && !optimize_for_size && !huge_fn;
    // Keep CFG analysis separate from the GVN and instruction scratch borrows.
    let mut cfg = std::mem::take(&mut scratch.cfg);

    let res = (|| -> Res<()> {
        // 1. Compact any jump chains left by inlining and prune redundant/dead block params FIRST.
        //    When `ir.early_pruned != 0` (inlining did not touch this function), Phase 5a already
        //    compacted the CFG and pruned dead/redundant block params to fixed-point!
        let early_state = ir.early_pruned;
        if early_state != 0
            && let Some(budget) = budget
        {
            budget.check_deadline()?;
        }
        cfg.reset(early_state == 0);
        cfg.prune(ir, budget)?;
        if ir.blocks.len() == 1 {
            let euclid_changed = fold_euclidean_pow2_rem(ir, scratch);
            let pre_arr = lower_small_const_array_news(ir, module)?;
            let pre_sra =
                scalar_replace_non_escaping_gc(ir, module, budget, &mut cfg, &mut scratch.opt_ir)?;
            let pre_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
            let gvn = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
            let arr_fixed_changed = pre_arr || lower_small_const_array_news(ir, module)?;
            let post_sra =
                scalar_replace_non_escaping_gc(ir, module, budget, &mut cfg, &mut scratch.opt_ir)?;
            let post_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
            let sra_changed = pre_sra || pre_devirt || post_sra || post_devirt;
            let op_flags = scratch.op_flags;
            if euclid_changed
                || gvn.changed_ir
                || arr_fixed_changed
                || sra_changed
                || early_state != 2
            {
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
            if sra_changed {
                let gvn2 = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                if gvn2.changed_ir {
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                }
            }
            if pack_slp {
                let packed = pack_slp_loads(ir, &mut cfg, op_flags, module, budget)?;
                if packed {
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                }
                if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                    && (slp_fuse_f64x4(ir)
                        | slp_fuse_v128_wide(ir)
                        | slp_fuse_byte_mask32(ir, module))
                {
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                }
            } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
            if fold_add_scaled(ir, scratch) {
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
            return Ok(());
        }
        if early_state == 0 {
            cfg.prune_params(ir, budget)?;
        }
        // 2. Convert trivial pure `if/else` diamonds into branchless `CmpSelect` and re-compact if any converted.
        let mut cfg_or_ir_mutated = early_state != 2;
        let mut post_init_ir_mut = false;
        if cfg.if_convert_diamonds(ir) {
            cfg_or_ir_mutated = true;
            let _ = fold_euclidean_pow2_rem(ir, scratch);
            cfg.prune(ir, budget)?;
            if ir.blocks.len() == 1 {
                let _ = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                let _ = lower_small_const_array_news(ir, module)?;
                let d_sra = scalar_replace_non_escaping_gc(
                    ir,
                    module,
                    budget,
                    &mut cfg,
                    &mut scratch.opt_ir,
                )?;
                let d_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
                let op_flags = scratch.op_flags;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                if d_sra || d_devirt {
                    let gvn2 = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                    if gvn2.changed_ir {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    }
                }
                if pack_slp {
                    let packed = pack_slp_loads(ir, &mut cfg, op_flags, module, budget)?;
                    if packed {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    }
                    if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                        && (slp_fuse_f64x4(ir)
                            | slp_fuse_v128_wide(ir)
                            | slp_fuse_byte_mask32(ir, module))
                    {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    }
                } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                }
                return Ok(());
            }
            cfg.prune_params(ir, budget)?;
        } else if fold_euclidean_pow2_rem(ir, scratch) {
            cfg_or_ir_mutated = true;
            post_init_ir_mut = true;
        }
        // 3. LICM (only when natural loops exist) + Dominator GVN/BCE/Store-to-Load + peephole/DCE.
        let mut has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        if has_loops
            && run_licm_with_guarded_preheader(
                ir,
                cfg.analysis(ir, budget)?,
                module,
                effects,
                expand_loops,
                budget,
            )?
        {
            cfg.invalidate_cfg();
            cfg_or_ir_mutated = true;
            cfg.prune(ir, budget)?;
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        let pre_arr = lower_small_const_array_news(ir, module)?;
        let pre_sra =
            scalar_replace_non_escaping_gc(ir, module, budget, &mut cfg, &mut scratch.opt_ir)?;
        let pre_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
        let gvn = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
        let arr_fixed_changed = pre_arr || lower_small_const_array_news(ir, module)?;
        let post_sra =
            scalar_replace_non_escaping_gc(ir, module, budget, &mut cfg, &mut scratch.opt_ir)?;
        let post_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
        let sra_changed = pre_sra || pre_devirt || post_sra || post_devirt;
        let mut op_flags = scratch.op_flags;
        let split_sc = split_short_circuit_branches(ir);
        if split_sc {
            cfg.invalidate_cfg();
        }
        if cfg_or_ir_mutated || gvn.changed_ir || arr_fixed_changed || sra_changed || split_sc {
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
        }
        let mut folded_branch = gvn.changed_cfg;
        if sra_changed {
            let gvn2 = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
            op_flags |= scratch.op_flags;
            folded_branch |= gvn2.changed_cfg;
            if gvn2.changed_ir {
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
        }
        let cfg_rebuilt = cfg.prune(ir, budget)?;
        if cfg_rebuilt {
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        // 4. Prune redundant/dead phis (and dead cross-block vals if CFG rebuilt) exposed by GVN/branch folding.
        if cfg_rebuilt
            || ((post_init_ir_mut
                || gvn.changed_ir
                || arr_fixed_changed
                || sra_changed
                || split_sc)
                && ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()))
        {
            cfg.prune_params(ir, budget)?;
        }
        // Re-run trivial & paired-store diamond if-conversion when GVN folded branches
        // (e.g. eliminated inner bounds checks exposing branchless `CmpSelect` + `Store` diamonds).
        if folded_branch && cfg.if_convert_diamonds(ir) {
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            cfg.prune(ir, budget)?;
            cfg.prune_nonempty_params(ir, budget)?;
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        // When post-inlining constant reduction turned a trapping `Div`/`Rem` into a pure `BinImm`,
        // convert exposed Euclidean wrap diamonds (`if r < 0 { r + 2^k } else { r }` -> `v & (2^k - 1)`)
        // and re-run LICM so invariant wrapped indices hoist out of inner loops (zero cost when no div reduced).
        if scratch.reduced_div_rem {
            let mut post_div_mut = cfg.if_convert_diamonds(ir);
            post_div_mut |= fold_euclidean_pow2_rem(ir, scratch);
            if post_div_mut {
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
                has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
            }
            if has_loops
                && run_licm_with_guarded_preheader(
                    ir,
                    cfg.analysis(ir, budget)?,
                    module,
                    effects,
                    expand_loops,
                    budget,
                )?
            {
                cfg.invalidate_cfg();
                cfg.prune(ir, budget)?;
                has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
            }
        }
        // 5-7. Loop-only passes (BCE versioning, loop rotation, constant-trip unrolling, boundary-clamp peeling, SIMD):
        //      skip completely on acyclic functions, and gate specialty passes in O(1) via `op_flags`!
        let mut non_wrap_scaled: HashSet<Val> = fx_set();
        let mut trampolines_clean = false;
        if has_loops {
            let mut versioned_diamond = false;
            let mut versioned_slow_addrs: HashSet<Val> = fx_set();
            if allow_bce
                && (op_flags & OP_FLAG_UNCHECKED_MEM) != 0
                && expand_loops
                && version_checked_counted_loops(
                    ir,
                    cfg.analysis(ir, budget)?,
                    module,
                    budget,
                    &mut non_wrap_scaled,
                    &mut versioned_diamond,
                    &mut versioned_slow_addrs,
                )?
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
                // Re-run DOM-GVN + load forwarding only when a multi-block (>= 3) diamond loop was
                // versioned so loads across pure read-only diamonds (e.g. `heapsort` sift_down) forward!
                if versioned_diamond {
                    let gvn_after_ver =
                        run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                    if gvn_after_ver.changed_ir {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                        cfg.prune(ir, budget)?;
                    }
                }
            }
            if expand_loops {
                let (rotated, rot_need_opt, rot_need_pp) =
                    rotate_counted_loops(ir, cfg.analysis(ir, budget)?, budget)?;
                if rotated {
                    cfg.invalidate_cfg();
                    if rot_need_opt {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    }
                    cfg.prune(ir, budget)?;
                    if rot_need_pp {
                        cfg.prune_nonempty_params(ir, budget)?;
                    }
                }
            }
            if expand_loops && if_convert_two_ptr_merge_loops(ir, cfg.analysis(ir, budget)?) {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            // Full unrolling for tiny innermost constant-trip counted loops (`1..=4` iterations),
            // running up to 2 rounds so nested 3x3 stencil loops (e.g. `dy in -1..2 { dx in -1..2 }`)
            // collapse completely into straight-line code with dead center/guard checks folded away.
            for round in 0..if expand_loops { 2 } else { 0 } {
                let max_body = if round == 0 { 44 } else { 96 };
                if !unroll_small_constant_loops(ir, cfg.analysis(ir, budget)?, max_body) {
                    break;
                }
                cfg.invalidate_cfg();
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
                let gvn = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                op_flags |= scratch.op_flags;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                let mut u_mut = gvn.changed_ir;
                if ir.uses_gc {
                    let u_sra = scalar_replace_non_escaping_gc(
                        ir,
                        module,
                        budget,
                        &mut cfg,
                        &mut scratch.opt_ir,
                    )?;
                    let u_devirt = devirtualize_direct_indirect_calls_in_func(ir, module)? > 0;
                    if u_sra || u_devirt {
                        cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                        let gvn_u =
                            run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                        if gvn_u.changed_ir {
                            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                        }
                        u_mut = true;
                    }
                } else if devirtualize_direct_indirect_calls_in_func(ir, module)? > 0 {
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    u_mut = true;
                }
                if u_mut {
                    cfg.prune(ir, budget)?;
                    cfg.prune_nonempty_params(ir, budget)?;
                }
                if round == 0 && ir.blocks.iter().any(|b| b.is_loop_header) {
                    if run_licm_with_guarded_preheader(
                        ir,
                        cfg.analysis(ir, budget)?,
                        module,
                        effects,
                        expand_loops,
                        budget,
                    )? {
                        cfg.invalidate_cfg();
                        cfg.prune(ir, budget)?;
                    }
                    let (rotated, rot_need_opt, rot_need_pp) =
                        rotate_counted_loops(ir, cfg.analysis(ir, budget)?, budget)?;
                    if rotated {
                        cfg.invalidate_cfg();
                        if rot_need_opt {
                            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                        }
                        cfg.prune(ir, budget)?;
                        if rot_need_pp {
                            cfg.prune_nonempty_params(ir, budget)?;
                        }
                    }
                } else if ir.blocks.iter().any(|b| b.is_loop_header)
                    && run_licm_with_guarded_preheader(
                        ir,
                        cfg.analysis(ir, budget)?,
                        module,
                        effects,
                        expand_loops,
                        budget,
                    )?
                {
                    cfg.invalidate_cfg();
                    cfg.prune(ir, budget)?;
                }
            }
            if expand_loops && narrow_equality_filtered_loops(ir, cfg.analysis(ir, budget)?) {
                cfg.invalidate_cfg();
                op_flags |= OP_FLAG_SELECT;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if expand_loops
                && allow_bce
                && (op_flags & OP_FLAG_SELECT) != 0
                && peel_boundary_clamped_loops(ir, module)
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if allow_loop_superops
                && (op_flags & (OP_FLAG_BYTE_LOAD | OP_FLAG_BYTE_STORE))
                    == (OP_FLAG_BYTE_LOAD | OP_FLAG_BYTE_STORE)
                && vectorize_byte_blur3_loops(ir, module)
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if allow_loop_superops
                && (op_flags & OP_FLAG_BYTE_LOAD) != 0
                && vectorize_byte_sum_loops(ir, module)
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if allow_loop_superops
                && (op_flags & OP_FLAG_F64_LOAD) != 0
                && vectorize_f64_axpy_loops(ir, cfg.analysis(ir, budget)?, module)
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if allow_loop_superops
                && vectorize_general_counted_loops(ir, cfg.analysis(ir, budget)?, module)
            {
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if allow_loop_superops {
                if cfg.thread_empty_trampolines(ir) {
                    cfg.prune(ir, budget)?;
                }
                trampolines_clean = true;
                if (op_flags & OP_FLAG_F32_ARITH) != 0
                    && vectorize_pure_outer_loops(ir, cfg.analysis(ir, budget)?)?
                {
                    trampolines_clean = false;
                    cfg.invalidate_cfg();
                    cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                    cfg.prune(ir, budget)?;
                    cfg.prune_nonempty_params(ir, budget)?;
                }
            }
            if allow_bce
                && (op_flags & OP_FLAG_UNCHECKED_MEM) != 0
                && expand_loops
                && version_dynamic_counted_loops(
                    ir,
                    cfg.analysis(ir, budget)?,
                    module,
                    budget,
                    &mut non_wrap_scaled,
                    &versioned_slow_addrs,
                )?
            {
                trampolines_clean = false;
                cfg.invalidate_cfg();
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            let unroll = if expand_loops && allow_bce {
                unroll_counted_loops_4x(ir, cfg.analysis(ir, budget)?)?
            } else {
                Default::default()
            };
            if unroll.changed_cfg {
                trampolines_clean = false;
                cfg.invalidate_cfg();
            }
            if unroll.changed_ir {
                trampolines_clean = false;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
                let _ = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
            }
            if (op_flags & OP_FLAG_DIV_REM) != 0
                && lower_loop_magic_div_i32(ir, cfg.analysis(ir, budget)?)
            {
                trampolines_clean = false;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                if run_licm_with_guarded_preheader(
                    ir,
                    cfg.analysis(ir, budget)?,
                    module,
                    effects,
                    expand_loops,
                    budget,
                )? {
                    cfg.invalidate_cfg();
                    cfg.prune(ir, budget)?;
                }
                let _ = run_gvn(ir, &mut cfg, module, effects, allow_bce, budget, scratch)?;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
        }
        if pack_slp {
            let packed = pack_slp_loads(ir, &mut cfg, op_flags, module, budget)?;
            if packed {
                trampolines_clean = false;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
                cfg.prune(ir, budget)?;
                cfg.prune_nonempty_params(ir, budget)?;
            }
            if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                && (slp_fuse_f64x4(ir) | slp_fuse_v128_wide(ir) | slp_fuse_byte_mask32(ir, module))
            {
                trampolines_clean = false;
                cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            }
        } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
            trampolines_clean = false;
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
        }
        let scaled_folded =
            allow_bce && !module.memory64 && fold_scaled_mem_addrs(ir, &non_wrap_scaled);
        let mut late_folded = scaled_folded;
        if (op_flags & (OP_FLAG_SDIV | OP_FLAG_SREM)) == (OP_FLAG_SDIV | OP_FLAG_SREM)
            && share_const_div_rem(ir, cfg.analysis(ir, budget)?)
        {
            late_folded = true;
        }
        if scaled_folded {
            let forwarded =
                forward_loop_carried_scaled_loads(ir, cfg.analysis(ir, budget)?, module);
            if forwarded.changed_cfg {
                trampolines_clean = false;
                cfg.invalidate_cfg();
                cfg.prune(ir, budget)?;
            }
            late_folded |= forwarded.changed_ir;
        }
        if fold_add_scaled(ir, scratch) {
            late_folded = true;
            if strength_reduce_loop_add_scaled(ir, cfg.analysis(ir, budget)?)? {
                late_folded = true;
            }
        }
        if late_folded {
            trampolines_clean = false;
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
        }
        let has_host_reads = !module.extra_memories.is_empty()
            && ir.blocks.iter().flat_map(|bb| &bb.insts).any(|ins| {
                matches!(ins.op, Op::LoadMem { mem, .. } if mem != 0
                    && module.extra_memories[mem as usize - 1].host_ro)
            });
        if has_host_reads && thread_short_circuit_joins(ir)? {
            trampolines_clean = false;
            cfg.invalidate_cfg();
            cfg.prune(ir, budget)?;
            cfg.prune_params(ir, budget)?;
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
        }
        if allow_bce
            && expand_loops
            && has_host_reads
            && version_host_ro_loops(ir, cfg.analysis(ir, budget)?, module, budget)?
        {
            trampolines_clean = false;
            cfg.invalidate_cfg();
            cfg.prune(ir, budget)?;
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            cfg.prune(ir, budget)?;
        }
        if !trampolines_clean && cfg.thread_empty_trampolines(ir) {
            cfg.prune(ir, budget)?;
        }
        if expand_loops
            && scaled_folded
            && optimize_sift_down_loops(ir, cfg.analysis(ir, budget)?, module)?
        {
            cfg.invalidate_cfg();
            cfg.optimize_ir(ir, budget, &mut scratch.opt_ir)?;
            cfg.prune(ir, budget)?;
        }
        if (op_flags & (OP_FLAG_F32_ARITH | OP_FLAG_F64_ARITH)) != 0 {
            let _ = schedule_loop_fp_chains(ir, cfg.analysis(ir, budget)?);
        }
        if expand_loops {
            let _ = schedule_loop_block_list(ir, cfg.analysis(ir, budget)?);
        }
        if ir.uses_gc {
            ir.recompute_val_ref_kinds(module);
        }
        if !huge_fn {
            let _ = split_live_ranges_for_regalloc(ir, cfg.analysis(ir, budget)?, budget)?;
        }
        Ok(())
    })();

    #[cfg(debug_assertions)]
    if res.is_ok() {
        cfg.check_analysis(ir);
    }
    if res.is_err() {
        cfg.invalidate_cfg();
    }
    scratch.cfg = cfg;
    if res.is_ok() && ir.uses_gc {
        ir.recompute_val_ref_kinds(module);
    }
    res
}

fn run_gvn(
    ir: &mut IrFunc,
    cfg: &mut CfgCache,
    module: &X64Module,
    effects: &ModuleEffects,
    allow_bce: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<PassResult> {
    let result = run_dom_gvn_and_bce_with_scratch(
        ir,
        cfg.analysis(ir, budget)?,
        module,
        effects,
        allow_bce,
        budget,
        scratch,
    )?;
    if result.changed_cfg {
        cfg.invalidate_cfg();
    }
    Ok(result)
}

fn pack_slp_loads(
    ir: &mut IrFunc,
    cfg: &mut CfgCache,
    op_flags: u16,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    let mut packed = false;
    if (op_flags & OP_FLAG_F64_LOAD) != 0 {
        let result = slp_vectorize_f64x2(ir, cfg.analysis(ir, budget)?);
        if result.changed_cfg {
            cfg.invalidate_cfg();
        }
        packed = result.changed_ir;
    }
    if (op_flags & OP_FLAG_F32_MEM) != 0 {
        packed |= slp_vectorize_f32_packs(ir);
    }
    packed |= (op_flags & OP_FLAG_V128_MEM) != 0 && narrow_checked_vector_loads(ir);
    if (op_flags & OP_FLAG_INT_STORE) != 0 {
        packed |= slp_vectorize_int(ir, cfg.analysis(ir, budget)?, module);
    }
    Ok(packed)
}

/// Rewrites small constant-length `Op::ArrayNew` / `Op::ArrayNewDefault` (`0..=8` elements)
/// into `Op::ArrayNewFixed`, replacing dynamic size math + `HELPER_GC_ARRAY_FILL_RAW` calls
/// (and their caller-saved register clobbers) with inline fixed bump-pointer allocation.
fn lower_small_const_array_news(ir: &mut IrFunc, module: &X64Module) -> Res<bool> {
    if !ir.uses_gc {
        return Ok(false);
    }
    const MAX_INLINE_ARRAY_LEN: usize = 8;
    let mut const_i32 = vec![None::<i32>; ir.val_tys.len()];
    let mut has_candidate = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let (Some(r), Op::ConstI32(c)) = (inst.res, inst.op) {
                const_i32[r.0 as usize] = Some(c);
            } else if matches!(inst.op, Op::ArrayNew { .. } | Op::ArrayNewDefault { .. }) {
                has_candidate = true;
            }
        }
    }
    if !has_candidate {
        return Ok(false);
    }
    let mut changed = false;
    for bi in 0..ir.blocks.len() {
        let mut any_in_bb = false;
        for inst in &ir.blocks[bi].insts {
            let len_v = match inst.op {
                Op::ArrayNew { len, .. } | Op::ArrayNewDefault { len, .. } => len,
                _ => continue,
            };
            if let Some(n) = const_i32.get(len_v.0 as usize).copied().flatten()
                && n >= 0
                && (n as usize) <= MAX_INLINE_ARRAY_LEN
            {
                any_in_bb = true;
                break;
            }
        }
        if !any_in_bb {
            continue;
        }
        let old_insts = std::mem::take(&mut ir.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(old_insts.len() + 4);
        for mut inst in old_insts {
            match inst.op {
                Op::ArrayNew { ty, init, len } => {
                    if let Some(n) = const_i32.get(len.0 as usize).copied().flatten()
                        && n >= 0
                        && (n as usize) <= MAX_INLINE_ARRAY_LEN
                        && ir.val_pool.len().saturating_add(n as usize) <= MAX_VAL_POOL_PER_FN
                    {
                        let count = n as usize;
                        let elems = if count == 0 {
                            ValRange::EMPTY
                        } else {
                            let buf = [init; MAX_INLINE_ARRAY_LEN];
                            ir.push_pool(&buf[..count])?
                        };
                        inst.op = Op::ArrayNewFixed { ty, elems };
                        changed = true;
                    }
                    new_insts.push(inst);
                }
                Op::ArrayNewDefault { ty, len } => {
                    if let Some(n) = const_i32.get(len.0 as usize).copied().flatten()
                        && n >= 0
                        && (n as usize) <= MAX_INLINE_ARRAY_LEN
                        && ir.val_pool.len().saturating_add(n as usize) <= MAX_VAL_POOL_PER_FN
                        && ir.val_tys.len() < MAX_IR_VALS_PER_FN
                        && let crate::x64::module::GcCompositeInfo::Array { elem, .. } =
                            module.gc_type(ty).composite
                    {
                        let count = n as usize;
                        if count == 0 {
                            inst.op = Op::ArrayNewFixed {
                                ty,
                                elems: ValRange::EMPTY,
                            };
                            changed = true;
                        } else {
                            let (z_ty, z_op) = match elem {
                                crate::x64::module::GcStorageKind::I8
                                | crate::x64::module::GcStorageKind::I16
                                | crate::x64::module::GcStorageKind::I32 => {
                                    (Ty::I32, Op::ConstI32(0))
                                }
                                crate::x64::module::GcStorageKind::I64
                                | crate::x64::module::GcStorageKind::GcRef
                                | crate::x64::module::GcStorageKind::ExternRef
                                | crate::x64::module::GcStorageKind::OtherRef => {
                                    (Ty::I64, Op::ConstI64(0))
                                }
                                crate::x64::module::GcStorageKind::F32 => {
                                    (Ty::F32, Op::ConstF32(0))
                                }
                                crate::x64::module::GcStorageKind::F64 => {
                                    (Ty::F64, Op::ConstF64(0))
                                }
                                crate::x64::module::GcStorageKind::V128 => {
                                    let idx = intern_v128_const(ir, [0u8; 16]);
                                    (Ty::V128, Op::ConstV128(idx))
                                }
                            };
                            let zv = ir.push_val(z_ty);
                            new_insts.push(Inst {
                                res: Some(zv),
                                op: z_op,
                            });
                            let buf = [zv; MAX_INLINE_ARRAY_LEN];
                            let elems = ir.push_pool(&buf[..count])?;
                            inst.op = Op::ArrayNewFixed { ty, elems };
                            changed = true;
                        }
                    }
                    new_insts.push(inst);
                }
                _ => new_insts.push(inst),
            }
        }
        ir.blocks[bi].insts = new_insts;
    }
    Ok(changed)
}

/// Scalar Replacement of Aggregates (SRA) for strictly non-escaping `Op::StructNew` and
/// `Op::StructNewDefault` allocations: replaces field reads with SSA values (preserving
/// exact packed `i8`/`i16` truncation/sign-extension) and eliminates the dead heap allocation.
fn scalar_replace_non_escaping_structs(ir: &mut IrFunc, module: &X64Module) -> bool {
    if !ir.uses_gc {
        return false;
    }
    const MAX_SRA_CANDIDATES: usize = 256;
    struct Cand {
        def_bb: usize,
        ty: u32,
        init_fields: Option<ValRange>,
        escaped: bool,
        has_set: bool,
        has_cross_block_use: bool,
    }
    let mut cands: HashMap<Val, Cand> = fx_map();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for inst in &bb.insts {
            if cands.len() >= MAX_SRA_CANDIDATES {
                break;
            }
            let Some(r) = inst.res else { continue };
            match inst.op {
                Op::StructNew { ty, fields } => {
                    cands.insert(
                        r,
                        Cand {
                            def_bb: bi,
                            ty,
                            init_fields: Some(fields),
                            escaped: false,
                            has_set: false,
                            has_cross_block_use: false,
                        },
                    );
                }
                Op::StructNewDefault(ty) => {
                    cands.insert(
                        r,
                        Cand {
                            def_bb: bi,
                            ty,
                            init_fields: None,
                            escaped: false,
                            has_set: false,
                            has_cross_block_use: false,
                        },
                    );
                }
                _ => {}
            }
        }
    }
    if cands.is_empty() {
        return false;
    }

    for (bi, bb) in ir.blocks.iter().enumerate() {
        for inst in &bb.insts {
            match inst.op {
                Op::StructGet { obj, .. } => {
                    if let Some(c) = cands.get_mut(&obj)
                        && bi != c.def_bb
                    {
                        c.has_cross_block_use = true;
                    }
                }
                Op::StructSet { obj, val, .. } => {
                    if let Some(c) = cands.get_mut(&obj) {
                        if bi != c.def_bb || val == obj {
                            c.escaped = true;
                        } else {
                            c.has_set = true;
                        }
                    }
                    if let Some(vc) = cands.get_mut(&val) {
                        vc.escaped = true;
                    }
                }
                Op::I64Eqz(_) | Op::RefTest { .. } | Op::RefEq(_, _) => {}
                _ => {
                    inst.op.for_each_use(&ir.val_pool, |u| {
                        if let Some(c) = cands.get_mut(&u) {
                            c.escaped = true;
                        }
                    });
                }
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if let Some(c) = cands.get_mut(&u) {
                c.escaped = true;
            }
        });
    }

    cands.retain(|_, c| !c.escaped && !(c.has_set && c.has_cross_block_use));
    if cands.is_empty() {
        return false;
    }

    // Materialize initial field value vectors for each eligible candidate.
    // For `StructNewDefault`, check val budget up front and lazily emit zero constants in `def_bb`.
    let mut cur_fields: HashMap<Val, Vec<Val>> = fx_map_cap(cands.len());
    for (&s, c) in &cands {
        if let Some(r) = c.init_fields {
            cur_fields.insert(s, ir.pool_slice(r).to_vec());
        }
    }

    // Drop any `StructNewDefault` whose default constants would exceed MAX_IR_VALS_PER_FN.
    let mut eligible_default_vals: HashMap<Val, Vec<(Val, Op, crate::x64::ir::ValRefKind)>> =
        fx_map();
    for (&s, c) in &cands {
        if c.init_fields.is_some() {
            continue;
        }
        let crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } =
            module.gc_type(c.ty).composite
        else {
            continue;
        };
        if ir.val_tys.len().saturating_add(fields.len()) > MAX_IR_VALS_PER_FN {
            continue;
        }
        let mut fvals = Vec::with_capacity(fields.len());
        let mut defs = Vec::with_capacity(fields.len());
        for sf in fields {
            let (z_ty, z_op) = match sf.storage {
                crate::x64::module::GcStorageKind::I8
                | crate::x64::module::GcStorageKind::I16
                | crate::x64::module::GcStorageKind::I32 => (Ty::I32, Op::ConstI32(0)),
                crate::x64::module::GcStorageKind::I64
                | crate::x64::module::GcStorageKind::OtherRef => (Ty::I64, Op::ConstI64(0)),
                crate::x64::module::GcStorageKind::GcRef => (Ty::I64, Op::GcNull),
                crate::x64::module::GcStorageKind::ExternRef => (Ty::I64, Op::ExternNull),
                crate::x64::module::GcStorageKind::F32 => (Ty::F32, Op::ConstF32(0)),
                crate::x64::module::GcStorageKind::F64 => (Ty::F64, Op::ConstF64(0)),
                crate::x64::module::GcStorageKind::V128 => {
                    let idx = intern_v128_const(ir, [0u8; 16]);
                    (Ty::V128, Op::ConstV128(idx))
                }
            };
            let zv = ir.push_val(z_ty);
            let rk = X64Module::storage_ref_kind(sf.storage);
            if ir.uses_gc {
                ir.val_ref_kinds[zv.0 as usize] = rk;
            }
            fvals.push(zv);
            defs.push((zv, z_op, rk));
        }
        cur_fields.insert(s, fvals);
        eligible_default_vals.insert(s, defs);
    }

    if cur_fields.is_empty() {
        return false;
    }

    let mut changed = false;
    for bi in 0..ir.blocks.len() {
        let old_insts = std::mem::take(&mut ir.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(old_insts.len());
        for mut inst in old_insts {
            if let Some(r) = inst.res
                && cur_fields.contains_key(&r)
                && matches!(inst.op, Op::StructNew { .. } | Op::StructNewDefault(_))
            {
                if let Some(defs) = eligible_default_vals.remove(&r) {
                    for (zv, z_op, _) in defs {
                        new_insts.push(Inst {
                            res: Some(zv),
                            op: z_op,
                        });
                    }
                }
                changed = true;
                continue;
            }
            match inst.op {
                Op::StructSet {
                    field, obj, val, ..
                } if cur_fields.contains_key(&obj) => {
                    if let Some(fv) = cur_fields
                        .get_mut(&obj)
                        .and_then(|v| v.get_mut(field as usize))
                    {
                        *fv = val;
                    }
                    changed = true;
                    continue;
                }
                Op::StructGet {
                    field, kind, obj, ..
                } if cur_fields.contains_key(&obj) => {
                    if let Some(&fv) = cur_fields.get(&obj).and_then(|v| v.get(field as usize)) {
                        inst.op = match kind {
                            crate::x64::ir::GcFieldLoadKind::Val(_) => Op::Copy(fv),
                            crate::x64::ir::GcFieldLoadKind::I8S => Op::I32Extend8S(fv),
                            crate::x64::ir::GcFieldLoadKind::I8U => {
                                Op::I32BinImm(IntBinOp::And, fv, 0xff)
                            }
                            crate::x64::ir::GcFieldLoadKind::I16S => Op::I32Extend16S(fv),
                            crate::x64::ir::GcFieldLoadKind::I16U => {
                                Op::I32BinImm(IntBinOp::And, fv, 0xffff)
                            }
                        };
                        changed = true;
                    }
                    new_insts.push(inst);
                }
                Op::I64Eqz(v) if cur_fields.contains_key(&v) => {
                    inst.op = Op::ConstI32(0);
                    changed = true;
                    new_insts.push(inst);
                }
                Op::RefTest { val, heap, .. } if cur_fields.contains_key(&val) => {
                    let cid = module.type_canon[cands[&val].ty as usize];
                    let matched = eval_gc_concrete_ref_test(module, cid, heap);
                    inst.op = Op::ConstI32(i32::from(matched));
                    changed = true;
                    new_insts.push(inst);
                }
                Op::RefEq(a, b) if cur_fields.contains_key(&a) || cur_fields.contains_key(&b) => {
                    inst.op = Op::ConstI32(i32::from(a == b));
                    changed = true;
                    new_insts.push(inst);
                }
                _ => new_insts.push(inst),
            }
        }
        ir.blocks[bi].insts = new_insts;
    }
    changed
}

/// Scalar Replacement of Aggregates (SRA) for strictly non-escaping constant-indexed
/// `Op::ArrayNewFixed` allocations (`len <= 8`): replaces in-bounds constant `ArrayGet` /
/// `ArrayLen` / `ArraySet` / `ref.is_null` / `ref.test` / `ref.eq` uses with SSA values and
/// removes the heap allocation.
fn scalar_replace_non_escaping_arrays(ir: &mut IrFunc, module: &X64Module) -> bool {
    if !ir.uses_gc {
        return false;
    }
    const MAX_ARRAY_SRA_LEN: usize = 8;
    const MAX_SRA_CANDIDATES: usize = 256;

    struct ArrayCand {
        def_bb: usize,
        ty: u32,
        elems: ValRange,
        escaped: bool,
        has_set: bool,
        has_cross_block_use: bool,
    }

    let mut const_i32: HashMap<Val, i32> = fx_map();
    let mut cands: HashMap<Val, ArrayCand> = fx_map();
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for inst in &bb.insts {
            let Some(r) = inst.res else { continue };
            match inst.op {
                Op::ConstI32(c) => {
                    const_i32.insert(r, c);
                }
                Op::ArrayNewFixed { ty, elems }
                    if (elems.len as usize) <= MAX_ARRAY_SRA_LEN
                        && cands.len() < MAX_SRA_CANDIDATES =>
                {
                    cands.insert(
                        r,
                        ArrayCand {
                            def_bb: bi,
                            ty,
                            elems,
                            escaped: false,
                            has_set: false,
                            has_cross_block_use: false,
                        },
                    );
                }
                _ => {}
            }
        }
    }
    if cands.is_empty() {
        return false;
    }

    for (bi, bb) in ir.blocks.iter().enumerate() {
        for inst in &bb.insts {
            match inst.op {
                Op::ArrayLen(arr) => {
                    if let Some(c) = cands.get_mut(&arr)
                        && bi != c.def_bb
                    {
                        c.has_cross_block_use = true;
                    }
                }
                Op::ArrayGet { arr, idx, .. } => {
                    if let Some(c) = cands.get_mut(&arr) {
                        let valid_idx = const_i32
                            .get(&idx)
                            .is_some_and(|&k| k >= 0 && (k as usize) < c.elems.len as usize);
                        if !valid_idx {
                            c.escaped = true;
                        } else if bi != c.def_bb {
                            c.has_cross_block_use = true;
                        }
                    }
                    if let Some(ic) = cands.get_mut(&idx) {
                        ic.escaped = true;
                    }
                }
                Op::ArraySet { arr, idx, val, .. } => {
                    if let Some(c) = cands.get_mut(&arr) {
                        let valid_idx = const_i32
                            .get(&idx)
                            .is_some_and(|&k| k >= 0 && (k as usize) < c.elems.len as usize);
                        if !valid_idx || bi != c.def_bb || val == arr {
                            c.escaped = true;
                        } else {
                            c.has_set = true;
                        }
                    }
                    if let Some(ic) = cands.get_mut(&idx) {
                        ic.escaped = true;
                    }
                    if let Some(vc) = cands.get_mut(&val) {
                        vc.escaped = true;
                    }
                }
                Op::I64Eqz(_) | Op::RefTest { .. } | Op::RefEq(_, _) => {}
                _ => {
                    inst.op.for_each_use(&ir.val_pool, |u| {
                        if let Some(c) = cands.get_mut(&u) {
                            c.escaped = true;
                        }
                    });
                }
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if let Some(c) = cands.get_mut(&u) {
                c.escaped = true;
            }
        });
    }

    cands.retain(|_, c| !c.escaped && !(c.has_set && c.has_cross_block_use));
    if cands.is_empty() {
        return false;
    }

    let mut cur_elems: HashMap<Val, Vec<Val>> = fx_map_cap(cands.len());
    for (&a, c) in &cands {
        cur_elems.insert(a, ir.pool_slice(c.elems).to_vec());
    }

    let mut changed = false;
    for bi in 0..ir.blocks.len() {
        let old_insts = std::mem::take(&mut ir.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(old_insts.len());
        for mut inst in old_insts {
            if let Some(r) = inst.res
                && cur_elems.contains_key(&r)
                && matches!(inst.op, Op::ArrayNewFixed { .. })
            {
                changed = true;
                continue;
            }
            match inst.op {
                Op::ArraySet { arr, idx, val, .. } if cur_elems.contains_key(&arr) => {
                    if let Some(&k) = const_i32.get(&idx)
                        && let Some(slot) =
                            cur_elems.get_mut(&arr).and_then(|v| v.get_mut(k as usize))
                    {
                        *slot = val;
                    }
                    changed = true;
                    continue;
                }
                Op::ArrayGet { kind, arr, idx, .. } if cur_elems.contains_key(&arr) => {
                    if let Some(&k) = const_i32.get(&idx)
                        && let Some(&ev) = cur_elems.get(&arr).and_then(|v| v.get(k as usize))
                    {
                        inst.op = match kind {
                            crate::x64::ir::GcFieldLoadKind::Val(_) => Op::Copy(ev),
                            crate::x64::ir::GcFieldLoadKind::I8S => Op::I32Extend8S(ev),
                            crate::x64::ir::GcFieldLoadKind::I8U => {
                                Op::I32BinImm(IntBinOp::And, ev, 0xff)
                            }
                            crate::x64::ir::GcFieldLoadKind::I16S => Op::I32Extend16S(ev),
                            crate::x64::ir::GcFieldLoadKind::I16U => {
                                Op::I32BinImm(IntBinOp::And, ev, 0xffff)
                            }
                        };
                        changed = true;
                    }
                    new_insts.push(inst);
                }
                Op::ArrayLen(arr) if cur_elems.contains_key(&arr) => {
                    let len = cur_elems[&arr].len() as i32;
                    inst.op = Op::ConstI32(len);
                    changed = true;
                    new_insts.push(inst);
                }
                Op::I64Eqz(v) if cur_elems.contains_key(&v) => {
                    inst.op = Op::ConstI32(0);
                    changed = true;
                    new_insts.push(inst);
                }
                Op::RefTest { val, heap, .. } if cur_elems.contains_key(&val) => {
                    let cid = module.type_canon[cands[&val].ty as usize];
                    let matched = eval_gc_concrete_ref_test(module, cid, heap);
                    inst.op = Op::ConstI32(i32::from(matched));
                    changed = true;
                    new_insts.push(inst);
                }
                Op::RefEq(a, b) if cur_elems.contains_key(&a) || cur_elems.contains_key(&b) => {
                    inst.op = Op::ConstI32(i32::from(a == b));
                    changed = true;
                    new_insts.push(inst);
                }
                _ => new_insts.push(inst),
            }
        }
        ir.blocks[bi].insts = new_insts;
    }
    changed
}

fn propagate_trivial_copies(ir: &mut IrFunc) {
    let n = ir.val_tys.len();
    let mut subst: Vec<Val> = (0..n).map(|i| Val(i as u32)).collect();
    let mut any = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let (Some(r), Op::Copy(src)) = (inst.res, inst.op)
                && r != src
                && ir.val_tys[r.0 as usize] == ir.val_tys[src.0 as usize]
                && (!ir.uses_gc || ir.val_ref_kind(r) == ir.val_ref_kind(src))
            {
                subst[r.0 as usize] = src;
                any = true;
            }
        }
    }
    if !any {
        return;
    }
    flatten_subst(&mut subst);
    let mut pool = std::mem::take(&mut ir.val_pool);
    let tables = std::mem::take(&mut ir.br_tables);
    for bb in &mut ir.blocks {
        bb.insts.retain_mut(|inst| {
            if let Some(r) = inst.res
                && matches!(inst.op, Op::Copy(_))
                && subst[r.0 as usize] != r
            {
                return false;
            }
            rewrite_op_uses(&mut inst.op, &mut pool, &subst);
            true
        });
        rewrite_term_uses(&mut bb.term, &mut pool, &tables, &subst);
    }
    ir.val_pool = pool;
    ir.br_tables = tables;
}

/// Runs non-escaping `ArrayNewFixed` and `StructNew`/`StructNewDefault` scalar replacement
/// (single-block AND general cyclic/acyclic multi-block with SSA field phis) plus partial-escape
/// allocation sinking into cold escaping branches, iterating up to 6 fixpoint rounds so deeply
/// nested aggregates collapse cleanly.
fn scalar_replace_non_escaping_gc(
    ir: &mut IrFunc,
    module: &X64Module,
    budget: Option<&CompileBudget>,
    cfg: &mut CfgCache,
    opt_ir_sc: &mut OptIrScratch,
) -> Res<bool> {
    if !ir.uses_gc {
        return Ok(false);
    }
    let mut any = false;
    for _ in 0..6 {
        let a = scalar_replace_non_escaping_arrays(ir, module);
        if a {
            any = true;
            propagate_trivial_copies(ir);
            cfg.optimize_ir(ir, budget, opt_ir_sc)?;
        }
        let s = scalar_replace_non_escaping_structs(ir, module);
        if s {
            any = true;
            propagate_trivial_copies(ir);
            cfg.optimize_ir(ir, budget, opt_ir_sc)?;
        }
        let mb = if ir.blocks.len() > 1 {
            scalar_replace_non_escaping_gc_multiblock(ir, module, cfg, budget)?
        } else {
            false
        };
        if mb {
            any = true;
            propagate_trivial_copies(ir);
            cfg.optimize_ir(ir, budget, opt_ir_sc)?;
            cfg.prune_nonempty_params(ir, budget)?;
        }
        let sunk = if ir.blocks.len() > 1 {
            sink_partially_escaping_gc_allocs(ir, module, cfg, budget)?
        } else {
            false
        };
        if sunk {
            any = true;
            propagate_trivial_copies(ir);
            cfg.optimize_ir(ir, budget, opt_ir_sc)?;
        }
        if !(a || s || mb || sunk) {
            break;
        }
    }
    Ok(any)
}

#[inline]
fn gc_storage_ty_and_zero(
    ir: &mut IrFunc,
    storage: crate::x64::module::GcStorageKind,
) -> (Ty, Op, ValRefKind) {
    let rk = X64Module::storage_ref_kind(storage);
    let (ty, op) = match storage {
        crate::x64::module::GcStorageKind::I8
        | crate::x64::module::GcStorageKind::I16
        | crate::x64::module::GcStorageKind::I32 => (Ty::I32, Op::ConstI32(0)),
        crate::x64::module::GcStorageKind::I64 | crate::x64::module::GcStorageKind::OtherRef => {
            (Ty::I64, Op::ConstI64(0))
        }
        crate::x64::module::GcStorageKind::GcRef => (Ty::I64, Op::GcNull),
        crate::x64::module::GcStorageKind::ExternRef => (Ty::I64, Op::ExternNull),
        crate::x64::module::GcStorageKind::F32 => (Ty::F32, Op::ConstF32(0)),
        crate::x64::module::GcStorageKind::F64 => (Ty::F64, Op::ConstF64(0)),
        crate::x64::module::GcStorageKind::V128 => {
            let idx = intern_v128_const(ir, [0u8; 16]);
            (Ty::V128, Op::ConstV128(idx))
        }
    };
    (ty, op, rk)
}

#[inline]
fn gc_storage_ty(storage: crate::x64::module::GcStorageKind) -> Ty {
    match storage {
        crate::x64::module::GcStorageKind::I8
        | crate::x64::module::GcStorageKind::I16
        | crate::x64::module::GcStorageKind::I32 => Ty::I32,
        crate::x64::module::GcStorageKind::I64
        | crate::x64::module::GcStorageKind::GcRef
        | crate::x64::module::GcStorageKind::ExternRef
        | crate::x64::module::GcStorageKind::OtherRef => Ty::I64,
        crate::x64::module::GcStorageKind::F32 => Ty::F32,
        crate::x64::module::GcStorageKind::F64 => Ty::F64,
        crate::x64::module::GcStorageKind::V128 => Ty::V128,
    }
}

#[inline]
fn gc_field_read_op(kind: GcFieldLoadKind, fv: Val) -> Op {
    match kind {
        GcFieldLoadKind::Val(_) => Op::Copy(fv),
        GcFieldLoadKind::I8S => Op::I32Extend8S(fv),
        GcFieldLoadKind::I8U => Op::I32BinImm(IntBinOp::And, fv, 0xff),
        GcFieldLoadKind::I16S => Op::I32Extend16S(fv),
        GcFieldLoadKind::I16U => Op::I32BinImm(IntBinOp::And, fv, 0xffff),
    }
}

fn append_edge_arg(ir: &mut IrFunc, pred_bb: usize, target_bb: BlockId, val: Val) -> Res<()> {
    let push_one = |range: ValRange, ir: &mut IrFunc| -> Res<ValRange> {
        let mut buf: Vec<Val> = Vec::with_capacity(range.len as usize + 1);
        buf.extend_from_slice(ir.pool_slice(range));
        buf.push(val);
        ir.push_pool(&buf)
    };
    match ir.blocks[pred_bb].term {
        Term::Jump { target, args } if target == target_bb => {
            let new_args = push_one(args, ir)?;
            ir.blocks[pred_bb].term = Term::Jump {
                target,
                args: new_args,
            };
        }
        Term::BranchIf {
            cond,
            then_bb,
            mut then_args,
            else_bb,
            mut else_args,
        } => {
            if then_bb == target_bb {
                then_args = push_one(then_args, ir)?;
            }
            if else_bb == target_bb {
                else_args = push_one(else_args, ir)?;
            }
            ir.blocks[pred_bb].term = Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            };
        }
        Term::CmpBranch {
            kind,
            a,
            b,
            then_bb,
            mut then_args,
            else_bb,
            mut else_args,
        } => {
            if then_bb == target_bb {
                then_args = push_one(then_args, ir)?;
            }
            if else_bb == target_bb {
                else_args = push_one(else_args, ir)?;
            }
            ir.blocks[pred_bb].term = Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            };
        }
        Term::BrTable { table_idx, .. } => {
            let ti = table_idx as usize;
            let mut remapped: Vec<(ValRange, ValRange)> = Vec::new();
            let unique_len = ir.br_tables[ti].unique_edges.len();
            for ui in 0..unique_len {
                let (b, r) = ir.br_tables[ti].unique_edges[ui];
                if b == target_bb {
                    let nr = if let Some(&(_, cached)) = remapped.iter().find(|&&(old, _)| old == r)
                    {
                        cached
                    } else {
                        let pushed = push_one(r, ir)?;
                        remapped.push((r, pushed));
                        pushed
                    };
                    ir.br_tables[ti].unique_edges[ui].1 = nr;
                }
            }
            if !remapped.is_empty() {
                let td = &mut ir.br_tables[ti];
                for (b, r) in &mut td.targets {
                    if *b == target_bb
                        && let Some(&(_, nr)) = remapped.iter().find(|&&(old, _)| old == *r)
                    {
                        *r = nr;
                    }
                }
                if td.default.0 == target_bb
                    && let Some(&(_, nr)) = remapped.iter().find(|&&(old, _)| old == td.default.1)
                {
                    td.default.1 = nr;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum GcAllocKind {
    Struct {
        ty: u32,
        init_fields: Option<ValRange>,
    },
    Array {
        ty: u32,
        elems: ValRange,
    },
}

/// Multi-block (acyclic and cyclic/loop-carried) Scalar Replacement of Aggregates (SRA) for
/// strictly non-escaping `StructNew` / `StructNewDefault` / `ArrayNewFixed` allocations whose
/// fields are read and/or mutated across multi-block control flow (diamonds, `br_table`s, and
/// loops), promoting mutated fields into SSA block-parameter phis via 3-pass SSA construction
/// and eliminating the GC allocation completely.
fn scalar_replace_non_escaping_gc_multiblock(
    ir: &mut IrFunc,
    module: &X64Module,
    cfg: &mut CfgCache,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    const MAX_ARRAY_SRA_LEN: usize = 8;
    const MAX_FIELDS: usize = 32;
    const MAX_MB_CANDIDATES: usize = 64;
    const MAX_MUT_PHIS_PER_CAND: usize = 128;

    // Ensure every block in `ir.blocks` is reachable so block-param edits cannot leave stale
    // unreachable predecessors with mismatched edge argument counts.
    let dom = cfg.analysis(ir, budget)?;
    if dom.rpo.len() != ir.blocks.len() {
        return Ok(false);
    }

    struct MbCand {
        obj: Val,
        def_bb: u32,
        kind: GcAllocKind,
        escaped: bool,
        mutated_mask: u32,
        use_bbs: Vec<u32>,
    }

    let mut const_i32: HashMap<Val, i32> = fx_map();
    let mut cand_map: HashMap<Val, usize> = fx_map();
    let mut cands: Vec<MbCand> = Vec::new();

    for (bi, bb) in ir.blocks.iter().enumerate() {
        for inst in &bb.insts {
            let Some(r) = inst.res else { continue };
            match inst.op {
                Op::ConstI32(c) => {
                    const_i32.insert(r, c);
                }
                Op::StructNew { ty, fields } if cands.len() < MAX_MB_CANDIDATES => {
                    if (fields.len as usize) <= MAX_FIELDS {
                        cand_map.insert(r, cands.len());
                        cands.push(MbCand {
                            obj: r,
                            def_bb: bi as u32,
                            kind: GcAllocKind::Struct {
                                ty,
                                init_fields: Some(fields),
                            },
                            escaped: false,
                            mutated_mask: 0,
                            use_bbs: Vec::new(),
                        });
                    }
                }
                Op::StructNewDefault(ty) if cands.len() < MAX_MB_CANDIDATES => {
                    if let crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } =
                        module.gc_type(ty).composite
                        && fields.len() <= MAX_FIELDS
                    {
                        cand_map.insert(r, cands.len());
                        cands.push(MbCand {
                            obj: r,
                            def_bb: bi as u32,
                            kind: GcAllocKind::Struct {
                                ty,
                                init_fields: None,
                            },
                            escaped: false,
                            mutated_mask: 0,
                            use_bbs: Vec::new(),
                        });
                    }
                }
                Op::ArrayNewFixed { ty, elems }
                    if (elems.len as usize) <= MAX_ARRAY_SRA_LEN
                        && cands.len() < MAX_MB_CANDIDATES =>
                {
                    cand_map.insert(r, cands.len());
                    cands.push(MbCand {
                        obj: r,
                        def_bb: bi as u32,
                        kind: GcAllocKind::Array { ty, elems },
                        escaped: false,
                        mutated_mask: 0,
                        use_bbs: Vec::new(),
                    });
                }
                _ => {}
            }
        }
    }
    if cands.is_empty() {
        return Ok(false);
    }

    let mark_use = |c: &mut MbCand, bi: u32| {
        if c.use_bbs.last() != Some(&bi) {
            c.use_bbs.push(bi);
        }
    };

    for (bi, bb) in ir.blocks.iter().enumerate() {
        let bu = bi as u32;
        for inst in &bb.insts {
            match inst.op {
                Op::StructGet { obj, .. } => {
                    if let Some(&ci) = cand_map.get(&obj) {
                        if matches!(cands[ci].kind, GcAllocKind::Struct { .. }) {
                            mark_use(&mut cands[ci], bu);
                        } else {
                            cands[ci].escaped = true;
                        }
                    }
                }
                Op::StructSet {
                    field, obj, val, ..
                } => {
                    if let Some(&ci) = cand_map.get(&obj) {
                        if matches!(cands[ci].kind, GcAllocKind::Struct { .. })
                            && val != obj
                            && (field as usize) < MAX_FIELDS
                        {
                            cands[ci].mutated_mask |= 1u32 << field;
                            mark_use(&mut cands[ci], bu);
                        } else {
                            cands[ci].escaped = true;
                        }
                    }
                    if let Some(&vi) = cand_map.get(&val) {
                        cands[vi].escaped = true;
                    }
                }
                Op::ArrayLen(arr) => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        if matches!(cands[ci].kind, GcAllocKind::Array { .. }) {
                            mark_use(&mut cands[ci], bu);
                        } else {
                            cands[ci].escaped = true;
                        }
                    }
                }
                Op::ArrayGet { arr, idx, .. } => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        let ok = match cands[ci].kind {
                            GcAllocKind::Array { elems, .. } => const_i32
                                .get(&idx)
                                .is_some_and(|&k| k >= 0 && (k as usize) < elems.len as usize),
                            _ => false,
                        };
                        if ok {
                            mark_use(&mut cands[ci], bu);
                        } else {
                            cands[ci].escaped = true;
                        }
                    }
                    if let Some(&ii) = cand_map.get(&idx) {
                        cands[ii].escaped = true;
                    }
                }
                Op::ArraySet { arr, idx, val, .. } => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        let k_opt = match cands[ci].kind {
                            GcAllocKind::Array { elems, .. } if val != arr => const_i32
                                .get(&idx)
                                .copied()
                                .filter(|&k| k >= 0 && (k as usize) < elems.len as usize),
                            _ => None,
                        };
                        if let Some(k) = k_opt {
                            cands[ci].mutated_mask |= 1u32 << (k as u32);
                            mark_use(&mut cands[ci], bu);
                        } else {
                            cands[ci].escaped = true;
                        }
                    }
                    if let Some(&ii) = cand_map.get(&idx) {
                        cands[ii].escaped = true;
                    }
                    if let Some(&vi) = cand_map.get(&val) {
                        cands[vi].escaped = true;
                    }
                }
                Op::I64Eqz(v) | Op::RefTest { val: v, .. } => {
                    if let Some(&ci) = cand_map.get(&v) {
                        mark_use(&mut cands[ci], bu);
                    }
                }
                Op::RefEq(a, b) => {
                    if let Some(&ci) = cand_map.get(&a) {
                        mark_use(&mut cands[ci], bu);
                    }
                    if b != a
                        && let Some(&ci) = cand_map.get(&b)
                    {
                        mark_use(&mut cands[ci], bu);
                    }
                }
                _ => {
                    inst.op.for_each_use(&ir.val_pool, |u| {
                        if let Some(&ci) = cand_map.get(&u) {
                            cands[ci].escaped = true;
                        }
                    });
                }
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if let Some(&ci) = cand_map.get(&u) {
                cands[ci].escaped = true;
            }
        });
    }

    let mut changed = false;
    for cand in cands {
        if cand.escaped {
            continue;
        }
        let def_bb = cand.def_bb;
        let mutated_mask = cand.mutated_mask;

        // Collect all blocks dominated by `def_bb` on any path from `def_bb` to a use of `obj`
        // (supporting both acyclic diamonds and cyclic loops dominated by `def_bb`, while backedges
        // to `def_bb` itself re-allocate a fresh object). When fields are mutated, verify every
        // merge block's predecessors support edge-argument appends (`Jump`, `BranchIf`, `CmpBranch`,
        // `BrTable`).
        let (active_rpo, preds_by_block) = {
            let dom = cfg.analysis(ir, budget)?;
            let mut active: HashSet<u32> = fx_set();
            let mut wl: Vec<u32> = Vec::new();
            active.insert(def_bb);
            for &ub in &cand.use_bbs {
                if !dom.dominates(def_bb, ub) {
                    active.clear();
                    break;
                }
                if active.insert(ub) {
                    wl.push(ub);
                }
            }
            if active.is_empty() {
                continue;
            }
            while let Some(b) = wl.pop() {
                if b == def_bb {
                    continue;
                }
                for &p in dom.preds(b) {
                    if !dom.dominates(def_bb, p) {
                        active.clear();
                        break;
                    }
                    if active.insert(p) {
                        wl.push(p);
                    }
                }
                if active.is_empty() {
                    break;
                }
            }
            if active.is_empty() {
                continue;
            }
            let mut ordered: Vec<u32> = dom
                .rpo
                .iter()
                .copied()
                .filter(|b| active.contains(b))
                .collect();
            if ordered.first() != Some(&def_bb) {
                continue;
            }
            let mut preds_map: Vec<Vec<u32>> = Vec::with_capacity(ordered.len());
            let mut terminators_ok = true;
            for &b in &ordered {
                if b == def_bb {
                    preds_map.push(Vec::new());
                    continue;
                }
                let mut uniq_preds: Vec<u32> = Vec::new();
                for &p in dom.preds(b) {
                    if !uniq_preds.contains(&p) {
                        uniq_preds.push(p);
                    }
                }
                if mutated_mask != 0 && uniq_preds.len() >= 2 {
                    for &p in &uniq_preds {
                        if !matches!(
                            ir.blocks[p as usize].term,
                            Term::Jump { .. }
                                | Term::BranchIf { .. }
                                | Term::CmpBranch { .. }
                                | Term::BrTable { .. }
                        ) {
                            terminators_ok = false;
                            break;
                        }
                    }
                }
                if !terminators_ok {
                    break;
                }
                preds_map.push(uniq_preds);
            }
            if !terminators_ok {
                continue;
            }
            ordered.shrink_to_fit();
            (ordered, preds_map)
        };

        // Determine per-field types & storage kinds, and validate value/pool headroom up front.
        let (cand_ty, field_storages): (u32, Vec<crate::x64::module::GcStorageKind>) =
            match cand.kind {
                GcAllocKind::Struct { ty, .. } => match module.gc_type(ty).composite {
                    crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } => {
                        (ty, fields.iter().map(|f| f.storage).collect())
                    }
                    _ => continue,
                },
                GcAllocKind::Array { ty, elems } => match module.gc_type(ty).composite {
                    crate::x64::module::GcCompositeInfo::Array { elem, .. } => {
                        (ty, vec![elem; elems.len as usize])
                    }
                    _ => continue,
                },
            };
        let n_fields = field_storages.len();
        let mut_fields = mutated_mask.count_ones() as usize;
        let merge_blocks = preds_by_block.iter().filter(|ps| ps.len() >= 2).count();
        if mut_fields.saturating_mul(merge_blocks) > MAX_MUT_PHIS_PER_CAND {
            continue;
        }
        let mut max_new_pool: usize = 0;
        if mut_fields > 0 {
            for (i, ps) in preds_by_block.iter().enumerate() {
                if ps.len() < 2 {
                    continue;
                }
                let b = active_rpo[i];
                let max_arity = ir.blocks[b as usize]
                    .params
                    .len()
                    .saturating_add(mut_fields);
                for &p in ps {
                    let edge_mult = match ir.blocks[p as usize].term {
                        Term::BrTable { table_idx, .. } => ir.br_tables[table_idx as usize]
                            .unique_edges
                            .iter()
                            .filter(|&&(t, _)| t.0 == b)
                            .count()
                            .max(1),
                        _ => 2,
                    };
                    max_new_pool = max_new_pool.saturating_add(
                        mut_fields
                            .saturating_mul(edge_mult)
                            .saturating_mul(max_arity.max(1)),
                    );
                }
            }
        }
        let max_new_vals = mut_fields
            .saturating_mul(merge_blocks)
            .saturating_add(n_fields);
        if ir.val_tys.len().saturating_add(max_new_vals) > MAX_IR_VALS_PER_FN
            || ir.val_pool.len().saturating_add(max_new_pool) > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // Materialize initial field values (for `StructNewDefault`, materialize zero constants at
        // the removed allocation site inside `def_bb`).
        let mut default_defs: Vec<(Val, Op)> = Vec::new();
        let init_vals: Vec<Val> = match cand.kind {
            GcAllocKind::Struct {
                init_fields: Some(r),
                ..
            } => ir.pool_slice(r).to_vec(),
            GcAllocKind::Array { elems, .. } => ir.pool_slice(elems).to_vec(),
            GcAllocKind::Struct {
                init_fields: None, ..
            } => {
                let mut fvals = Vec::with_capacity(n_fields);
                for &st in &field_storages {
                    let (z_ty, z_op, rk) = gc_storage_ty_and_zero(ir, st);
                    let zv = ir.push_val(z_ty);
                    if ir.uses_gc {
                        ir.val_ref_kinds[zv.0 as usize] = rk;
                    }
                    fvals.push(zv);
                    default_defs.push((zv, z_op));
                }
                fvals
            }
        };
        if init_vals.len() != n_fields {
            continue;
        }

        let obj = cand.obj;
        let obj_cid = module.type_canon[cand_ty as usize];

        // Pass 1: Pre-allocate block-parameter phis at every merge block (`preds.len() >= 2`) for
        // mutated fields only. Immutable fields reuse `init_vals[f]` everywhere with zero phis.
        let mut merge_entry: Vec<Option<Vec<Val>>> = vec![None; active_rpo.len()];
        if mutated_mask != 0 {
            for (idx_in_rpo, &b) in active_rpo.iter().enumerate() {
                if preds_by_block[idx_in_rpo].len() < 2 {
                    continue;
                }
                let mut entry = init_vals.clone();
                for (f, slot) in entry.iter_mut().enumerate() {
                    if (mutated_mask & (1u32 << f)) != 0 {
                        let f_ty = gc_storage_ty(field_storages[f]);
                        let rk = X64Module::storage_ref_kind(field_storages[f]);
                        let phi_v = ir.push_val(f_ty);
                        if ir.uses_gc {
                            ir.val_ref_kinds[phi_v.0 as usize] = rk;
                        }
                        ir.blocks[b as usize].params.push(phi_v);
                        *slot = phi_v;
                    }
                }
                merge_entry[idx_in_rpo] = Some(entry);
            }
        }

        // Pass 2: Walk `active_rpo` in RPO order, rewriting all candidate operations and recording
        // each block's exit field state. Single-predecessor blocks are strictly dominated by their
        // sole predecessor so `exit_state[&preds[0]]` is always populated; merge blocks read the
        // Pass-1 pre-allocated phis (and `init_vals` for immutable fields).
        let mut exit_state: HashMap<u32, Vec<Val>> = fx_map_cap(active_rpo.len());
        for (idx_in_rpo, &b) in active_rpo.iter().enumerate() {
            let mut cur: Vec<Val> = if b == def_bb {
                init_vals.clone()
            } else if let Some(ref entry) = merge_entry[idx_in_rpo] {
                entry.clone()
            } else if preds_by_block[idx_in_rpo].len() == 1 {
                exit_state[&preds_by_block[idx_in_rpo][0]].clone()
            } else {
                // Merge block with `mutated_mask == 0`: every field retains `init_vals`.
                init_vals.clone()
            };

            let old_insts = std::mem::take(&mut ir.blocks[b as usize].insts);
            let mut new_insts = Vec::with_capacity(old_insts.len() + default_defs.len());
            for mut inst in old_insts {
                if b == def_bb
                    && inst.res == Some(obj)
                    && matches!(
                        inst.op,
                        Op::StructNew { .. } | Op::StructNewDefault(_) | Op::ArrayNewFixed { .. }
                    )
                {
                    for (zv, z_op) in default_defs.drain(..) {
                        new_insts.push(Inst {
                            res: Some(zv),
                            op: z_op,
                        });
                    }
                    continue;
                }
                match inst.op {
                    Op::StructSet {
                        field,
                        obj: target,
                        val,
                        ..
                    } if target == obj => {
                        cur[field as usize] = val;
                        continue;
                    }
                    Op::StructGet {
                        field,
                        kind,
                        obj: target,
                        ..
                    } if target == obj => {
                        inst.op = gc_field_read_op(kind, cur[field as usize]);
                        new_insts.push(inst);
                    }
                    Op::ArraySet { arr, idx, val, .. } if arr == obj => {
                        let k = const_i32[&idx] as usize;
                        cur[k] = val;
                        continue;
                    }
                    Op::ArrayGet { kind, arr, idx, .. } if arr == obj => {
                        let k = const_i32[&idx] as usize;
                        inst.op = gc_field_read_op(kind, cur[k]);
                        new_insts.push(inst);
                    }
                    Op::ArrayLen(arr) if arr == obj => {
                        inst.op = Op::ConstI32(n_fields as i32);
                        new_insts.push(inst);
                    }
                    Op::I64Eqz(v) if v == obj => {
                        inst.op = Op::ConstI32(0);
                        new_insts.push(inst);
                    }
                    Op::RefTest { val, heap, .. } if val == obj => {
                        let matched = eval_gc_concrete_ref_test(module, obj_cid, heap);
                        inst.op = Op::ConstI32(i32::from(matched));
                        new_insts.push(inst);
                    }
                    Op::RefEq(a, b) if a == obj || b == obj => {
                        inst.op = Op::ConstI32(i32::from(a == b));
                        new_insts.push(inst);
                    }
                    _ => new_insts.push(inst),
                }
            }
            ir.blocks[b as usize].insts = new_insts;
            exit_state.insert(b, cur);
        }

        // Pass 3: Wire outgoing edge arguments from every predecessor (including loop backedges)
        // into the Pass-1 merge-block phis in exact mutated-field order.
        if mutated_mask != 0 {
            for (idx_in_rpo, &b) in active_rpo.iter().enumerate() {
                if merge_entry[idx_in_rpo].is_none() {
                    continue;
                }
                let preds = &preds_by_block[idx_in_rpo];
                let mut mask = mutated_mask;
                while mask != 0 {
                    let f = mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    if f >= n_fields {
                        break;
                    }
                    for &p in preds {
                        let incoming = exit_state[&p][f];
                        append_edge_arg(ir, p as usize, BlockId(b), incoming)?;
                    }
                }
            }
        }
        changed = true;
    }

    Ok(changed)
}

/// Partial Escape Analysis / Allocation Sinking: when a `StructNew` / `StructNewDefault` /
/// `ArrayNewFixed` allocated in `def_bb` never escapes inside `def_bb` and escapes (or mutates)
/// ONLY inside a single dominated cold/slow successor `sink_bb` (with sole predecessor `def_bb`
/// and at least one non-escaping sibling successor), replaces all hot-path reads with SSA field
/// values and sinks the GC allocation to the entry of `sink_bb` so the hot non-escaping path
/// performs ZERO GC allocation.
fn sink_partially_escaping_gc_allocs(
    ir: &mut IrFunc,
    module: &X64Module,
    cfg: &mut CfgCache,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    const MAX_ARRAY_SINK_LEN: usize = 8;
    const MAX_SINK_CANDIDATES: usize = 64;

    let dom = cfg.analysis(ir, budget)?;
    if dom.rpo.len() != ir.blocks.len() {
        return Ok(false);
    }

    struct SinkCand {
        obj: Val,
        def_bb: u32,
        kind: GcAllocKind,
        escaped_in_def: bool,
        has_mut_in_def: bool,
        has_non_sink_read: bool,
        escape_or_mut_bbs: Vec<u32>,
        read_only_bbs: Vec<u32>,
    }

    let mut const_i32: HashMap<Val, i32> = fx_map();
    let mut cand_map: HashMap<Val, usize> = fx_map();
    let mut cands: Vec<SinkCand> = Vec::new();

    for (bi, bb) in ir.blocks.iter().enumerate() {
        let bu = bi as u32;
        let has_branch_succs = {
            let succs = dom.succs(bu);
            succs.len() >= 2 && succs.iter().any(|&s| s != succs[0])
        };
        for inst in &bb.insts {
            let Some(r) = inst.res else { continue };
            match inst.op {
                Op::ConstI32(c) => {
                    const_i32.insert(r, c);
                }
                Op::StructNew { ty, fields }
                    if has_branch_succs && cands.len() < MAX_SINK_CANDIDATES =>
                {
                    cand_map.insert(r, cands.len());
                    cands.push(SinkCand {
                        obj: r,
                        def_bb: bu,
                        kind: GcAllocKind::Struct {
                            ty,
                            init_fields: Some(fields),
                        },
                        escaped_in_def: false,
                        has_mut_in_def: false,
                        has_non_sink_read: false,
                        escape_or_mut_bbs: Vec::new(),
                        read_only_bbs: Vec::new(),
                    });
                }
                Op::StructNewDefault(ty)
                    if has_branch_succs && cands.len() < MAX_SINK_CANDIDATES =>
                {
                    if let crate::x64::module::GcCompositeInfo::Struct { .. } =
                        module.gc_type(ty).composite
                    {
                        cand_map.insert(r, cands.len());
                        cands.push(SinkCand {
                            obj: r,
                            def_bb: bu,
                            kind: GcAllocKind::Struct {
                                ty,
                                init_fields: None,
                            },
                            escaped_in_def: false,
                            has_mut_in_def: false,
                            has_non_sink_read: false,
                            escape_or_mut_bbs: Vec::new(),
                            read_only_bbs: Vec::new(),
                        });
                    }
                }
                Op::ArrayNewFixed { ty, elems }
                    if has_branch_succs
                        && (elems.len as usize) <= MAX_ARRAY_SINK_LEN
                        && cands.len() < MAX_SINK_CANDIDATES =>
                {
                    cand_map.insert(r, cands.len());
                    cands.push(SinkCand {
                        obj: r,
                        def_bb: bu,
                        kind: GcAllocKind::Array { ty, elems },
                        escaped_in_def: false,
                        has_mut_in_def: false,
                        has_non_sink_read: false,
                        escape_or_mut_bbs: Vec::new(),
                        read_only_bbs: Vec::new(),
                    });
                }
                _ => {}
            }
        }
    }
    if cands.is_empty() {
        return Ok(false);
    }

    let push_uniq = |v: &mut Vec<u32>, b: u32| {
        if v.last() != Some(&b) && !v.contains(&b) {
            v.push(b);
        }
    };

    for (bi, bb) in ir.blocks.iter().enumerate() {
        let bu = bi as u32;
        for inst in &bb.insts {
            match inst.op {
                Op::StructGet { obj, .. } => {
                    if let Some(&ci) = cand_map.get(&obj) {
                        let c = &mut cands[ci];
                        if matches!(c.kind, GcAllocKind::Struct { .. }) {
                            if bu == c.def_bb {
                                c.has_non_sink_read = true;
                            } else {
                                push_uniq(&mut c.read_only_bbs, bu);
                            }
                        } else if bu == c.def_bb {
                            c.escaped_in_def = true;
                        } else {
                            push_uniq(&mut c.escape_or_mut_bbs, bu);
                        }
                    }
                }
                Op::StructSet { obj, val, .. } => {
                    if let Some(&ci) = cand_map.get(&obj) {
                        let c = &mut cands[ci];
                        if bu == c.def_bb {
                            if matches!(c.kind, GcAllocKind::Struct { .. }) && val != obj {
                                c.has_mut_in_def = true;
                            } else {
                                c.escaped_in_def = true;
                            }
                        } else {
                            push_uniq(&mut c.escape_or_mut_bbs, bu);
                        }
                    }
                    if let Some(&vi) = cand_map.get(&val) {
                        let vc = &mut cands[vi];
                        if bu == vc.def_bb {
                            vc.escaped_in_def = true;
                        } else {
                            push_uniq(&mut vc.escape_or_mut_bbs, bu);
                        }
                    }
                }
                Op::ArrayLen(arr) => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        let c = &mut cands[ci];
                        if matches!(c.kind, GcAllocKind::Array { .. }) {
                            if bu == c.def_bb {
                                c.has_non_sink_read = true;
                            } else {
                                push_uniq(&mut c.read_only_bbs, bu);
                            }
                        } else if bu == c.def_bb {
                            c.escaped_in_def = true;
                        } else {
                            push_uniq(&mut c.escape_or_mut_bbs, bu);
                        }
                    }
                }
                Op::ArrayGet { arr, idx, .. } => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        let c = &mut cands[ci];
                        let ok = match c.kind {
                            GcAllocKind::Array { elems, .. } => const_i32
                                .get(&idx)
                                .is_some_and(|&k| k >= 0 && (k as usize) < elems.len as usize),
                            _ => false,
                        };
                        if ok {
                            if bu == c.def_bb {
                                c.has_non_sink_read = true;
                            } else {
                                push_uniq(&mut c.read_only_bbs, bu);
                            }
                        } else if bu == c.def_bb {
                            c.escaped_in_def = true;
                        } else {
                            push_uniq(&mut c.escape_or_mut_bbs, bu);
                        }
                    }
                    if let Some(&ii) = cand_map.get(&idx) {
                        let ic = &mut cands[ii];
                        if bu == ic.def_bb {
                            ic.escaped_in_def = true;
                        } else {
                            push_uniq(&mut ic.escape_or_mut_bbs, bu);
                        }
                    }
                }
                Op::ArraySet { arr, idx, val, .. } => {
                    if let Some(&ci) = cand_map.get(&arr) {
                        let c = &mut cands[ci];
                        let ok = match c.kind {
                            GcAllocKind::Array { elems, .. } => {
                                val != arr
                                    && const_i32.get(&idx).is_some_and(|&k| {
                                        k >= 0 && (k as usize) < elems.len as usize
                                    })
                            }
                            _ => false,
                        };
                        if bu == c.def_bb {
                            if ok {
                                c.has_mut_in_def = true;
                            } else {
                                c.escaped_in_def = true;
                            }
                        } else {
                            push_uniq(&mut c.escape_or_mut_bbs, bu);
                        }
                    }
                    if let Some(&ii) = cand_map.get(&idx) {
                        let ic = &mut cands[ii];
                        if bu == ic.def_bb {
                            ic.escaped_in_def = true;
                        } else {
                            push_uniq(&mut ic.escape_or_mut_bbs, bu);
                        }
                    }
                    if let Some(&vi) = cand_map.get(&val) {
                        let vc = &mut cands[vi];
                        if bu == vc.def_bb {
                            vc.escaped_in_def = true;
                        } else {
                            push_uniq(&mut vc.escape_or_mut_bbs, bu);
                        }
                    }
                }
                Op::I64Eqz(v) => {
                    if let Some(&ci) = cand_map.get(&v) {
                        let c = &mut cands[ci];
                        if bu == c.def_bb {
                            c.has_non_sink_read = true;
                        } else {
                            push_uniq(&mut c.read_only_bbs, bu);
                        }
                    }
                }
                _ => {
                    inst.op.for_each_use(&ir.val_pool, |u| {
                        if let Some(&ci) = cand_map.get(&u) {
                            let c = &mut cands[ci];
                            if bu == c.def_bb {
                                c.escaped_in_def = true;
                            } else {
                                push_uniq(&mut c.escape_or_mut_bbs, bu);
                            }
                        }
                    });
                }
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if let Some(&ci) = cand_map.get(&u) {
                let c = &mut cands[ci];
                if bu == c.def_bb {
                    c.escaped_in_def = true;
                } else {
                    push_uniq(&mut c.escape_or_mut_bbs, bu);
                }
            }
        });
    }

    // Select eligible `(cand_idx, sink_bb)` pairs using `dom` before mutating `ir`.
    struct SinkPlan {
        obj: Val,
        def_bb: u32,
        sink_bb: u32,
        kind: GcAllocKind,
        has_mut_in_def: bool,
        non_sink_read_bbs: Vec<u32>,
        need_field_vals: bool,
    }
    let mut plans: Vec<SinkPlan> = Vec::new();
    for c in cands {
        if c.escaped_in_def || c.escape_or_mut_bbs.is_empty() {
            continue;
        }
        let succs = dom.succs(c.def_bb);
        let mut chosen_sink: Option<u32> = None;
        for &s in succs {
            if s == c.def_bb {
                continue;
            }
            let preds = dom.preds(s);
            if preds.is_empty() || !preds.iter().all(|&p| p == c.def_bb) {
                continue;
            }
            if !succs.iter().any(|&other| other != s) {
                continue;
            }
            if c.escape_or_mut_bbs.iter().all(|&eb| dom.dominates(s, eb)) {
                chosen_sink = Some(s);
                break;
            }
        }
        let Some(sink_bb) = chosen_sink else {
            continue;
        };

        // Ensure no read-only block outside `dom(sink_bb)` is reachable from `sink_bb`
        // (without returning to `def_bb`, which re-allocates `obj`), so mutations inside
        // `sink_bb` can never be observed at non-dominated read blocks.
        let mut reach_from_sink: HashSet<u32> = fx_set();
        let mut wl = vec![sink_bb];
        reach_from_sink.insert(sink_bb);
        while let Some(cur) = wl.pop() {
            for &nx in dom.succs(cur) {
                if nx != c.def_bb && reach_from_sink.insert(nx) {
                    wl.push(nx);
                }
            }
        }
        let mut non_sink_read_bbs = Vec::new();
        let mut safe = true;
        for &rb in &c.read_only_bbs {
            if !dom.dominates(sink_bb, rb) {
                if reach_from_sink.contains(&rb) {
                    safe = false;
                    break;
                }
                non_sink_read_bbs.push(rb);
            }
        }
        if !safe {
            continue;
        }
        let need_field_vals =
            c.has_mut_in_def || c.has_non_sink_read || !non_sink_read_bbs.is_empty();
        plans.push(SinkPlan {
            obj: c.obj,
            def_bb: c.def_bb,
            sink_bb,
            kind: c.kind,
            has_mut_in_def: c.has_mut_in_def,
            non_sink_read_bbs,
            need_field_vals,
        });
    }
    if plans.is_empty() {
        return Ok(false);
    }

    let mut changed = false;
    // Collect sunk instructions per `sink_bb` (preserving `def_bb` instruction order).
    let mut sunk_for_bb: HashMap<u32, Vec<Inst>> = fx_map();

    for plan in plans {
        let field_storages: Vec<crate::x64::module::GcStorageKind> = match plan.kind {
            GcAllocKind::Struct { ty, .. } => match module.gc_type(ty).composite {
                crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } => {
                    fields.iter().map(|f| f.storage).collect()
                }
                _ => continue,
            },
            GcAllocKind::Array { ty, elems } => match module.gc_type(ty).composite {
                crate::x64::module::GcCompositeInfo::Array { elem, .. } => {
                    vec![elem; elems.len as usize]
                }
                _ => continue,
            },
        };
        let n_fields = field_storages.len();
        if ir.val_tys.len().saturating_add(n_fields) > MAX_IR_VALS_PER_FN
            || ir.val_pool.len().saturating_add(n_fields) > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        let mut default_defs: Vec<(Val, Op)> = Vec::new();
        let mut cur_fields: Vec<Val> = match plan.kind {
            GcAllocKind::Struct {
                init_fields: Some(r),
                ..
            } => ir.pool_slice(r).to_vec(),
            GcAllocKind::Array { elems, .. } => ir.pool_slice(elems).to_vec(),
            GcAllocKind::Struct {
                init_fields: None, ..
            } => {
                if plan.need_field_vals {
                    let mut fvals = Vec::with_capacity(n_fields);
                    for &st in &field_storages {
                        let (z_ty, z_op, rk) = gc_storage_ty_and_zero(ir, st);
                        let zv = ir.push_val(z_ty);
                        if ir.uses_gc {
                            ir.val_ref_kinds[zv.0 as usize] = rk;
                        }
                        fvals.push(zv);
                        default_defs.push((zv, z_op));
                    }
                    fvals
                } else {
                    Vec::new()
                }
            }
        };

        let obj = plan.obj;
        let old_def = std::mem::take(&mut ir.blocks[plan.def_bb as usize].insts);
        let mut new_def = Vec::with_capacity(old_def.len() + default_defs.len());
        for mut inst in old_def {
            if inst.res == Some(obj)
                && matches!(
                    inst.op,
                    Op::StructNew { .. } | Op::StructNewDefault(_) | Op::ArrayNewFixed { .. }
                )
            {
                for (zv, z_op) in default_defs.drain(..) {
                    new_def.push(Inst {
                        res: Some(zv),
                        op: z_op,
                    });
                }
                continue;
            }
            match inst.op {
                Op::StructSet {
                    field,
                    obj: target,
                    val,
                    ..
                } if target == obj => {
                    cur_fields[field as usize] = val;
                    continue;
                }
                Op::StructGet {
                    field,
                    kind,
                    obj: target,
                    ..
                } if target == obj => {
                    inst.op = gc_field_read_op(kind, cur_fields[field as usize]);
                    new_def.push(inst);
                }
                Op::ArraySet { arr, idx, val, .. } if arr == obj => {
                    let k = const_i32[&idx] as usize;
                    cur_fields[k] = val;
                    continue;
                }
                Op::ArrayGet { kind, arr, idx, .. } if arr == obj => {
                    let k = const_i32[&idx] as usize;
                    inst.op = gc_field_read_op(kind, cur_fields[k]);
                    new_def.push(inst);
                }
                Op::ArrayLen(arr) if arr == obj => {
                    inst.op = Op::ConstI32(n_fields as i32);
                    new_def.push(inst);
                }
                Op::I64Eqz(v) if v == obj => {
                    inst.op = Op::ConstI32(0);
                    new_def.push(inst);
                }
                _ => new_def.push(inst),
            }
        }
        ir.blocks[plan.def_bb as usize].insts = new_def;

        // Replace non-escaping reads in all hot blocks outside `dom(sink_bb)`.
        for rb in plan.non_sink_read_bbs {
            for inst in &mut ir.blocks[rb as usize].insts {
                match inst.op {
                    Op::StructGet {
                        field,
                        kind,
                        obj: target,
                        ..
                    } if target == obj => {
                        inst.op = gc_field_read_op(kind, cur_fields[field as usize]);
                    }
                    Op::ArrayGet { kind, arr, idx, .. } if arr == obj => {
                        let k = const_i32[&idx] as usize;
                        inst.op = gc_field_read_op(kind, cur_fields[k]);
                    }
                    Op::ArrayLen(arr) if arr == obj => {
                        inst.op = Op::ConstI32(n_fields as i32);
                    }
                    Op::I64Eqz(v) if v == obj => {
                        inst.op = Op::ConstI32(0);
                    }
                    _ => {}
                }
            }
        }

        // Materialize the sunk allocation instruction for the entry of `sink_bb`.
        let sunk_op = match plan.kind {
            GcAllocKind::Struct { ty, init_fields } => {
                if init_fields.is_none() && !plan.has_mut_in_def {
                    Op::StructNewDefault(ty)
                } else {
                    let fields = ir.push_pool(&cur_fields)?;
                    Op::StructNew { ty, fields }
                }
            }
            GcAllocKind::Array { ty, .. } => {
                let elems = ir.push_pool(&cur_fields)?;
                Op::ArrayNewFixed { ty, elems }
            }
        };
        sunk_for_bb.entry(plan.sink_bb).or_default().push(Inst {
            res: Some(obj),
            op: sunk_op,
        });
        changed = true;
    }

    for (sink_bb, mut prefix) in sunk_for_bb {
        let old = std::mem::take(&mut ir.blocks[sink_bb as usize].insts);
        prefix.extend(old);
        ir.blocks[sink_bb as usize].insts = prefix;
    }

    Ok(changed)
}

/// Late scaled-addition folding: rewrites `base + (idx << {1,2,3})`, `base + (idx * {2,4,8})`,
/// `(x << 1) + disp`, and `AddScaled(..., 0) + disp` (for both `i32` and `i64`) into `Op::AddScaled`,
/// collapsing `wrap + shl + add + disp` indexing sequences into a single 1-cycle `lea` on x64
/// (and shifted add on AArch64). Only folds when every use of the shifted/intermediate value is
/// foldable, guaranteeing strictly fewer instructions and zero live-range inflation.
fn fold_add_scaled(ir: &mut IrFunc, scratch: &mut Stage2Scratch) -> bool {
    let mut has_add = false;
    let mut has_scale = false;
    'scan: for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::I32Bin(IntBinOp::Add, a, b) | Op::I64Bin(IntBinOp::Add, a, b) => {
                    has_add = true;
                    if a == b {
                        has_scale = true;
                    }
                }
                Op::I32BinImm(IntBinOp::Add | IntBinOp::Sub, ..)
                | Op::I64BinImm(IntBinOp::Add | IntBinOp::Sub, ..) => has_add = true,
                Op::I32BinImm(IntBinOp::Shl, _, imm) if (1..=3).contains(&((imm as u32) & 31)) => {
                    has_scale = true;
                }
                Op::I64BinImm(IntBinOp::Shl, _, imm) if (1..=3).contains(&((imm as u32) & 63)) => {
                    has_scale = true;
                }
                Op::I32BinImm(IntBinOp::Mul, _, 2 | 4 | 8)
                | Op::I64BinImm(IntBinOp::Mul, _, 2 | 4 | 8) => has_scale = true,
                _ => {}
            }
            if has_add && has_scale {
                break 'scan;
            }
        }
    }
    if !has_add || !has_scale {
        return false;
    }

    let n_vals = ir.val_tys.len();
    scratch.as_def_wrap.clear();
    if scratch.as_def_wrap.capacity() > 16_384 && n_vals <= 4096 {
        scratch.as_def_wrap.shrink_to(4096);
    }
    scratch.as_def_wrap.resize(n_vals, None);
    scratch.as_scaled_def.clear();
    if scratch.as_scaled_def.capacity() > 16_384 && n_vals <= 4096 {
        scratch.as_scaled_def.shrink_to(4096);
    }
    scratch.as_scaled_def.resize(n_vals, None);
    scratch.as_use_count.clear();
    if scratch.as_use_count.capacity() > 16_384 && n_vals <= 4096 {
        scratch.as_use_count.shrink_to(4096);
    }
    scratch.as_use_count.resize(n_vals, 0);
    scratch.as_add_fold_uses.clear();
    if scratch.as_add_fold_uses.capacity() > 16_384 && n_vals <= 4096 {
        scratch.as_add_fold_uses.shrink_to(4096);
    }
    scratch.as_add_fold_uses.resize(n_vals, 0);
    let def_wrap = &mut scratch.as_def_wrap;
    let scaled_def = &mut scratch.as_scaled_def;
    let use_count = &mut scratch.as_use_count;
    let add_fold_uses = &mut scratch.as_add_fold_uses;

    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                match inst.op {
                    Op::I32WrapI64(wide) => def_wrap[r.0 as usize] = Some(wide),
                    Op::I32BinImm(IntBinOp::Shl, x, imm) => {
                        let s = (imm as u32) & 31;
                        if (1..=3).contains(&s) {
                            scaled_def[r.0 as usize] = Some((false, x, s as u8));
                        }
                    }
                    Op::I32BinImm(IntBinOp::Mul, x, imm @ (2 | 4 | 8)) => {
                        scaled_def[r.0 as usize] =
                            Some((false, x, (imm as u32).trailing_zeros() as u8));
                    }
                    Op::I64BinImm(IntBinOp::Shl, x, imm) => {
                        let s = (imm as u32) & 63;
                        if (1..=3).contains(&s) {
                            scaled_def[r.0 as usize] = Some((true, x, s as u8));
                        }
                    }
                    Op::I64BinImm(IntBinOp::Mul, x, imm @ (2 | 4 | 8)) => {
                        scaled_def[r.0 as usize] =
                            Some((true, x, (imm as u32).trailing_zeros() as u8));
                    }
                    Op::I32Bin(IntBinOp::Add, a, b) if a == b => {
                        scaled_def[r.0 as usize] = Some((false, a, 1));
                    }
                    Op::I64Bin(IntBinOp::Add, a, b) if a == b => {
                        scaled_def[r.0 as usize] = Some((true, a, 1));
                    }
                    _ => {}
                }
            }
            inst.op.for_each_use(&ir.val_pool, |u| {
                use_count[u.0 as usize] = use_count[u.0 as usize].saturating_add(1);
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            use_count[u.0 as usize] = use_count[u.0 as usize].saturating_add(1);
        });
    }

    let pick_scaled = |is64: bool, a: Val, b: Val| -> Option<(Val, Val, Val, u8)> {
        if a == b {
            return None;
        }
        if let Some((s64, idx, sh)) = scaled_def[b.0 as usize]
            && s64 == is64
        {
            return Some((a, b, idx, sh));
        }
        if let Some((s64, idx, sh)) = scaled_def[a.0 as usize]
            && s64 == is64
        {
            return Some((b, a, idx, sh));
        }
        None
    };

    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::I32Bin(IntBinOp::Add, a, b) => {
                    if let Some((_, sv, _, _)) = pick_scaled(false, a, b) {
                        add_fold_uses[sv.0 as usize] =
                            add_fold_uses[sv.0 as usize].saturating_add(1);
                    }
                }
                Op::I64Bin(IntBinOp::Add, a, b) => {
                    if let Some((_, sv, _, _)) = pick_scaled(true, a, b) {
                        add_fold_uses[sv.0 as usize] =
                            add_fold_uses[sv.0 as usize].saturating_add(1);
                    }
                }
                Op::I32BinImm(IntBinOp::Add, sv, _) | Op::I32BinImm(IntBinOp::Sub, sv, _) => {
                    if let Some((false, _, 1)) = scaled_def[sv.0 as usize] {
                        add_fold_uses[sv.0 as usize] =
                            add_fold_uses[sv.0 as usize].saturating_add(1);
                    }
                }
                Op::I64BinImm(IntBinOp::Add, sv, _) | Op::I64BinImm(IntBinOp::Sub, sv, _) => {
                    if let Some((true, _, 1)) = scaled_def[sv.0 as usize] {
                        add_fold_uses[sv.0 as usize] =
                            add_fold_uses[sv.0 as usize].saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }

    let mut changed = false;
    for bb in &mut ir.blocks {
        for inst in &mut bb.insts {
            match inst.op {
                Op::I32Bin(IntBinOp::Add, a, b) | Op::I64Bin(IntBinOp::Add, a, b) => {
                    let is64 = matches!(inst.op, Op::I64Bin(..));
                    let Some((mut base, sv, mut idx, shift)) = pick_scaled(is64, a, b) else {
                        continue;
                    };
                    if add_fold_uses[sv.0 as usize] != use_count[sv.0 as usize] {
                        continue;
                    }
                    if !is64 {
                        if use_count[idx.0 as usize] == 1
                            && let Some(wide) = def_wrap[idx.0 as usize]
                        {
                            idx = wide;
                        }
                        if use_count[base.0 as usize] == 1
                            && let Some(wide) = def_wrap[base.0 as usize]
                        {
                            base = wide;
                        }
                    }
                    inst.op = Op::AddScaled {
                        is64,
                        base,
                        idx,
                        shift,
                        disp: 0,
                    };
                    changed = true;
                }
                Op::I32BinImm(bop @ (IntBinOp::Add | IntBinOp::Sub), sv, imm)
                | Op::I64BinImm(bop @ (IntBinOp::Add | IntBinOp::Sub), sv, imm) => {
                    let is64 = matches!(inst.op, Op::I64BinImm(..));
                    let disp = if bop == IntBinOp::Add {
                        imm
                    } else if let Some(neg) = imm.checked_neg() {
                        neg
                    } else {
                        continue;
                    };
                    if let Some((s64, mut x, 1)) = scaled_def[sv.0 as usize]
                        && s64 == is64
                        && add_fold_uses[sv.0 as usize] == use_count[sv.0 as usize]
                    {
                        if !is64
                            && use_count[x.0 as usize] == 1
                            && let Some(wide) = def_wrap[x.0 as usize]
                        {
                            x = wide;
                        }
                        // `(x << 1) + disp` == `x + x*1 + disp` -> single `lea dst, [x + x + disp]`.
                        inst.op = Op::AddScaled {
                            is64,
                            base: x,
                            idx: x,
                            shift: 0,
                            disp,
                        };
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
    // Second tiny sweep: fold single-use `AddScaled { disp: 0 } + imm` -> `AddScaled { disp: imm }`.
    if changed {
        let mut as_def: Vec<Option<(bool, Val, Val, u8)>> = vec![None; n_vals];
        for bb in &ir.blocks {
            for inst in &bb.insts {
                if let (
                    Some(r),
                    Op::AddScaled {
                        is64,
                        base,
                        idx,
                        shift,
                        disp: 0,
                    },
                ) = (inst.res, inst.op)
                    && use_count[r.0 as usize] == 1
                {
                    as_def[r.0 as usize] = Some((is64, base, idx, shift));
                }
            }
        }
        for bb in &mut ir.blocks {
            for inst in &mut bb.insts {
                match inst.op {
                    Op::I32BinImm(bop @ (IntBinOp::Add | IntBinOp::Sub), sv, imm)
                    | Op::I64BinImm(bop @ (IntBinOp::Add | IntBinOp::Sub), sv, imm) => {
                        let is64 = matches!(inst.op, Op::I64BinImm(..));
                        let disp = if bop == IntBinOp::Add {
                            imm
                        } else if let Some(neg) = imm.checked_neg() {
                            neg
                        } else {
                            continue;
                        };
                        if let Some((s64, base, idx, shift)) = as_def[sv.0 as usize]
                            && s64 == is64
                        {
                            inst.op = Op::AddScaled {
                                is64,
                                base,
                                idx,
                                shift,
                                disp,
                            };
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    changed
}

/// Collapses signed Euclidean modulo by a positive power of two:
///   `r = v rem_s 2^k; (r < 0) ? (r + 2^k) : r`  ==>  `v & (2^k - 1)`
/// (exact for every 32-bit and 64-bit signed integer including `MIN`, negatives, and multiples of `2^k`),
/// and removes redundant `x & mask` on known 0/1 boolean results when `(mask & 1) == 1`.
fn fold_euclidean_pow2_rem(ir: &mut IrFunc, scratch: &mut Stage2Scratch) -> bool {
    let mut has_rem = false;
    let mut has_sel = false;
    let mut has_and = false;
    let mut has_bool_cmp = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::I32BinImm(IntBinOp::RemS, _, n) if n > 0 && (n as u32).is_power_of_two() => {
                    has_rem = true;
                }
                Op::I64BinImm(IntBinOp::RemS, _, n) if n > 0 && (n as u32).is_power_of_two() => {
                    has_rem = true;
                }
                Op::CmpSelect { .. } | Op::Select { .. } => has_sel = true,
                Op::I32BinImm(IntBinOp::And, _, m) if (m & 1) == 1 => has_and = true,
                Op::I32Cmp(..)
                | Op::I32CmpImm(..)
                | Op::I64Cmp(..)
                | Op::I64CmpImm(..)
                | Op::F32Cmp(..)
                | Op::F64Cmp(..)
                | Op::I32Eqz(_)
                | Op::I64Eqz(_) => has_bool_cmp = true,
                _ => {}
            }
        }
    }
    let do_euclid = has_rem && has_sel;
    let do_bool_and = has_and && has_bool_cmp;
    if !do_euclid && !do_bool_and {
        return false;
    }

    let n_vals = ir.val_tys.len();
    let mut changed = false;

    // Fast, zero-allocation `bool01 & odd_mask` elision using worker-local epoch-stamped scratch.
    if do_bool_and {
        scratch.bool01_epoch = scratch.bool01_epoch.wrapping_add(1);
        if scratch.bool01_epoch == 0 {
            scratch.bool01_stamp.fill(0);
            scratch.bool01_epoch = 1;
        }
        if scratch.bool01_stamp.len() < n_vals {
            scratch.bool01_stamp.resize(n_vals, 0);
        }
        let ep = scratch.bool01_epoch;
        let stamp = &mut scratch.bool01_stamp;
        let mut any_hit = false;
        for bb in &ir.blocks {
            for inst in &bb.insts {
                if let Some(res) = inst.res {
                    match inst.op {
                        Op::I32Cmp(..)
                        | Op::I32CmpImm(..)
                        | Op::I64Cmp(..)
                        | Op::I64CmpImm(..)
                        | Op::F32Cmp(..)
                        | Op::F64Cmp(..)
                        | Op::I32Eqz(_)
                        | Op::I64Eqz(_) => {
                            stamp[res.0 as usize] = ep;
                        }
                        Op::I32BinImm(IntBinOp::And, a, m)
                            if (m & 1) == 1 && stamp[a.0 as usize] == ep =>
                        {
                            stamp[res.0 as usize] = ep;
                            any_hit = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if any_hit {
            scratch.subst.clear();
            scratch.subst.extend((0..n_vals as u32).map(Val));
            let subst = &mut scratch.subst;
            let mut any_subst = false;
            for bb in &ir.blocks {
                for inst in &bb.insts {
                    if let (Some(res), Op::I32BinImm(IntBinOp::And, a, m)) = (inst.res, inst.op)
                        && (m & 1) == 1
                        && stamp[a.0 as usize] == ep
                    {
                        subst[res.0 as usize] = subst[a.0 as usize];
                        any_subst = true;
                    }
                }
            }
            if any_subst {
                let mut pool = std::mem::take(&mut ir.val_pool);
                for bb in &mut ir.blocks {
                    for inst in &mut bb.insts {
                        rewrite_op_uses(&mut inst.op, &mut pool, subst);
                    }
                    rewrite_term_uses(&mut bb.term, &mut pool, &ir.br_tables, subst);
                }
                ir.val_pool = pool;
                changed = true;
            }
        }
    }

    if !do_euclid {
        return changed;
    }

    let mut def_op: Vec<Option<Op>> = vec![None; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(res) = inst.res {
                def_op[res.0 as usize] = Some(inst.op);
            }
        }
    }

    let is_const32 = |v: Val, k: i32| -> bool {
        matches!(def_op[v.0 as usize], Some(Op::ConstI32(c)) if c == k)
    };
    let is_const64 = |v: Val, k: i64| -> bool {
        matches!(def_op[v.0 as usize], Some(Op::ConstI64(c)) if c == k)
    };

    let is_add_const32 = |v: Val, base: Val, k: i32| -> bool {
        match def_op[v.0 as usize] {
            Some(Op::I32BinImm(IntBinOp::Add, a, imm)) => a == base && imm == k,
            Some(Op::I32Bin(IntBinOp::Add, a, b)) => {
                (a == base && is_const32(b, k)) || (b == base && is_const32(a, k))
            }
            _ => false,
        }
    };
    let is_add_const64 = |v: Val, base: Val, k: i64| -> bool {
        match def_op[v.0 as usize] {
            Some(Op::I64BinImm(IntBinOp::Add, a, imm)) => a == base && i64::from(imm) == k,
            Some(Op::I64Bin(IntBinOp::Add, a, b)) => {
                (a == base && is_const64(b, k)) || (b == base && is_const64(a, k))
            }
            _ => false,
        }
    };

    for bb in &mut ir.blocks {
        for inst in &mut bb.insts {
            // Extract `(is64, cmp_op, cmp_lhs, tv, fv)` where `cmp_rhs == 0`.
            let candidate = match inst.op {
                Op::CmpSelect {
                    kind: CmpBranchKind::I64Imm(cop, 0),
                    a,
                    tv,
                    fv,
                    ..
                } => Some((true, cop, a, tv, fv)),
                Op::CmpSelect {
                    kind: CmpBranchKind::I64(cop),
                    a,
                    b,
                    tv,
                    fv,
                } if is_const64(b, 0) => Some((true, cop, a, tv, fv)),
                Op::CmpSelect {
                    kind: CmpBranchKind::I32Imm(cop, 0),
                    a,
                    tv,
                    fv,
                    ..
                } => Some((false, cop, a, tv, fv)),
                Op::CmpSelect {
                    kind: CmpBranchKind::I32(cop),
                    a,
                    b,
                    tv,
                    fv,
                } if is_const32(b, 0) => Some((false, cop, a, tv, fv)),
                Op::Select { cond, a: tv, b: fv } => match def_op[cond.0 as usize] {
                    Some(Op::I64CmpImm(cop, a, 0)) => Some((true, cop, a, tv, fv)),
                    Some(Op::I64Cmp(cop, a, b)) if is_const64(b, 0) => Some((true, cop, a, tv, fv)),
                    Some(Op::I32CmpImm(cop, a, 0)) => Some((false, cop, a, tv, fv)),
                    Some(Op::I32Cmp(cop, a, b)) if is_const32(b, 0) => {
                        Some((false, cop, a, tv, fv))
                    }
                    _ => None,
                },
                _ => None,
            };
            let Some((is64, cop, r, tv, fv)) = candidate else {
                continue;
            };
            let (neg_val, nonneg_val) = match cop {
                CmpOp::LtS => (tv, fv),
                CmpOp::GeS => (fv, tv),
                _ => continue,
            };
            if nonneg_val != r {
                continue;
            }
            if is64 {
                if let Some(Op::I64BinImm(IntBinOp::RemS, v, n)) = def_op[r.0 as usize]
                    && n > 0
                    && (n as u32).is_power_of_two()
                    && is_add_const64(neg_val, r, i64::from(n))
                {
                    inst.op = Op::I64BinImm(IntBinOp::And, v, n - 1);
                    changed = true;
                }
            } else if let Some(Op::I32BinImm(IntBinOp::RemS, v, n)) = def_op[r.0 as usize]
                && n > 0
                && (n as u32).is_power_of_two()
                && is_add_const32(neg_val, r, n)
            {
                inst.op = Op::I32BinImm(IntBinOp::And, v, n - 1);
                changed = true;
            }
        }
    }

    changed
}
