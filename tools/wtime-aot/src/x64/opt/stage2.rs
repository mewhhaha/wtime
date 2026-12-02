//! Per-function Stage 2 pass scheduling and scalar cleanup.

use super::cfg::{
    flatten_subst, if_convert_trivial_diamonds, rewrite_op_uses, rewrite_term_uses,
    split_short_circuit_branches, thread_empty_branch_trampolines, thread_short_circuit_joins,
};
use super::gvn::{
    OP_FLAG_BYTE_LOAD, OP_FLAG_BYTE_STORE, OP_FLAG_DIV_REM, OP_FLAG_F64_LOAD, OP_FLAG_SELECT,
    OP_FLAG_UNCHECKED_MEM, OP_FLAG_V128_MEM, run_dom_gvn_and_bce_with_scratch,
};
use super::loop_control::{
    narrow_equality_filtered_loops, peel_boundary_clamped_loops, rotate_counted_loops,
    unroll_counted_loops_4x, unroll_small_constant_loops,
};
use super::loop_scalar::{
    fold_scaled_mem_addrs, forward_loop_carried_scaled_loads, lower_loop_magic_div_i32,
    optimize_sift_down_loops, run_licm_with_guarded_preheader, schedule_loop_fp_chains,
    share_const_div_rem, split_live_ranges_for_regalloc, strength_reduce_loop_add_scaled,
};
use super::loop_vector::{
    vectorize_byte_blur3_loops, vectorize_byte_sum_loops, vectorize_f64_axpy_loops,
    vectorize_general_counted_loops, vectorize_pure_outer_loops,
};
use super::loop_versioning::{
    if_convert_two_ptr_merge_loops, version_checked_counted_loops, version_dynamic_counted_loops,
};
use super::slp::{
    narrow_checked_vector_loads, slp_fuse_byte_mask32, slp_fuse_f64x4, slp_fuse_v128_wide,
    slp_vectorize_f32_packs, slp_vectorize_f64x2,
};
use super::{
    HashMap, HashSet, ModuleEffects, Res, Stage2Scratch, fx_map, fx_map_cap, fx_set,
    intern_v128_const, prune_block_params_with_scratch, rebuild_cfg_and_prune_into,
};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, OptIrScratch, Ty, Val, ValRange,
    optimize_ir_with_budget_and_scratch,
};
use crate::x64::module::{CompileBudget, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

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
    let allow_bce = !spectre_mitigations;
    // WTPGO1 records function entries and indirect targets but no loop trip profile.
    // Keep scalar cleanup active and avoid duplicating unprofiled loop bodies.
    let expand_loops = !optimize_for_size;
    let pack_slp = allow_bce && !optimize_for_size;
    // Take `dom`, `cfg_scratch`, `prune_scratch` temporarily so we can pass `&dom` alongside `&mut scratch`.
    let mut dom = std::mem::take(&mut scratch.dom);
    let mut cfg_sc = std::mem::take(&mut scratch.cfg_scratch);
    let mut prune_sc = std::mem::take(&mut scratch.prune_scratch);

    let res = (|| -> Res<()> {
        // 1. Compact any jump chains left by inlining and prune redundant/dead block params FIRST.
        //    When `ir.early_pruned != 0` (inlining did not touch this function), Phase 5a already
        //    compacted the CFG and pruned dead/redundant block params to fixed-point!
        let early_state = ir.early_pruned;
        if early_state != 0 {
            dom.compute_into(ir, budget, &mut cfg_sc)?;
        } else {
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
        }
        if ir.blocks.len() == 1 {
            let euclid_changed = fold_euclidean_pow2_rem(ir, scratch);
            let pre_arr = lower_small_const_array_news(ir, module)?;
            let pre_sra = scalar_replace_non_escaping_gc(ir, module, budget, &mut scratch.opt_ir)?;
            let (_, gvn_changed) = run_dom_gvn_and_bce_with_scratch(
                ir, &dom, module, effects, allow_bce, budget, scratch,
            )?;
            let arr_fixed_changed = pre_arr || lower_small_const_array_news(ir, module)?;
            let sra_changed =
                pre_sra || scalar_replace_non_escaping_gc(ir, module, budget, &mut scratch.opt_ir)?;
            let op_flags = scratch.op_flags;
            if euclid_changed || gvn_changed || arr_fixed_changed || sra_changed || early_state != 2
            {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
            if sra_changed {
                let (_, gvn2) = run_dom_gvn_and_bce_with_scratch(
                    ir, &dom, module, effects, allow_bce, budget, scratch,
                )?;
                if gvn2 {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                }
            }
            if pack_slp {
                let packed = ((op_flags & OP_FLAG_F64_LOAD) != 0 && slp_vectorize_f64x2(ir, &dom))
                    | slp_vectorize_f32_packs(ir)
                    | ((op_flags & OP_FLAG_V128_MEM) != 0 && narrow_checked_vector_loads(ir));
                if packed {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                }
                if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                    && (slp_fuse_f64x4(ir)
                        | slp_fuse_v128_wide(ir)
                        | slp_fuse_byte_mask32(ir, module))
                {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                }
            } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
            if fold_add_scaled(ir, scratch) {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
            return Ok(());
        }
        if early_state == 0 {
            let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
        }
        // 2. Convert trivial pure `if/else` diamonds into branchless `CmpSelect` and re-compact if any converted.
        let mut cfg_or_ir_mutated = early_state != 2;
        if if_convert_trivial_diamonds(ir) {
            cfg_or_ir_mutated = true;
            let _ = fold_euclidean_pow2_rem(ir, scratch);
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            if ir.blocks.len() == 1 {
                let _ = run_dom_gvn_and_bce_with_scratch(
                    ir, &dom, module, effects, allow_bce, budget, scratch,
                )?;
                let _ = lower_small_const_array_news(ir, module)?;
                let _ = scalar_replace_non_escaping_gc(ir, module, budget, &mut scratch.opt_ir)?;
                let op_flags = scratch.op_flags;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                if pack_slp {
                    let packed = ((op_flags & OP_FLAG_F64_LOAD) != 0
                        && slp_vectorize_f64x2(ir, &dom))
                        | slp_vectorize_f32_packs(ir)
                        | ((op_flags & OP_FLAG_V128_MEM) != 0 && narrow_checked_vector_loads(ir));
                    if packed {
                        optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                    }
                    if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                        && (slp_fuse_f64x4(ir)
                            | slp_fuse_v128_wide(ir)
                            | slp_fuse_byte_mask32(ir, module))
                    {
                        optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                    }
                } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                }
                return Ok(());
            }
            let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
        } else if fold_euclidean_pow2_rem(ir, scratch) {
            cfg_or_ir_mutated = true;
        }
        // 3. LICM (only when natural loops exist) + Dominator GVN/BCE/Store-to-Load + peephole/DCE.
        let mut has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        if has_loops
            && run_licm_with_guarded_preheader(ir, &dom, module, effects, expand_loops, budget)?
        {
            cfg_or_ir_mutated = true;
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        let pre_arr = lower_small_const_array_news(ir, module)?;
        let pre_sra = scalar_replace_non_escaping_gc(ir, module, budget, &mut scratch.opt_ir)?;
        let (folded_branch, gvn_mutated) = run_dom_gvn_and_bce_with_scratch(
            ir, &dom, module, effects, allow_bce, budget, scratch,
        )?;
        let arr_fixed_changed = pre_arr || lower_small_const_array_news(ir, module)?;
        let sra_changed =
            pre_sra || scalar_replace_non_escaping_gc(ir, module, budget, &mut scratch.opt_ir)?;
        let mut op_flags = scratch.op_flags;
        let split_sc = split_short_circuit_branches(ir);
        let prev_blocks = ir.blocks.len();
        if cfg_or_ir_mutated || gvn_mutated || arr_fixed_changed || sra_changed || split_sc {
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
        }
        let mut folded_branch = folded_branch;
        if sra_changed {
            let (fb2, gvn2) = run_dom_gvn_and_bce_with_scratch(
                ir, &dom, module, effects, allow_bce, budget, scratch,
            )?;
            folded_branch |= fb2;
            if gvn2 {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
        }
        let cfg_rebuilt = folded_branch
            || split_sc
            || (prev_blocks > 1 && ir.blocks.iter().skip(1).any(|b| b.preds == 0));
        if cfg_rebuilt {
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        // 4. Prune redundant/dead phis (and dead cross-block vals if CFG rebuilt) exposed by GVN/branch folding.
        if cfg_rebuilt
            || ((cfg_or_ir_mutated || gvn_mutated)
                && ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()))
        {
            let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
        }
        // Re-run trivial & paired-store diamond if-conversion when GVN folded branches
        // (e.g. eliminated inner bounds checks exposing branchless `CmpSelect` + `Store` diamonds).
        if folded_branch && if_convert_trivial_diamonds(ir) {
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
            }
            has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
        }
        // When post-inlining constant reduction turned a trapping `Div`/`Rem` into a pure `BinImm`,
        // convert exposed Euclidean wrap diamonds (`if r < 0 { r + 2^k } else { r }` -> `v & (2^k - 1)`)
        // and re-run LICM so invariant wrapped indices hoist out of inner loops (zero cost when no div reduced).
        if scratch.reduced_div_rem {
            let mut post_div_mut = if_convert_trivial_diamonds(ir);
            post_div_mut |= fold_euclidean_pow2_rem(ir, scratch);
            if post_div_mut {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
                has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
            }
            if has_loops
                && run_licm_with_guarded_preheader(ir, &dom, module, effects, expand_loops, budget)?
            {
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                has_loops = ir.blocks.iter().any(|b| b.is_loop_header);
            }
        }
        // 5-7. Loop-only passes (BCE versioning, loop rotation, constant-trip unrolling, boundary-clamp peeling, SIMD):
        //      skip completely on acyclic functions, and gate specialty passes in O(1) via `op_flags`!
        let mut post_rot_changed = false;
        let mut non_wrap_scaled: HashSet<Val> = fx_set();
        if has_loops {
            let mut versioned_diamond = false;
            let mut versioned_slow_addrs: HashSet<Val> = fx_set();
            if allow_bce
                && (op_flags & OP_FLAG_UNCHECKED_MEM) != 0
                && expand_loops
                && version_checked_counted_loops(
                    ir,
                    &dom,
                    module,
                    budget,
                    &mut non_wrap_scaled,
                    &mut versioned_diamond,
                    &mut versioned_slow_addrs,
                )?
            {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
                // Re-run DOM-GVN + load forwarding only when a multi-block (>= 3) diamond loop was
                // versioned so loads across pure read-only diamonds (e.g. `heapsort` sift_down) forward!
                if versioned_diamond {
                    let (folded_after_ver, gvn_after_ver) = run_dom_gvn_and_bce_with_scratch(
                        ir, &dom, module, effects, allow_bce, budget, scratch,
                    )?;
                    if folded_after_ver || gvn_after_ver {
                        optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                        if folded_after_ver {
                            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                        }
                    }
                }
            }
            if expand_loops && rotate_counted_loops(ir, &dom, budget)? {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if expand_loops && if_convert_two_ptr_merge_loops(ir, &dom) {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            // Full unrolling for tiny innermost constant-trip counted loops (`1..=4` iterations),
            // running up to 2 rounds so nested 3x3 stencil loops (e.g. `dy in -1..2 { dx in -1..2 }`)
            // collapse completely into straight-line code with dead center/guard checks folded away.
            for round in 0..if expand_loops { 2 } else { 0 } {
                let max_body = if round == 0 { 44 } else { 96 };
                if !unroll_small_constant_loops(ir, &dom, max_body) {
                    break;
                }
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
                let (uf, um) = run_dom_gvn_and_bce_with_scratch(
                    ir, &dom, module, effects, allow_bce, budget, scratch,
                )?;
                if uf || um {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                    if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                        let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                    }
                } else {
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                }
                if round == 0 && ir.blocks.iter().any(|b| b.is_loop_header) {
                    if run_licm_with_guarded_preheader(
                        ir,
                        &dom,
                        module,
                        effects,
                        expand_loops,
                        budget,
                    )? {
                        rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                    }
                    if rotate_counted_loops(ir, &dom, budget)? {
                        optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                        rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                        if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                            let _ =
                                prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                        }
                    }
                } else if ir.blocks.iter().any(|b| b.is_loop_header)
                    && run_licm_with_guarded_preheader(
                        ir,
                        &dom,
                        module,
                        effects,
                        expand_loops,
                        budget,
                    )?
                {
                    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                }
            }
            if expand_loops && narrow_equality_filtered_loops(ir, &dom) {
                op_flags |= OP_FLAG_SELECT;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            post_rot_changed = expand_loops
                && allow_bce
                && (op_flags & OP_FLAG_SELECT) != 0
                && peel_boundary_clamped_loops(ir, module);
            if post_rot_changed {
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if allow_bce
                && (op_flags & (OP_FLAG_BYTE_LOAD | OP_FLAG_BYTE_STORE))
                    == (OP_FLAG_BYTE_LOAD | OP_FLAG_BYTE_STORE)
                && expand_loops
                && vectorize_byte_blur3_loops(ir, module)
            {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if allow_bce
                && (op_flags & OP_FLAG_BYTE_LOAD) != 0
                && expand_loops
                && vectorize_byte_sum_loops(ir, module)
            {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if allow_bce
                && (op_flags & OP_FLAG_F64_LOAD) != 0
                && expand_loops
                && vectorize_f64_axpy_loops(ir, module)
            {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if expand_loops && allow_bce && vectorize_general_counted_loops(ir, module) {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if expand_loops && allow_bce {
                if thread_empty_branch_trampolines(ir) {
                    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                }
                if vectorize_pure_outer_loops(ir, &dom)? {
                    post_rot_changed = true;
                    optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                    if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                        let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                    }
                }
            }
            if allow_bce
                && (op_flags & OP_FLAG_UNCHECKED_MEM) != 0
                && expand_loops
                && version_dynamic_counted_loops(
                    ir,
                    &dom,
                    module,
                    budget,
                    &mut non_wrap_scaled,
                    &versioned_slow_addrs,
                )?
            {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if expand_loops && allow_bce && unroll_counted_loops_4x(ir, &dom)? {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
                let _ = run_dom_gvn_and_bce_with_scratch(
                    ir, &dom, module, effects, allow_bce, budget, scratch,
                )?;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            }
            if (op_flags & OP_FLAG_DIV_REM) != 0 && lower_loop_magic_div_i32(ir, &dom) {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                if run_licm_with_guarded_preheader(ir, &dom, module, effects, expand_loops, budget)?
                {
                    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                }
                let _ = run_dom_gvn_and_bce_with_scratch(
                    ir, &dom, module, effects, allow_bce, budget, scratch,
                )?;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
        }
        if pack_slp {
            let packed = ((op_flags & OP_FLAG_F64_LOAD) != 0 && slp_vectorize_f64x2(ir, &dom))
                | slp_vectorize_f32_packs(ir)
                | ((op_flags & OP_FLAG_V128_MEM) != 0 && narrow_checked_vector_loads(ir));
            if packed {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
                rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
                if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
                    let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
                }
            }
            if (packed || (op_flags & (OP_FLAG_V128_MEM | OP_FLAG_F64_LOAD)) != 0)
                && (slp_fuse_f64x4(ir) | slp_fuse_v128_wide(ir) | slp_fuse_byte_mask32(ir, module))
            {
                post_rot_changed = true;
                optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            }
        } else if (op_flags & OP_FLAG_V128_MEM) != 0 && slp_fuse_byte_mask32(ir, module) {
            post_rot_changed = true;
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
        }
        let scaled_folded =
            allow_bce && !module.memory64 && fold_scaled_mem_addrs(ir, &non_wrap_scaled);
        let mut late_folded = scaled_folded;
        if share_const_div_rem(ir, &dom) {
            late_folded = true;
        }
        if scaled_folded && forward_loop_carried_scaled_loads(ir, &dom, module) {
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            late_folded = true;
        }
        if fold_add_scaled(ir, scratch) {
            late_folded = true;
            if strength_reduce_loop_add_scaled(ir, &dom)? {
                late_folded = true;
            }
        }
        if late_folded {
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
        }
        let has_host_reads = !module.extra_memories.is_empty()
            && ir.blocks.iter().flat_map(|bb| &bb.insts).any(|ins| {
                matches!(ins.op, Op::LoadMem { mem, .. } if mem != 0
                    && module.extra_memories[mem as usize - 1].host_ro)
            });
        if has_host_reads && thread_short_circuit_joins(ir)? {
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
            let _ = prune_block_params_with_scratch(ir, &dom, budget, &mut prune_sc)?;
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
        }
        if thread_empty_branch_trampolines(ir) {
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
        }
        if expand_loops && scaled_folded && optimize_sift_down_loops(ir, &dom, module)? {
            optimize_ir_with_budget_and_scratch(ir, budget, &mut scratch.opt_ir)?;
            rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut cfg_sc)?;
        }
        let _ = schedule_loop_fp_chains(ir, &dom);
        let _ = split_live_ranges_for_regalloc(ir, &dom, budget)?;
        let _ = post_rot_changed;
        Ok(())
    })();

    scratch.dom = dom;
    scratch.cfg_scratch = cfg_sc;
    scratch.prune_scratch = prune_sc;
    if res.is_ok() && ir.uses_gc {
        ir.recompute_val_ref_kinds(module);
    }
    res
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
        has_get: bool,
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
                            has_get: false,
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
                            has_get: false,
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
                    if let Some(c) = cands.get_mut(&obj) {
                        c.has_get = true;
                        if bi != c.def_bb {
                            c.has_cross_block_use = true;
                        }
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
                Op::I64Eqz(_) => {}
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

    cands.retain(|_, c| c.has_get && !c.escaped && !(c.has_set && c.has_cross_block_use));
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
                _ => new_insts.push(inst),
            }
        }
        ir.blocks[bi].insts = new_insts;
    }
    changed
}

/// Scalar Replacement of Aggregates (SRA) for strictly non-escaping constant-indexed
/// `Op::ArrayNewFixed` allocations (`len <= 8`): replaces in-bounds constant `ArrayGet` /
/// `ArrayLen` / `ArraySet` / `ref.is_null` uses with SSA values and removes the heap allocation.
fn scalar_replace_non_escaping_arrays(ir: &mut IrFunc) -> bool {
    if !ir.uses_gc {
        return false;
    }
    const MAX_ARRAY_SRA_LEN: usize = 8;
    const MAX_SRA_CANDIDATES: usize = 256;

    struct ArrayCand {
        def_bb: usize,
        elems: ValRange,
        escaped: bool,
        has_read: bool,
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
                Op::ArrayNewFixed { elems, .. }
                    if (elems.len as usize) <= MAX_ARRAY_SRA_LEN
                        && cands.len() < MAX_SRA_CANDIDATES =>
                {
                    cands.insert(
                        r,
                        ArrayCand {
                            def_bb: bi,
                            elems,
                            escaped: false,
                            has_read: false,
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
                    if let Some(c) = cands.get_mut(&arr) {
                        c.has_read = true;
                        if bi != c.def_bb {
                            c.has_cross_block_use = true;
                        }
                    }
                }
                Op::ArrayGet { arr, idx, .. } => {
                    if let Some(c) = cands.get_mut(&arr) {
                        let valid_idx = const_i32
                            .get(&idx)
                            .is_some_and(|&k| k >= 0 && (k as usize) < c.elems.len as usize);
                        if !valid_idx {
                            c.escaped = true;
                        } else {
                            c.has_read = true;
                            if bi != c.def_bb {
                                c.has_cross_block_use = true;
                            }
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
                Op::I64Eqz(_) => {}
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

    cands.retain(|_, c| c.has_read && !c.escaped && !(c.has_set && c.has_cross_block_use));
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
/// up to two rounds (with copy propagation between steps) so nested non-escaping struct/array
/// pairs collapse completely to SSA values.
fn scalar_replace_non_escaping_gc(
    ir: &mut IrFunc,
    module: &X64Module,
    budget: Option<&CompileBudget>,
    opt_ir_sc: &mut OptIrScratch,
) -> Res<bool> {
    if !ir.uses_gc {
        return Ok(false);
    }
    let mut any = false;
    for _ in 0..2 {
        let a = scalar_replace_non_escaping_arrays(ir);
        if a {
            any = true;
            propagate_trivial_copies(ir);
            optimize_ir_with_budget_and_scratch(ir, budget, opt_ir_sc)?;
        }
        let s = scalar_replace_non_escaping_structs(ir, module);
        if s {
            any = true;
            propagate_trivial_copies(ir);
            optimize_ir_with_budget_and_scratch(ir, budget, opt_ir_sc)?;
        }
        if !(a || s) {
            break;
        }
    }
    Ok(any)
}

/// Late scaled-addition folding: rewrites `base + (idx << {1,2,3})`, `base + (idx * {2,4,8})`,
/// `(x << 1) + disp`, and `AddScaled(..., 0) + disp` (for both `i32` and `i64`) into `Op::AddScaled`,
/// collapsing `wrap + shl + add + disp` indexing sequences into a single 1-cycle `lea` on x64
/// (and shifted add on AArch64). Only folds when every use of the shifted/intermediate value is
/// foldable, guaranteeing strictly fewer instructions and zero live-range inflation.
fn fold_add_scaled(ir: &mut IrFunc, scratch: &mut Stage2Scratch) -> bool {
    let mut has_add = false;
    let mut has_scale = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::I32Bin(IntBinOp::Add, ..)
                | Op::I64Bin(IntBinOp::Add, ..)
                | Op::I32BinImm(IntBinOp::Add | IntBinOp::Sub, ..)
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
