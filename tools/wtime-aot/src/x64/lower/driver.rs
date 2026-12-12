//! Function lowering, from prologue and block emission through cold stubs.

use super::gc::{
    ColdGcAllocKind, GcAllocBatchAction, MIN_NON_LOOP_FIXED_SITES, SharedGcKey,
    compute_gc_alloc_batches, compute_gc_nonnull_info, non_loop_alloc_blocks, non_loop_blocks,
    store_gc_key,
};
use super::mem::bounds_check_covered_by_subsequent_mem_op;
use super::moves::{MoveLoc, emit_fp_load, emit_parallel_moves};
use super::simd::paired_root_inputs;
use super::wide_mask::{WideMaskPlan, bottom_guard_order, reuse_wide_mask_registers};
use super::{Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2, SpillRegCache};
use crate::x64::asm::{Asm, Cond, Gp, Label, Mem, RelocTarget};
use crate::x64::dwarf::{FnDebugInfo, UnwindAction, x64_gp_dwarf_reg};
use crate::x64::ir::{CmpBranchKind, CmpOp, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_FN_CODE_BYTES, MAX_FN_LOCAL_RODATA_BYTES, X64Module,
};
use crate::x64::regalloc::{AbiSlot, AllocResult, CALL_GP_ARGS, Loc, layout_args};
use crate::x64::{
    CtxLayout, HELPER_GC_COLLECT, OFF_RET_SPILL_PTR, OFF_SCRATCH_TMP, OFF_STACK_FLOOR,
    OFF_STORE_PTR, RodataConsts, STORE_OFF_RET_SPILL_PTR, TRAP_ALLOC_FAILED, TRAP_CALL_STACK,
    TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INT_OVERFLOW, TRAP_OOB, TRAP_TABLE_OOB,
    TRAP_UNALIGNED_ATOMIC, TRAP_UNREACHABLE, gc_rt,
};
use std::collections::HashMap;

/// Resolved CPU ISA feature flags enforced by both lowering and `wtime_aot_new`'s CPUID gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TargetIsa {
    /// Emit `lzcnt`/`tzcnt` when true; emit branchless portable `bsr`/`bsf` + `cmovz` when false.
    pub has_abm_bmi1: bool,
    /// Emit BMI2 `shlx`/`shrx`/`sarx`/`rorx` when true (eliminating `RCX` shift clobbers on `x64-v3`).
    pub has_bmi2: bool,
    /// Emit AVX2 256-bit VEX sequences (`vmovdqu ymm`, `vpbroadcastb ymm`, `vpsadbw ymm`) + `vzeroupper`
    /// when true, gated by CPUID leaf 1 OSXSAVE/AVX, leaf 7 AVX2, and `xgetbv(0) & 6 == 6`.
    pub has_avx2: bool,
    /// Emit AVX-512F/DQ/BW/VL 512-bit ZMM + 128-bit EVEX (`vpternlogd`) sequences + `vzeroupper`
    /// when true, gated by CPUID leaf 7 AVX512{F,DQ,BW,VL} and `xgetbv(0) & 0xe6 == 0xe6`.
    pub has_avx512: bool,
}

/// Lowers `ir` + `alloc` into position-independent x86-64 machine code (`Asm`).
#[allow(dead_code)]
pub fn lower_ir_to_x64(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
) -> Result<Asm, String> {
    lower_ir_to_x64_with_budget(ir, alloc, module, layout, ro, isa, None, None)
}

/// Lowers `ir` + `alloc` into position-independent x86-64 machine code (`Asm`) while enforcing
/// per-function caps, aggregate cross-worker code/rodata budgets, and cooperative deadlines.
#[allow(clippy::too_many_arguments)]
pub fn lower_ir_to_x64_with_budget(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
    fn_can_trap: Option<&[bool]>,
    budget: Option<&CompileBudget>,
) -> Result<Asm, String> {
    lower_ir_to_x64_with_outline(
        ir,
        alloc,
        module,
        layout,
        ro,
        isa,
        fn_can_trap,
        budget,
        None,
        None,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::x64) fn lower_ir_to_x64_with_outline(
    ir: &IrFunc,
    alloc: &AllocResult,
    module: &X64Module,
    layout: &CtxLayout,
    ro: &RodataConsts,
    isa: TargetIsa,
    fn_can_trap: Option<&[bool]>,
    budget: Option<&CompileBudget>,
    outline: Option<(&crate::x64::outline::FunctionPlan, u32)>,
    placement: Option<&crate::x64::NativeStartupFunction>,
    capture_blocks: bool,
    optimize_for_size: bool,
) -> Result<Asm, String> {
    let max_blocks_per_fn = budget.map_or(MAX_BLOCKS_PER_FN, |b| b.fn_limits().max_blocks_per_fn);
    if ir.blocks.len() > max_blocks_per_fn {
        return Err(format!(
            "x64: function {} block count ({}) exceeds cap {max_blocks_per_fn}",
            ir.func_index,
            ir.blocks.len()
        ));
    }
    if let Some(b) = budget {
        b.check_deadline()?;
    }
    let init_cap = ir
        .blocks
        .len()
        .saturating_mul(64)
        .saturating_add(128)
        .min(MAX_FN_CODE_BYTES);
    let mut asm = Asm::with_capacity(init_cap);
    layout.emit_tier_entry(&mut asm, ir.func_index - module.imports.len());
    asm.suppress_loop_alignment = optimize_for_size;
    asm.use_vex = isa.has_avx2;
    asm.guard_legacy_sse_vzeroupper = isa.has_avx2
        && ir.blocks.iter().any(|bb| {
            bb.insts
                .windows(2)
                .any(|pair| paired_root_inputs(pair[0], pair[1]).is_some())
                || bb.insts.iter().any(|ins| {
                    matches!(
                        ins.op,
                        Op::SlpWideChain { .. }
                            | Op::SimdOuterLoop { .. }
                            | Op::F64x4BinMem { .. }
                            | Op::Avx2ByteMask32 { .. }
                    )
                })
        });
    let bb_labels: Vec<Label> = (0..ir.blocks.len()).map(|_| asm.new_label()).collect();

    let mut used_callee_gp = alloc.used_callee_gp.clone();
    let mut frame_size = alloc.frame_size;
    let mut hoisted_callee_int_reg: Option<Gp> = None;
    let mut loop_constants = None;
    let has_polled_loop_hdr = layout.is_store
        && ir.blocks.iter().enumerate().any(|(bi, bb)| {
            bb.is_loop_header && !is_small_bounded_leaf_loop(ir, bi as u32, &mut loop_constants)
        });
    let has_clobbering_call_or_helper = has_polled_loop_hdr && fn_has_clobbering_call_or_helper(ir);
    if has_polled_loop_hdr && ir.needs_stack_check {
        // Prefer the zero-push caller-saved fast path (`R9`/`R8`) when the function has no
        // clobbering calls/helpers/safepoints and a free `R9`/`R8` is available (not used by
        // `alloc.locs` or incoming ABI arguments). Otherwise hoist `[R15 + OFF_STORE_INTERRUPT_WORD]`
        // into an unused callee-saved GP (kept strictly clear in every safepoint's `live_callee_mask`).
        let caller_fast_path_available = alloc.safepoints.is_empty()
            && !has_clobbering_call_or_helper
            && pick_hoisted_caller_interrupt_ptr_reg(ir, alloc, None).is_some_and(|cand| {
                let gp_params = ir
                    .params
                    .iter()
                    .filter(|&&pv| ir.val_tys[pv.0 as usize].is_gp())
                    .count();
                let abi_idx = CALL_GP_ARGS.iter().position(|&r| r == cand);
                abi_idx.is_none_or(|idx| idx >= gp_params)
            });
        if !caller_fast_path_available
            && let Some(cand) = pick_hoisted_callee_interrupt_ptr_reg(ir, module, layout, alloc)
        {
            let mut next_gp = used_callee_gp.clone();
            next_gp.push(cand);
            next_gp.sort_unstable_by_key(|&g| Lower::callee_gp_rank(g));
            let new_pushes_bytes = i32::try_from((1 + next_gp.len()) * 8)
                .map_err(|_| "x64: hoisted interrupt callee-save overflow")?;
            let next_frame_size = if alloc.frame_size == 0
                && alloc.safepoints.is_empty()
                && !has_clobbering_call_or_helper
                && !(layout.is_store && layout.consume_fuel)
            {
                0
            } else {
                let min_total = new_pushes_bytes
                    .checked_add(alloc.frame_size)
                    .ok_or("x64: hoisted interrupt frame overflow")?;
                let aligned_total = min_total
                    .checked_add(15)
                    .ok_or("x64: hoisted interrupt frame overflow")?
                    & !15;
                aligned_total - new_pushes_bytes
            };
            if next_frame_size <= crate::x64::module::MAX_FRAME_BYTES {
                debug_assert!(
                    alloc
                        .safepoints
                        .iter()
                        .all(|sp| { !sp.gc_regs.contains(&cand) && !sp.ext_regs.contains(&cand) })
                );
                used_callee_gp = next_gp;
                frame_size = next_frame_size;
                hoisted_callee_int_reg = Some(cand);
            }
        }
    }

    let mut l = Lower {
        ir,
        alloc,
        used_callee_gp,
        frame_size,
        module,
        layout,
        ro,
        isa,
        fn_can_trap,
        asm,
        bb_labels,
        trap_oob: None,
        trap_table_oob: None,
        trap_ci: None,
        trap_div0: None,
        trap_int_ovf: None,
        trap_unreach: None,
        trap_alloc: None,
        trap_unaligned: None,
        extra_traps: Vec::new(),
        aliased_trap: vec![false; ir.blocks.len()],
        trap_interrupt: None,
        trap_out_of_fuel: None,
        trap_prop: None,
        restore_ctx: None,
        epilogue_ok: None,
        epilogue_trap: None,
        cur_bb: 0,
        use_wide_mask_regs: false,
        seed_wide_regs: 0,
        cur_inst: 0,
        edge_tramps: Vec::new(),
        edge_tramp_cache: HashMap::new(),
        wide_slow_tramps: Vec::new(),
        gc_alloc_stubs: Vec::new(),
        fuel_yield_stubs: Vec::new(),
        bump_helpers: HashMap::new(),
        outline_fixed_alloc: false,
        outline_store_alloc: false,
        cur_gc_alloc_action: GcAllocBatchAction::Normal,
        global_nonnull: Vec::new(),
        known_nonnull: if ir.uses_gc {
            vec![false; ir.val_tys.len()]
        } else {
            Vec::new()
        },
        nonnull_trail: Vec::new(),
        known_young: if ir.uses_gc && layout.is_store {
            vec![false; ir.val_tys.len()]
        } else {
            Vec::new()
        },
        young_trail: Vec::new(),
        val_is_i31: if ir.uses_gc && layout.is_store {
            let mut flags = vec![false; ir.val_tys.len()];
            for bb in &ir.blocks {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        match inst.op {
                            Op::RefI31(_) | Op::GcConstI31(_) | Op::ExternConstI31(_) => {
                                flags[r.0 as usize] = true
                            }
                            Op::Copy(src) if flags[src.0 as usize] => flags[r.0 as usize] = true,
                            _ => {}
                        }
                    }
                }
            }
            flags
        } else {
            Vec::new()
        },
        sgp2_val: None,
        fp_nz_consts: None,
        val_upper32_zero: None,
        live_flags: None,
        spill_cache: SpillRegCache::default(),
        entry_call_args: None,
    };

    let bb_nonnull_in = if ir.uses_gc {
        let (gnn, bnn) = compute_gc_nonnull_info(ir, module, alloc);
        l.global_nonnull = gnn;
        bnn
    } else {
        Vec::new()
    };

    // ---- Wrap-Proof Prospective Stack Check BEFORE Any Push or Frame Allocation ----
    // Computes `r11 = ctx->stack_floor + total_push_and_frame` (cannot wrap: user-space addr < 2^47,
    // total <= MAX_FRAME_BYTES + ELIDE_MAX_SUBTREE_STACK_BYTES + 48), then `cmp rsp, r11; jb early_stack_trap`.
    let early_stack_trap = if ir.needs_stack_check {
        let lbl = l.asm.new_label();
        let push_bytes =
            i32::try_from(l.used_callee_gp.len() * 8).map_err(|_| "callee save overflow")?;
        let max_cold_gc_spill: i32 = if ir.uses_gc {
            let base = alloc
                .safepoints
                .iter()
                .map(|sp| (((sp.gc_regs.len() + sp.ext_regs.len()) * 8) + 15) & !15)
                .max()
                .unwrap_or(0) as i32;
            // Account for optional shared cold GC helper return address + 16B stack alignment pad.
            if layout.is_store { base + 16 } else { base }
        } else {
            0
        };
        let total_push_and_frame = l
            .frame_size
            .checked_add(push_bytes)
            .and_then(|v| v.checked_add(max_cold_gc_spill))
            .and_then(|v| v.checked_add(ir.elided_callee_stack_bytes))
            .ok_or("x64: stack check frame size overflow")?;
        l.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STACK_FLOOR));
        if total_push_and_frame > 0 {
            l.asm.add_ri(true, SCRATCH_GP1, total_push_and_frame);
        }
        l.asm.cmp_rr(true, Gp::Rsp, SCRATCH_GP1);
        l.asm.jcc(Cond::B, lbl);
        Some(lbl)
    } else {
        None
    };

    // ---- Prologue ----
    let mut dbg_actions: Vec<UnwindAction> = Vec::new();
    let mut cfa_off: u32 = 8;
    for &g in &l.used_callee_gp {
        l.asm.push(g);
        if layout.debug_info {
            cfa_off += 8;
            let off = l.asm.pos();
            dbg_actions.push(UnwindAction::DefCfaOffset {
                code_off: off,
                cfa_offset: cfa_off,
            });
            dbg_actions.push(UnwindAction::SaveReg {
                code_off: off,
                dwarf_reg: x64_gp_dwarf_reg(g),
                neg_offset: cfa_off,
            });
        }
    }
    if l.frame_size > 0 {
        l.asm.sub_ri(true, Gp::Rsp, l.frame_size);
        if layout.debug_info {
            cfa_off += l.frame_size as u32;
            dbg_actions.push(UnwindAction::DefCfaOffset {
                code_off: l.asm.pos(),
                cfa_offset: cfa_off,
            });
        }
    }
    // The guest cannot mutate this memory and bind/unbind reject active calls.
    if let Some(mem) = alloc.cached_host_ro {
        let off = layout.mem_desc_off(mem);
        l.asm.mov_rm(
            true,
            crate::x64::regalloc::HOST_RO_BASE,
            Mem::base_disp(Gp::R15, off),
        );
        l.asm.mov_rm(
            true,
            crate::x64::regalloc::HOST_RO_LEN,
            Mem::base_disp(Gp::R15, off + 8),
        );
    }
    if layout.store_context_restore == crate::x64::StoreContextRestore::Shared
        && let Some(slot) = alloc.store_saved_r15_off
    {
        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot), Gp::R15);
    }
    for (i, &x) in alloc.used_callee_xmm.iter().enumerate() {
        let slot = alloc.saved_xmm_base + (i as i32) * 16;
        l.asm.movdqu_mx(Mem::base_disp(Gp::Rsp, slot), x);
        if layout.debug_info
            && x.id() < 16
            && slot >= 0
            && let Some(neg_off) = cfa_off.checked_sub(slot as u32)
            && neg_off > 0
            && neg_off.is_multiple_of(8)
        {
            dbg_actions.push(UnwindAction::SaveReg {
                code_off: l.asm.pos(),
                dwarf_reg: 17 + x.id(),
                neg_offset: neg_off,
            });
        }
    }
    if let Some(ptr_slot) = alloc.saved_ret_ptr_off {
        if layout.is_store {
            l.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP1, STORE_OFF_RET_SPILL_PTR),
            );
        } else {
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_RET_SPILL_PTR),
            );
        }
        l.asm
            .mov_mr(true, Mem::base_disp(Gp::Rsp, ptr_slot), SCRATCH_GP1);
    }
    // Standalone/Cdylib targets maintain a private guest stack scrubbed on teardown via
    // `OFF_GUEST_STACK_LOW_WATER`; `StoreCdylib` executes directly on the host thread stack
    // (while still applying full Spectre v1 bounds-index clamping and speculation barriers).
    if layout.spectre_mitigations && !layout.is_store {
        l.asm.mov_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, crate::x64::OFF_GUEST_STACK_LOW_WATER),
        );
        l.asm.cmp_rr(true, Gp::Rsp, SCRATCH_GP1);
        l.asm.cmovcc(Cond::B, true, SCRATCH_GP1, Gp::Rsp);
        l.asm.mov_mr(
            true,
            Mem::base_disp(Gp::R15, crate::x64::OFF_GUEST_STACK_LOW_WATER),
            SCRATCH_GP1,
        );
    }

    // Move incoming Wasm parameters using the unified typed ABI layout shared with `regalloc`.
    if !ir.params.is_empty() {
        let incoming_stack_base = l
            .frame_size
            .checked_add((l.used_callee_gp.len() as i32 + 1) * 8)
            .ok_or("x64: incoming stack base overflow")?;
        let param_tys: Vec<Ty> = ir
            .params
            .iter()
            .map(|&pv| ir.val_tys[pv.0 as usize])
            .collect();
        let arg_layout = layout_args(&param_tys)?;
        let mut overflow = Vec::new();
        let mut moves = Vec::with_capacity(ir.params.len());
        for ((&pv, &ty), slot) in ir.params.iter().zip(&param_tys).zip(arg_layout.slots) {
            let src = match slot {
                AbiSlot::Gp(r) => MoveLoc::Gp(r),
                AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                AbiSlot::Stack(off) if l.layout.is_store => {
                    overflow.push((pv, ty, off));
                    continue;
                }
                AbiSlot::Stack(off) => {
                    let s = incoming_stack_base
                        .checked_add(off)
                        .ok_or("x64: incoming stack arg overflow")?;
                    MoveLoc::Stack(s)
                }
            };
            moves.push((MoveLoc::from(alloc.locs[pv.0 as usize]), src, ty));
        }
        emit_parallel_moves(&mut l.asm, &moves);
        if !overflow.is_empty() {
            l.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            l.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
            );
            for (pv, ty, off) in overflow {
                let src = Mem::base_disp(SCRATCH_GP2, off);
                if ty.is_gp() {
                    l.asm.mov_rm(ty == Ty::I64, SCRATCH_GP1, src);
                    l.gp_commit(pv, SCRATCH_GP1);
                } else {
                    emit_fp_load(&mut l.asm, SCRATCH_FP1, src, ty);
                    l.fp_commit(pv, SCRATCH_FP1);
                }
            }
        } else {
            // The parallel moves use dedicated scratch registers. An incoming
            // register survives unless another prologue move writes it.
            let overwritten = moves.iter().fold(0u16, |mask, &(dst, src, _)| match dst {
                MoveLoc::Gp(reg) if dst != src => mask | (1 << reg.id()),
                _ => mask,
            });
            let mut retained = [None; CALL_GP_ARGS.len()];
            for (&param, &(dst, src, _)) in ir.params.iter().zip(&moves) {
                if let (MoveLoc::Stack(_), MoveLoc::Gp(reg)) = (dst, src)
                    && (overwritten & (1 << reg.id())) == 0
                    && let Some(index) = CALL_GP_ARGS.iter().position(|&arg_reg| arg_reg == reg)
                {
                    retained[index] = Some(param);
                }
            }
            if retained.iter().any(Option::is_some) {
                // On a backedge to bb0, only the allocated homes are valid.
                let mut has_entry_edge = false;
                for block in &ir.blocks {
                    block.term.for_each_succ(&ir.br_tables, |successor| {
                        has_entry_edge |= successor.0 == 0;
                    });
                }
                if !has_entry_edge {
                    l.entry_call_args = Some((l.asm.code.len(), retained));
                }
            }
        }
    }

    let mut charged_code = 0usize;
    let mut charged_rodata = 0usize;
    let check_limits = |asm: &Asm,
                        charged_code: &mut usize,
                        charged_rodata: &mut usize|
     -> Result<(), String> {
        if asm.code.len() > MAX_FN_CODE_BYTES {
            return Err(format!(
                "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                ir.func_index,
                asm.code.len()
            ));
        }
        if asm.local_rodata.len() > MAX_FN_LOCAL_RODATA_BYTES {
            return Err(format!(
                "x64: function {} local_rodata ({} B) exceeds cap {MAX_FN_LOCAL_RODATA_BYTES} B",
                ir.func_index,
                asm.local_rodata.len()
            ));
        }
        if let Some(b) = budget {
            let dc = asm.code.len().saturating_sub(*charged_code);
            if dc > 0 {
                b.charge_code(dc)?;
                *charged_code = asm.code.len();
            }
            let dr = asm.local_rodata.len().saturating_sub(*charged_rodata);
            if dr > 0 {
                b.charge_rodata(dr)?;
                *charged_rodata = asm.local_rodata.len();
            }
        }
        Ok(())
    };

    // Count SSA uses once so adjacent single-use checked scalar loads can fold directly into
    // x86-64 memory-source ALU/FP/Cmp instructions (skipped under `--spectre-mitigations`).
    let mut use_cnt = if !layout.spectre_mitigations {
        let mut counts = vec![0u32; ir.val_tys.len()];
        for &bid in &alloc.block_order {
            let bb = &ir.blocks[bid as usize];
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    counts[v.0 as usize] = counts[v.0 as usize].saturating_add(1);
                });
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                counts[v.0 as usize] = counts[v.0 as usize].saturating_add(1);
            });
        }
        counts
    } else {
        Vec::new()
    };

    let hoisted_int_reg = hoisted_callee_int_reg.or_else(|| {
        if has_polled_loop_hdr && alloc.safepoints.is_empty() && !has_clobbering_call_or_helper {
            pick_hoisted_caller_interrupt_ptr_reg(
                ir,
                alloc,
                l.entry_call_args.as_ref().map(|(_, r)| r),
            )
        } else {
            None
        }
    });
    if let Some(reg) = hoisted_int_reg {
        l.asm.mov_rm(
            true,
            reg,
            Mem::base_disp(Gp::R15, crate::x64::OFF_STORE_INTERRUPT_WORD),
        );
        if let Some((ref mut code_len, _)) = l.entry_call_args {
            *code_len = l.asm.code.len();
        }
    }
    if layout.consume_fuel && !ir.blocks[0].is_loop_header {
        let entry_cost = (ir.blocks[0].insts.len() as u32).clamp(1, i32::MAX as u32);
        l.emit_fuel_check(0, entry_cost);
        if ir.uses_gc {
            l.entry_call_args = None;
        } else if let Some((ref mut code_len, _)) = l.entry_call_args {
            *code_len = l.asm.code.len();
        }
    }

    if let Some((plan, _)) = outline {
        // A leaf CALL pushes precisely eight bytes. Reuse headroom already
        // included in the original prospective check. Stubs and teardown
        // never establish a frame boundary for outlining.
        let checked_headroom = ir.elided_callee_stack_bytes >= 8
            || (ir.uses_gc
                && alloc
                    .safepoints
                    .iter()
                    .any(|sp| !sp.gc_regs.is_empty() || !sp.ext_regs.is_empty()));
        if !layout.is_store
            || !ir.needs_stack_check
            || !checked_headroom
            || l.asm.guard_legacy_sse_vzeroupper
        {
            return Err(format!(
                "native outline definition {} lacks a checked stable frame",
                plan.ordinal
            ));
        }
        l.asm.begin_outlining(plan);
    }
    let wide_masks = if isa.has_avx2
        && !layout.is_store
        && !layout.consume_fuel
        && !layout.spectre_mitigations
        && !optimize_for_size
        && !ir.uses_gc
    {
        reuse_wide_mask_registers(ir, alloc, budget)?
    } else {
        WideMaskPlan::default()
    };
    let prologue_end_off = l.asm.pos();
    // ---- Basic Blocks ----
    let packed_blocks = placement.map(|f| f.order(&alloc.block_order)).transpose()?;
    l.asm.layout_profiled = placement.is_some();
    let split = packed_blocks
        .as_ref()
        .and_then(|(order, hot)| (*hot < order.len()).then_some(*hot));
    let bottom_guards = if placement.is_none() {
        bottom_guard_order(ir, &alloc.block_order, &wide_masks.ready)
    } else {
        None
    };
    let emission_order = packed_blocks
        .as_ref()
        .map(|(order, _)| order.as_slice())
        .or_else(|| bottom_guards.as_ref().map(|(order, _)| order.as_slice()))
        .unwrap_or(&alloc.block_order);
    let hot_helpers = split.is_some();
    // A terminal block has no live-out values. Pure computations and edge
    // copies into its params can disappear along with the block. Loop headers
    // retain their poll and entry retains the prologue fallthrough.
    for &bid in emission_order {
        let bb = &ir.blocks[bid as usize];
        if bid == 0 || bb.is_loop_header || !matches!(bb.term, Term::Unreachable) {
            continue;
        }
        let (prefix, code) = if let Some((last, prefix)) = bb.insts.split_last()
            && let Op::Trap(code) = last.op
        {
            (prefix, code)
        } else {
            (bb.insts.as_slice(), TRAP_UNREACHABLE)
        };
        if prefix.iter().all(|i| !i.op.has_side_effect()) {
            l.bb_labels[bid as usize] = l.trap_label(code);
            l.aliased_trap[bid as usize] = true;
        }
    }
    let mut end_for_block = Vec::new();
    if capture_blocks {
        end_for_block.resize(ir.blocks.len(), None);
        for &bid in &alloc.block_order {
            let end = l.asm.new_label();
            end_for_block[bid as usize] = Some(end);
            let start = if l.aliased_trap[bid as usize] {
                end
            } else {
                l.bb_labels[bid as usize]
            };
            l.asm.block_labels.push((start, end));
        }
    }
    let cold =
        layout.is_store && ir.uses_gc && module.is_squid_cold(ir.func_index - module.imports.len());
    let mut batches = Vec::new();
    let outline_blocks = if layout.is_store
        && ir.uses_gc
        && !cold
        && !optimize_for_size
        && alloc.safepoints.len() >= MIN_NON_LOOP_FIXED_SITES
    {
        batches.resize_with(ir.blocks.len(), Vec::new);
        for (i, &bid) in emission_order.iter().enumerate() {
            if let Some(b) = budget
                && i.is_multiple_of(64)
            {
                b.check_deadline()?;
            }
            batches[bid as usize] =
                compute_gc_alloc_batches(&ir.blocks[bid as usize], bid, ir, module, alloc);
        }
        non_loop_alloc_blocks(ir, module, alloc, &batches)
    } else {
        Vec::new()
    };
    let size_outline_blocks = if optimize_for_size && layout.is_store && ir.uses_gc && !cold {
        non_loop_blocks(ir)
    } else {
        Vec::new()
    };
    for (oi, &bid) in emission_order.iter().enumerate() {
        if split == Some(oi) {
            let ep = *l.epilogue_ok.get_or_insert_with(|| l.asm.new_label());
            l.asm.bind(ep);
            l.emit_epilogue_body();
            if layout.store_context_restore == crate::x64::StoreContextRestore::Shared
                && alloc.store_saved_r15_off.is_some()
            {
                l.restore_ctx.get_or_insert_with(|| l.asm.new_label());
                l.emit_store_restore_ctx_stub();
            }
            l.asm.mark_fragment_split();
        }
        if let Some(b) = budget
            && (oi & 63) == 0
        {
            b.check_deadline()?;
        }
        if l.aliased_trap[bid as usize] {
            if let Some(Some(end)) = end_for_block.get(bid as usize) {
                l.asm.bind(*end);
            }
            continue;
        }
        let bb = &ir.blocks[bid as usize];
        let moved_guard = bottom_guards
            .as_ref()
            .and_then(|(_, guards)| guards.get(&bid));
        let is_entry = bottom_guards.as_ref().is_some_and(|(_, guards)| {
            guards
                .values()
                .any(|term| matches!(term, Term::CmpBranch { then_bb, .. } if then_bb.0 == bid))
        });
        if oi > 0 && ((bb.is_loop_header && moved_guard.is_none()) || is_entry) {
            l.asm.mark_align16(l.bb_labels[bid as usize]);
        }
        l.asm.bind(l.bb_labels[bid as usize]);
        if layout.is_store
            && bb.is_loop_header
            && !is_small_bounded_leaf_loop(ir, bid, &mut loop_constants)
        {
            let trap_int = l.trap_interrupt_lbl();
            if let Some(reg) = hoisted_int_reg {
                l.asm.cmp_mi8(false, Mem::base(reg), 0);
            } else {
                l.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, crate::x64::OFF_STORE_INTERRUPT_WORD),
                );
                l.asm.cmp_mi8(false, Mem::base(SCRATCH_GP1), 0);
            }
            l.asm.jcc(Cond::Ne, trap_int);
        }
        if layout.consume_fuel && bb.is_loop_header {
            let loop_cost = (bb.insts.len() as u32).clamp(1, i32::MAX as u32);
            l.emit_fuel_check(bid, loop_cost);
        }
        let gc_alloc_batch = if let Some(batch) = batches.get_mut(bid as usize) {
            std::mem::take(batch)
        } else if ir.uses_gc {
            compute_gc_alloc_batches(bb, bid, ir, module, alloc)
        } else {
            Vec::new()
        };
        l.outline_fixed_alloc = cold || outline_blocks.get(bid as usize) == Some(&true);
        l.outline_store_alloc =
            optimize_for_size && (cold || size_outline_blocks.get(bid as usize) == Some(&true));
        l.cur_bb = bid;
        l.use_wide_mask_regs = wide_masks.ready.get(bid as usize).copied().unwrap_or(false);
        l.seed_wide_regs = wide_masks.seed.get(bid as usize).copied().unwrap_or(0);
        l.live_flags = None;
        l.spill_cache.clear();
        l.sgp2_val = None;
        l.clear_known_nonnull();
        l.clear_known_young();
        if let Some(in_nn) = bb_nonnull_in.get(bid as usize) {
            for &vid in in_nn {
                l.mark_known_nonnull(Val(vid));
            }
        }
        let fragment_end = split
            .filter(|&cut| oi < cut)
            .unwrap_or(emission_order.len());
        let next_bb = emission_order[oi + 1..fragment_end]
            .iter()
            .copied()
            .find(|&next| !l.aliased_trap[next as usize]);
        let epilogue_follows = next_bb.is_none() && (!hot_helpers || split == Some(fragment_end));
        let mut term_fused = false;
        let mut ii = 0usize;
        while ii < bb.insts.len() {
            if outline.is_some() {
                l.asm.outline_frame_boundary();
            }
            let inst = bb.insts[ii];
            if ii + 1 < bb.insts.len() {
                l.spill_cache.populate_scratch = [false, false];
                if l.try_fuse_mul_wide(inst, bb.insts[ii + 1])
                    || l.try_fuse_add_carry(inst, bb.insts[ii + 1])
                    || l.try_fuse_sqrt_pair(inst, bb.insts[ii + 1])
                {
                    ii += 2;
                    if (ii & 255) == 0 {
                        if let Some(b) = budget {
                            b.check_deadline()?;
                        }
                        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                    } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                        return Err(format!(
                            "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                            ir.func_index,
                            l.asm.code.len()
                        ));
                    }
                    continue;
                }
            }
            if !use_cnt.is_empty()
                && ii + 1 == bb.insts.len()
                && let Some(ev) = inst.res
                && use_cnt[ev.0 as usize] == 1
                && let Term::BranchIf {
                    cond,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } = bb.term
                && cond == ev
            {
                let fused = match inst.op {
                    Op::I32Eqz(a) => Some((CmpBranchKind::I32Imm(CmpOp::Eq, 0), a, a)),
                    Op::I64Eqz(a) => Some((CmpBranchKind::I64Imm(CmpOp::Eq, 0), a, a)),
                    Op::RefEq(a, b) => Some((CmpBranchKind::I64(CmpOp::Eq), a, b)),
                    _ => None,
                };
                if let Some((kind, a, b)) = fused {
                    l.cur_inst = u32::MAX;
                    l.emit_term(
                        Term::CmpBranch {
                            kind,
                            a,
                            b,
                            then_bb,
                            then_args,
                            else_bb,
                            else_args,
                        },
                        next_bb,
                        epilogue_follows,
                        budget,
                        &mut charged_rodata,
                    )?;
                    term_fused = true;
                    break;
                }
            }
            if !use_cnt.is_empty()
                && let Some(lv) = inst.res
                && use_cnt[lv.0 as usize] == 1
                && let Some((lty, ag, mem)) = l.foldable_mem_load(inst.op)
            {
                if ii + 1 < bb.insts.len() {
                    let next_inst = bb.insts[ii + 1];
                    l.spill_cache.committed_scratch = None;
                    l.spill_cache.populate_scratch = [false, false];
                    if l.try_fuse_load_into_inst(lv, lty, ag, mem, next_inst.res, next_inst.op) {
                        if l.spill_cache.committed_scratch != Some(0) {
                            l.spill_cache.scratch[0] = None;
                        }
                        l.spill_cache.scratch[1] = None;
                        ii += 2;
                        if (ii & 255) == 0 {
                            if let Some(b) = budget {
                                b.check_deadline()?;
                            }
                            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                        } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                            return Err(format!(
                                "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                                ir.func_index,
                                l.asm.code.len()
                            ));
                        }
                        continue;
                    }
                } else {
                    l.spill_cache.populate_scratch = [false, false];
                    let has_pgo_edges = l.pgo_cond_edges_for_cur_bb() != (None, None);
                    if !has_pgo_edges
                        && l.seed_wide_regs == 0
                        && l.try_fuse_load_into_term(lv, lty, mem, bb.term, next_bb)
                    {
                        term_fused = true;
                        break;
                    }
                }
            }
            let bc_guard_covered = match inst.op {
                Op::BoundsCheck {
                    addr,
                    end_off,
                    for_bulk: false,
                } if layout.use_guard_pages && !layout.memory64 => {
                    bounds_check_covered_by_subsequent_mem_op(&bb.insts, ii + 1, addr, end_off)
                }
                _ => false,
            };
            let (keep_sgp1, keep_sgp2) =
                l.op_preserves_scratch_gp(inst.res, inst.op, bc_guard_covered);
            if !keep_sgp1 {
                l.spill_cache.scratch[0] = None;
            }
            if !keep_sgp2 {
                l.spill_cache.scratch[1] = None;
            }
            l.spill_cache.populate_scratch = [keep_sgp1, keep_sgp2];
            l.spill_cache.committed_scratch = None;
            l.cur_inst = ii as u32;
            l.cur_gc_alloc_action = gc_alloc_batch
                .get(ii)
                .copied()
                .unwrap_or(GcAllocBatchAction::Normal);
            l.emit_inst(inst.res, inst.op, bc_guard_covered)?;
            l.cur_gc_alloc_action = GcAllocBatchAction::Normal;
            if !keep_sgp1 && l.spill_cache.committed_scratch != Some(0) {
                l.spill_cache.scratch[0] = None;
            }
            if !keep_sgp2 && l.spill_cache.committed_scratch != Some(1) {
                l.spill_cache.scratch[1] = None;
            }
            if (ii & 255) == 255 {
                if let Some(b) = budget {
                    b.check_deadline()?;
                }
                check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
            } else if l.asm.code.len() > MAX_FN_CODE_BYTES {
                return Err(format!(
                    "x64: function {} code ({} B) exceeds cap {MAX_FN_CODE_BYTES} B",
                    ir.func_index,
                    l.asm.code.len()
                ));
            }
            ii += 1;
        }
        if !term_fused && !bb.insts.last().is_some_and(|i| matches!(i.op, Op::Trap(_))) {
            let term_keeps_scratch = matches!(
                bb.term,
                Term::BranchIf { .. }
                    | Term::CmpBranch {
                        kind: CmpBranchKind::I32(_)
                            | CmpBranchKind::I32Imm(..)
                            | CmpBranchKind::I64(_)
                            | CmpBranchKind::I64Imm(..),
                        ..
                    }
            );
            if !term_keeps_scratch {
                l.spill_cache.scratch = [None, None];
            }
            l.spill_cache.populate_scratch = [false, false];
            l.cur_inst = u32::MAX;
            if outline.is_some() {
                l.asm.outline_frame_boundary();
            }
            let term = bottom_guards
                .as_ref()
                .and_then(|(_, guards)| guards.get(&bid))
                .copied()
                .unwrap_or(bb.term);
            l.emit_term(term, next_bb, epilogue_follows, budget, &mut charged_rodata)?;
        }
        if capture_blocks {
            l.asm
                .bind(end_for_block[bid as usize].expect("reachable block has end label"));
        }
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }
    let _ = &mut use_cnt;
    if outline.is_some() {
        l.asm.end_outline_frame();
    }

    // ---- Shared Normal Epilogue (placed immediately after basic blocks for zero-jump fallthrough) ----
    if !hot_helpers && let Some(ep) = l.epilogue_ok {
        l.asm.bind(ep);
        l.emit_epilogue_body();
    }

    // ---- Edge-copy trampolines ----
    let tramps = std::mem::take(&mut l.edge_tramps);
    for (ti, (lbl, target_bb, args, pgo_edge)) in tramps.into_iter().enumerate() {
        if let Some(b) = budget
            && (ti & 63) == 0
        {
            b.check_deadline()?;
        }
        l.asm.bind(lbl);
        if let Some(edge_id) = pgo_edge {
            l.emit_pgo_edge_inc(edge_id)?;
        }
        l.emit_edge_moves(target_bb, args);
        l.asm.jmp(l.bb_labels[target_bb as usize]);
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    // ---- Cold out-of-line 128-bit overlap fallbacks for `Op::SlpWideChain` ----
    let wide_tramps = std::mem::take(&mut l.wide_slow_tramps);
    for (ti, (slow_lbl, resume_lbl, desc_idx, args)) in wide_tramps.into_iter().enumerate() {
        if let Some(b) = budget
            && (ti & 15) == 0
        {
            b.check_deadline()?;
        }
        l.asm.bind(slow_lbl);
        l.emit_slp_wide_overlap_fallback(desc_idx, args);
        l.asm.jmp(resume_lbl);
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    if !hot_helpers && l.restore_ctx.is_some() {
        l.emit_store_restore_ctx_stub();
        check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    }

    // ---- Cold out-of-line `HELPER_GC_COLLECT` slow-path stubs ----
    let gc_stubs = std::mem::take(&mut l.gc_alloc_stubs);
    if !gc_stubs.is_empty() || !l.bump_helpers.is_empty() {
        let gc_off = l
            .layout
            .gc
            .as_ref()
            .ok_or("x64: cold GC alloc stub without GcCtxLayout")?
            .gc_state_off;
        let trap_alloc = l.trap_alloc_lbl();
        let pushed_callee_mask = l.pushed_callee_mask();
        let caller_ret_off = l.frame_caller_ret_off();

        // Pre-count StoreCdylib stub keys so repeated root sets (>= 2 sites) share one cold helper
        // and one SafepointRecord instead of duplicating spill/reload/safepoint code per site.
        let mut store_key_counts: HashMap<SharedGcKey, usize> = HashMap::new();
        let mut store_stub_keys: Vec<Option<SharedGcKey>> = Vec::with_capacity(gc_stubs.len());
        if l.layout.is_store {
            for stub in &gc_stubs {
                let plan = l.alloc.safepoint_for(stub.bb, stub.inst).ok_or_else(|| {
                    format!(
                        "x64: missing SafepointPlan for cold GC stub fn {} bb{} inst {}",
                        l.ir.func_index, stub.bb, stub.inst
                    )
                })?;
                let key = store_gc_key(plan);
                *store_key_counts.entry(key.clone()).or_insert(0) += 1;
                store_stub_keys.push(Some(key));
            }
        }
        let mut shared_helpers: HashMap<SharedGcKey, Label> = HashMap::new();
        let mut shared_helper_list: Vec<(SharedGcKey, Label)> = Vec::new();
        if l.layout.is_store {
            for key in store_stub_keys.iter().flatten() {
                if store_key_counts.get(key).copied().unwrap_or(0) >= 2
                    && !shared_helpers.contains_key(key)
                {
                    let lbl = l.asm.new_label();
                    shared_helpers.insert(key.clone(), lbl);
                    shared_helper_list.push((key.clone(), lbl));
                }
            }
        }

        for (si, stub) in gc_stubs.into_iter().enumerate() {
            if let Some(b) = budget
                && (si & 63) == 0
            {
                b.check_deadline()?;
            }
            l.asm.bind(stub.slow_lbl);
            l.cur_bb = stub.bb;
            l.cur_inst = stub.inst;

            if l.layout.is_store {
                let key = store_stub_keys[si].as_ref().unwrap();
                if let Some(&helper_lbl) = shared_helpers.get(key) {
                    match stub.kind {
                        ColdGcAllocKind::FixedStore(sz_i32) => {
                            if sz_i32 >= 0 {
                                l.asm.mov_ri32(SCRATCH_GP2, sz_i32 as u32);
                            } else {
                                l.asm.mov_ri64(SCRATCH_GP2, sz_i32 as u64);
                            }
                            l.asm.call_label(helper_lbl);
                            l.asm.add_ri(true, SCRATCH_GP2, sz_i32);
                            l.asm.jmp(stub.ret_lbl);
                        }
                        ColdGcAllocKind::DynStore => {
                            // The shared fixed/dynamic helper returns the new
                            // nursery cursor in R10. Save the size only on a miss.
                            l.asm.sub_rm(
                                true,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                            );
                            l.asm.mov_mr(
                                true,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                                SCRATCH_GP2,
                            );
                            l.asm.call_label(helper_lbl);
                            l.asm.add_rm(
                                true,
                                SCRATCH_GP2,
                                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
                            );
                            l.asm.jmp(stub.ret_lbl);
                        }
                        ColdGcAllocKind::FixedStandalone(_) | ColdGcAllocKind::DynStandalone => {
                            unreachable!("standalone GC stub in StoreCdylib")
                        }
                    }
                    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                    continue;
                }

                // Unique StoreCdylib site: emit inline, keeping callee-saved GC regs in
                // `live_callee_mask` (zero temporary stack spills for Rbx..R14!).
                let n_regs = key.spill_gc_regs.len() + key.spill_ext_regs.len();
                let pad = if n_regs > 0 {
                    (((n_regs * 8) + 15) & !15) as i32
                } else {
                    0
                };
                let (stub_gc_slots, stub_ext_slots) = if pad > 0 {
                    l.asm.sub_ri(true, Gp::Rsp, pad);
                    let mut slot_i = 0i32;
                    let mut gslots =
                        Vec::with_capacity(key.spill_gc_regs.len() + key.gc_slots.len());
                    let mut eslots =
                        Vec::with_capacity(key.spill_ext_regs.len() + key.ext_slots.len());
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        gslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        eslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &off in &key.gc_slots {
                        gslots.push(off + pad);
                    }
                    for &off in &key.ext_slots {
                        eslots.push(off + pad);
                    }
                    (gslots, eslots)
                } else {
                    (key.gc_slots.clone(), key.ext_slots.clone())
                };
                match stub.kind {
                    ColdGcAllocKind::FixedStore(sz_i32) => {
                        if sz_i32 >= 0 {
                            l.asm.mov_ri32(SCRATCH_GP2, sz_i32 as u32);
                        } else {
                            l.asm.mov_ri64(SCRATCH_GP2, sz_i32 as u64);
                        }
                    }
                    ColdGcAllocKind::DynStore => {
                        l.asm.sub_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                        );
                    }
                    ColdGcAllocKind::FixedStandalone(_) | ColdGcAllocKind::DynStandalone => {
                        unreachable!("standalone GC stub in StoreCdylib")
                    }
                }
                l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
                l.asm.record_safepoint_with_callee_masks(
                    caller_ret_off + (pad as u32),
                    stub_gc_slots,
                    stub_ext_slots,
                    key.live_callee_mask,
                    pushed_callee_mask,
                );
                if pad > 0 {
                    let mut reload_i = 0i32;
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    l.asm.add_ri(true, Gp::Rsp, pad);
                }
                l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                l.asm.jcc(Cond::Ne, trap_alloc);
                l.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
                if let ColdGcAllocKind::FixedStore(size) = stub.kind {
                    l.asm.mov_rm(true, SCRATCH_GP2, cursor);
                    l.asm.add_ri(true, SCRATCH_GP2, size);
                } else {
                    // HELPER_GC_COLLECT preserves the requested size in R10.
                    l.asm.add_rm(true, SCRATCH_GP2, cursor);
                }
                l.asm.jmp(stub.ret_lbl);
                check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
                continue;
            }

            let plan = l.alloc.safepoint_for(stub.bb, stub.inst).ok_or_else(|| {
                format!(
                    "x64: missing SafepointPlan for cold GC stub fn {} bb{} inst {}",
                    l.ir.func_index, stub.bb, stub.inst
                )
            })?;
            let n_regs = plan.gc_regs.len() + plan.ext_regs.len();
            let pad = if n_regs > 0 {
                (((n_regs * 8) + 15) & !15) as i32
            } else {
                0
            };
            let (stub_gc_slots, stub_ext_slots) = if pad > 0 {
                l.asm.sub_ri(true, Gp::Rsp, pad);
                let mut slot_i = 0i32;
                let mut gslots = Vec::with_capacity(plan.gc_regs.len() + plan.gc_slots.len());
                let mut eslots = Vec::with_capacity(plan.ext_regs.len() + plan.ext_slots.len());
                for &g in &plan.gc_regs {
                    l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                    gslots.push(slot_i);
                    slot_i += 8;
                }
                for &g in &plan.ext_regs {
                    l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                    eslots.push(slot_i);
                    slot_i += 8;
                }
                for &off in &plan.gc_slots {
                    gslots.push(off + pad);
                }
                for &off in &plan.ext_slots {
                    eslots.push(off + pad);
                }
                (gslots, eslots)
            } else {
                (plan.gc_slots.clone(), plan.ext_slots.clone())
            };
            match stub.kind {
                ColdGcAllocKind::FixedStandalone(size_bytes) => {
                    l.asm.mov_ri32(SCRATCH_GP2, size_bytes);
                }
                ColdGcAllocKind::DynStandalone => {}
                ColdGcAllocKind::FixedStore(_) | ColdGcAllocKind::DynStore => {
                    unreachable!("StoreCdylib stub handled above")
                }
            }
            l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
            l.asm.record_safepoint_with_callee_masks(
                caller_ret_off + (pad as u32),
                stub_gc_slots,
                stub_ext_slots,
                0,
                pushed_callee_mask,
            );
            if pad > 0 {
                let mut reload_i = 0i32;
                for &g in &plan.gc_regs {
                    l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                    reload_i += 8;
                }
                for &g in &plan.ext_regs {
                    l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                    reload_i += 8;
                }
                l.asm.add_ri(true, Gp::Rsp, pad);
            }
            l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            l.asm.jcc(Cond::Ne, trap_alloc);
            match stub.kind {
                ColdGcAllocKind::FixedStandalone(size_bytes) => {
                    l.asm.mov_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                    );
                    if let Ok(sz_i32) = i32::try_from(size_bytes) {
                        l.asm
                            .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, sz_i32));
                    } else {
                        l.asm.mov_ri64(SCRATCH_GP1, u64::from(size_bytes));
                        l.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    }
                    l.asm.jmp(stub.ret_lbl);
                }
                ColdGcAllocKind::DynStandalone => {
                    l.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                    );
                    l.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    l.asm.jmp(stub.ret_lbl);
                }
                ColdGcAllocKind::FixedStore(_) | ColdGcAllocKind::DynStore => unreachable!(),
            }
            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
        }

        // Emit deduplicated per-function StoreCdylib cold GC helpers.
        // Entry: `R10 = req_bytes`, `[rsp]` = return address in the allocating function (`rsp % 16 == 8`).
        // The slow-only variant returns the refreshed cursor. The bump variant
        // commits the allocation and returns the old cursor in R10 and Xmm14.
        let mut bump_helpers: Vec<_> = l.bump_helpers.drain().collect();
        super::super::sort::sort_by_u32_key(&mut bump_helpers, |(_, label)| label.0);
        for ((key, helper_lbl), bump) in shared_helper_list
            .into_iter()
            .map(|h| (h, false))
            .chain(bump_helpers.into_iter().map(|h| (h, true)))
        {
            l.asm.bind(helper_lbl);
            let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
            let commit = (bump && !optimize_for_size).then(|| l.asm.new_label());
            let retry = if bump && optimize_for_size {
                let miss = l.asm.new_label();
                let retry = l.asm.new_label();
                l.asm.bind(retry);
                l.asm
                    .call_reloc(RelocTarget::Helper(crate::x64::HELPER_STORE_GC_TRY_BUMP));
                l.asm.jcc(Cond::B, miss);
                l.asm.ret();
                l.asm.bind(miss);
                // The probe returns CF=1 with ZF=1 on address overflow.
                let can_collect = l.asm.new_label();
                l.asm.jcc(Cond::Ne, can_collect);
                l.asm.add_ri(true, Gp::Rsp, 8);
                l.asm.jmp(trap_alloc);
                l.asm.bind(can_collect);
                // After a successful collection R10 still holds the requested size.
                Some(retry)
            } else {
                None
            };
            if let Some(commit) = commit {
                let miss = l.asm.new_label();
                let overflow = l.asm.new_label();
                l.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                l.asm.add_rm(true, SCRATCH_GP2, cursor);
                l.asm.jcc(Cond::B, overflow);
                l.asm.cmp_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
                );
                l.asm.jcc(Cond::A, miss);
                l.asm.bind(commit);
                l.asm.movsd_xm(SCRATCH_FP2, cursor);
                l.asm.mov_mr(true, cursor, SCRATCH_GP2);
                l.asm.movq_rx(SCRATCH_GP2, SCRATCH_FP2);
                l.asm.ret();
                l.asm.bind(overflow);
                l.asm.add_ri(true, Gp::Rsp, 8);
                l.asm.jmp(trap_alloc);
                l.asm.bind(miss);
                l.asm.sub_rm(true, SCRATCH_GP2, cursor);
            }
            let n_regs = key.spill_gc_regs.len() + key.spill_ext_regs.len();
            // After caller's `call helper_lbl` (-8B), subtract `pad` so `(pad + 8) % 16 == 0`
            // (keeping `rsp % 16 == 0` at `call HELPER_GC_COLLECT`, with `pad >= 8`).
            let pad = ((((n_regs * 8) + 8 + 15) & !15) - 8) as i32;
            l.asm.sub_ri(true, Gp::Rsp, pad);
            let mut slot_i = 0i32;
            let mut gslots = Vec::with_capacity(key.spill_gc_regs.len() + key.gc_slots.len());
            let mut eslots = Vec::with_capacity(key.spill_ext_regs.len() + key.ext_slots.len());
            for &g in &key.spill_gc_regs {
                l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                gslots.push(slot_i);
                slot_i += 8;
            }
            for &g in &key.spill_ext_regs {
                l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                eslots.push(slot_i);
                slot_i += 8;
            }
            let frame_shift = pad + 8;
            for &off in &key.gc_slots {
                gslots.push(off + frame_shift);
            }
            for &off in &key.ext_slots {
                eslots.push(off + frame_shift);
            }
            l.asm.call_reloc(RelocTarget::Helper(HELPER_GC_COLLECT));
            l.asm.record_safepoint_with_callee_masks(
                caller_ret_off + (frame_shift as u32),
                gslots,
                eslots,
                key.live_callee_mask,
                pushed_callee_mask,
            );
            let mut reload_i = 0i32;
            for &g in &key.spill_gc_regs {
                l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                reload_i += 8;
            }
            for &g in &key.spill_ext_regs {
                l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                reload_i += 8;
            }
            let lbl_oom = l.asm.new_label();
            l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            l.asm.jcc(Cond::Ne, lbl_oom);
            if retry.is_none() {
                l.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            }
            l.asm.add_ri(true, Gp::Rsp, pad);
            if let Some(commit) = commit {
                // HELPER_GC_COLLECT preserves the request in R10.
                l.asm.add_rm(true, SCRATCH_GP2, cursor);
                l.asm.jmp(commit);
            } else if let Some(retry) = retry {
                l.asm.jmp(retry);
            } else {
                l.asm.mov_rm(true, SCRATCH_GP2, cursor);
                l.asm.ret();
            }
            l.asm.bind(lbl_oom);
            l.asm.add_ri(true, Gp::Rsp, frame_shift);
            l.asm.jmp(trap_alloc);
            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
        }
    }

    // ---- Cold out-of-line `HELPER_STORE_FUEL_YIELD` stubs ----
    let fuel_stubs = std::mem::take(&mut l.fuel_yield_stubs);
    if !fuel_stubs.is_empty() {
        let ep_trap = l.epilogue_trap_lbl();
        let pushed_callee_mask = l.pushed_callee_mask();
        let caller_ret_off = l.frame_caller_ret_off();
        for (si, stub) in fuel_stubs.into_iter().enumerate() {
            if let Some(b) = budget
                && (si & 63) == 0
            {
                b.check_deadline()?;
            }
            l.asm.bind(stub.slow_lbl);
            if l.ir.uses_gc {
                let plan = l
                    .alloc
                    .safepoint_for(stub.bb, crate::x64::regalloc::SAFEPOINT_BLOCK_ENTRY)
                    .ok_or_else(|| {
                        format!(
                            "x64: missing SafepointPlan for cold fuel stub fn {} bb{}",
                            l.ir.func_index, stub.bb
                        )
                    })?;
                let key = store_gc_key(plan);
                let n_regs = key.spill_gc_regs.len() + key.spill_ext_regs.len();
                let pad = if n_regs > 0 {
                    (((n_regs * 8) + 15) & !15) as i32
                } else {
                    0
                };
                let (stub_gc_slots, stub_ext_slots) = if pad > 0 {
                    l.asm.sub_ri(true, Gp::Rsp, pad);
                    let mut slot_i = 0i32;
                    let mut gslots =
                        Vec::with_capacity(key.spill_gc_regs.len() + key.gc_slots.len());
                    let mut eslots =
                        Vec::with_capacity(key.spill_ext_regs.len() + key.ext_slots.len());
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        gslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_mr(true, Mem::base_disp(Gp::Rsp, slot_i), g);
                        eslots.push(slot_i);
                        slot_i += 8;
                    }
                    for &off in &key.gc_slots {
                        gslots.push(off + pad);
                    }
                    for &off in &key.ext_slots {
                        eslots.push(off + pad);
                    }
                    (gslots, eslots)
                } else {
                    (key.gc_slots, key.ext_slots)
                };
                l.asm.mov_ri32(SCRATCH_GP2, stub.cost);
                l.asm
                    .call_reloc(RelocTarget::Helper(crate::x64::HELPER_STORE_FUEL_YIELD));
                l.asm.record_safepoint_with_callee_masks(
                    caller_ret_off + (pad as u32),
                    stub_gc_slots,
                    stub_ext_slots,
                    key.live_callee_mask,
                    pushed_callee_mask,
                );
                if pad > 0 {
                    let mut reload_i = 0i32;
                    for &g in &key.spill_gc_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    for &g in &key.spill_ext_regs {
                        l.asm.mov_rm(true, g, Mem::base_disp(Gp::Rsp, reload_i));
                        reload_i += 8;
                    }
                    l.asm.add_ri(true, Gp::Rsp, pad);
                }
            } else {
                l.asm.mov_ri32(SCRATCH_GP2, stub.cost);
                l.asm
                    .call_reloc(RelocTarget::Helper(crate::x64::HELPER_STORE_FUEL_YIELD));
            }
            l.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            l.asm.jcc(Cond::Ne, ep_trap);
            l.asm.jmp(stub.retry_lbl);
            check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
        }
    }

    // ---- Shared Cold Trap Stubs ----
    let has_any_trap = l.trap_oob.is_some()
        || l.trap_table_oob.is_some()
        || l.trap_ci.is_some()
        || l.trap_div0.is_some()
        || l.trap_int_ovf.is_some()
        || l.trap_unreach.is_some()
        || l.trap_alloc.is_some()
        || l.trap_unaligned.is_some()
        || l.trap_interrupt.is_some()
        || l.trap_out_of_fuel.is_some()
        || !l.extra_traps.is_empty()
        || l.trap_prop.is_some()
        || l.epilogue_trap.is_some();

    if has_any_trap {
        let ep_trap = l.epilogue_trap_lbl();
        let stubs: [(Option<Label>, u8); 8] = [
            (l.trap_oob, TRAP_OOB),
            (l.trap_table_oob, TRAP_TABLE_OOB),
            (l.trap_ci, TRAP_INDIRECT_CALL),
            (l.trap_div0, TRAP_DIV_ZERO),
            (l.trap_int_ovf, TRAP_INT_OVERFLOW),
            (l.trap_unreach, TRAP_UNREACHABLE),
            (l.trap_alloc, TRAP_ALLOC_FAILED),
            (l.trap_unaligned, TRAP_UNALIGNED_ATOMIC),
        ];
        let active_stubs: Vec<(Label, u8)> = stubs
            .into_iter()
            .filter_map(|(o, c)| o.map(|lbl| (lbl, c)))
            .chain(l.extra_traps.iter().copied())
            .collect();
        for (idx, (lbl, code)) in active_stubs.iter().copied().enumerate() {
            l.asm.bind(lbl);
            l.asm.mov_ri32(SCRATCH_GP1, u32::from(code));
            if idx + 1 < active_stubs.len()
                || l.trap_interrupt.is_some()
                || l.trap_out_of_fuel.is_some()
            {
                l.asm.jmp(ep_trap);
            }
        }
        if let Some(int_lbl) = l.trap_interrupt {
            l.asm.bind(int_lbl);
            l.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, crate::x64::OFF_STORE_INTERRUPT_WORD),
            );
            l.asm.mov_rm(false, SCRATCH_GP1, Mem::base(SCRATCH_GP1));
            if l.trap_out_of_fuel.is_some() {
                l.asm.jmp(ep_trap);
            }
        }
        if let Some(fuel_lbl) = l.trap_out_of_fuel {
            l.asm.bind(fuel_lbl);
            l.asm.mov_ri32(SCRATCH_GP1, crate::x64::TRAP_OUT_OF_FUEL);
        }
        if let Some(prop) = l.trap_prop {
            l.asm.bind(prop);
        }
        l.asm.bind(ep_trap);
        l.emit_epilogue_body();
    }

    // Early pre-prologue stack trap returns directly without popping callee-saved regs.
    if let Some(early) = early_stack_trap {
        l.asm.bind(early);
        if layout.debug_info {
            dbg_actions.push(UnwindAction::DefCfaOffset {
                code_off: l.asm.pos(),
                cfa_offset: 8,
            });
        }
        l.asm.mov_ri32(SCRATCH_GP1, u32::from(TRAP_CALL_STACK));
        l.asm.ret();
    }

    if layout.debug_info {
        l.asm.debug_info = Some(FnDebugInfo {
            unwind_actions: dbg_actions,
            prologue_end_off,
        });
    }

    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    if let Some((plan, first_helper)) = outline {
        l.asm.finish_outlining(plan, first_helper)?;
    }
    if optimize_for_size
        || (layout.is_store
            && layout.store_context_restore == crate::x64::StoreContextRestore::Shared)
    {
        l.asm.share_trap_branches(&[
            l.trap_oob,
            l.trap_table_oob,
            l.trap_ci,
            l.trap_div0,
            l.trap_int_ovf,
            l.trap_unreach,
            l.trap_alloc,
            l.trap_unaligned,
            l.trap_out_of_fuel,
            l.trap_prop,
            l.epilogue_trap,
        ]);
    }
    l.asm.finish_labels()?;
    check_limits(&l.asm, &mut charged_code, &mut charged_rodata)?;
    Ok(l.asm)
}

/// Returns `true` iff `ir` contains any call, helper, or macro-op that may clobber caller-saved
/// GP registers (`R8`/`R9`).
fn fn_has_clobbering_call_or_helper(ir: &IrFunc) -> bool {
    ir.blocks.iter().any(|bb| {
        matches!(
            bb.term,
            Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
        ) || bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::Call { .. }
                    | Op::CallIndirect { .. }
                    | Op::Trunc { .. }
                    | Op::MemGrow(_)
                    | Op::MemGrowIdx { .. }
                    | Op::MemCopy { .. }
                    | Op::MemCopyIdx { .. }
                    | Op::MemFill { .. }
                    | Op::MemFillIdx { .. }
                    | Op::MemInit { .. }
                    | Op::MemCopyConst { .. }
                    | Op::MemFillConst { .. }
                    | Op::MemByteSum { .. }
                    | Op::MemByteBlur3Div { .. }
                    | Op::F64AxpyLoop { .. }
                    | Op::VecElemLoop { .. }
                    | Op::VecReduceLoop { .. }
                    | Op::SlpWideChain { .. }
                    | Op::SimdOuterLoop { .. }
                    | Op::TableGrow { .. }
                    | Op::TableFill { .. }
                    | Op::TableCopy { .. }
                    | Op::TableInit { .. }
                    | Op::StructNew { .. }
                    | Op::StructNewDefault(_)
                    | Op::StructNewDesc { .. }
                    | Op::StructNewDefaultDesc { .. }
                    | Op::ArrayNewFixed { .. }
                    | Op::ArrayNew { .. }
                    | Op::ArrayNewDefault { .. }
                    | Op::ArrayNewData { .. }
                    | Op::ArrayNewElem { .. }
                    | Op::ArrayFill { .. }
                    | Op::ArrayCopy { .. }
                    | Op::ArrayInitData { .. }
                    | Op::ArrayInitElem { .. }
                    | Op::AnyConvertExtern(_)
                    | Op::ExnAlloc { .. }
                    | Op::AtomicWait { .. }
                    | Op::AtomicNotify { .. }
                    | Op::PgoFuncEnter(_)
                    | Op::PgoRecordCi { .. }
                    | Op::ContNew { .. }
                    | Op::ContBind { .. }
                    | Op::ContSuspend { .. }
                    | Op::ContSwitch { .. }
                    | Op::ContResume { .. }
            )
        })
    })
}

/// Picks an unused caller-saved GP register (`R9` or `R8`) to hold `[R15 + OFF_STORE_INTERRUPT_WORD]`
/// across all loop headers in a call/helper/safepoint-free `StoreCdylib` function, reducing each
/// loop cancellation poll from two dependent memory loads to a single `cmp dword ptr [reg], 0`.
fn pick_hoisted_caller_interrupt_ptr_reg(
    _ir: &IrFunc,
    alloc: &AllocResult,
    retained_entry_args: Option<&[Option<Val>; CALL_GP_ARGS.len()]>,
) -> Option<Gp> {
    let mut used_mask = 0u16;
    for loc in &alloc.locs {
        match *loc {
            Loc::Gp(g) => used_mask |= 1 << g.id(),
            Loc::RematAddr { base_reg, .. } => used_mask |= 1 << base_reg.id(),
            _ => {}
        }
    }
    if let Some(retained) = retained_entry_args {
        for (i, slot) in retained.iter().enumerate() {
            if slot.is_some() {
                used_mask |= 1 << CALL_GP_ARGS[i].id();
            }
        }
    }
    [Gp::R9, Gp::R8]
        .into_iter()
        .find(|&cand| (used_mask & (1 << cand.id())) == 0)
}

/// Picks an unused callee-saved GP register (`Rbx`, `Rbp`, `R14`, `R13`, `R12`) to hold
/// `[R15 + OFF_STORE_INTERRUPT_WORD]` across all loop headers in a `StoreCdylib` function that
/// contains calls, helpers, or GC safepoints (or where `R8`/`R9` are occupied).
///
/// The chosen register is pushed/popped in canonical order (`Rbx < Rbp < R12 < R13 < R14`),
/// included in `pushed_callee_mask` (so callers' live GC roots in that register are relocated
/// accurately during stack walks), and kept strictly CLEAR in every safepoint's `live_callee_mask`
/// (so the GC stack walker never treats the interrupt pointer as a GC reference).
fn pick_hoisted_callee_interrupt_ptr_reg(
    ir: &IrFunc,
    module: &X64Module,
    layout: &CtxLayout,
    alloc: &AllocResult,
) -> Option<Gp> {
    let mut used_mask = 0u16;
    for &g in &alloc.used_callee_gp {
        used_mask |= 1 << g.id();
    }
    if alloc.cached_host_ro.is_some() {
        used_mask |= (1 << crate::x64::regalloc::HOST_RO_BASE.id())
            | (1 << crate::x64::regalloc::HOST_RO_LEN.id());
    }
    for loc in &alloc.locs {
        match *loc {
            Loc::Gp(g) => used_mask |= 1 << g.id(),
            Loc::RematAddr { base_reg, .. } => used_mask |= 1 << base_reg.id(),
            _ => {}
        }
    }
    let n_imports = module.imports.len();
    let may_clobber_mem_regs = ir.blocks.iter().any(|bb| {
        let term_clob = match bb.term {
            Term::ReturnCall { func, .. } | Term::CallCatch { func, .. } => {
                (func as usize) < n_imports || ir.callee_may_clobber_mem_regs(func)
            }
            Term::ReturnCallIndirect { .. } | Term::CallIndirectCatch { .. } => true,
            _ => false,
        };
        term_clob
            || bb.insts.iter().any(|inst| match inst.op {
                Op::Call { func, .. } => {
                    (func as usize) < n_imports || ir.callee_may_clobber_mem_regs(func)
                }
                Op::CallIndirect { .. } | Op::MemGrow(_) | Op::MemGrowIdx { .. } => true,
                _ => false,
            })
    });
    let allow_r12 = layout.pinned_global.is_none();
    let allow_r13 = layout.pinned_global_2.is_none()
        && (module.memory.is_none() || layout.fixed_mem_bytes.is_some())
        && !may_clobber_mem_regs
        && alloc.cached_host_ro.is_none();
    let allow_r14 =
        module.memory.is_none() && !may_clobber_mem_regs && alloc.cached_host_ro.is_none();
    [Gp::Rbx, Gp::Rbp, Gp::R14, Gp::R13, Gp::R12]
        .into_iter()
        .find(|&cand| {
            let safe = match cand {
                Gp::Rbx | Gp::Rbp => true,
                Gp::R12 => allow_r12,
                Gp::R13 => allow_r13,
                Gp::R14 => allow_r14,
                _ => false,
            };
            safe && (used_mask & (1 << cand.id())) == 0
        })
}

/// Returns `true` iff loop header `bid` is a provably terminating, call/atomic-free 1-block or
/// 2-block counted leaf loop whose exact worst-case trip count is `<= 256` (so per-iteration
/// cancellation polling can be elided without weakening hang preemption).
fn is_small_bounded_leaf_loop(
    ir: &IrFunc,
    bid: u32,
    loop_constants: &mut Option<Vec<Option<i32>>>,
) -> bool {
    const MAX_ELIDED_TRIPS: i64 = 256;
    let hdr = &ir.blocks[bid as usize];
    if !hdr.is_loop_header || hdr.params.is_empty() {
        return false;
    }
    let has_blocking_op = |bb: &crate::x64::ir::Block| {
        bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::Call { .. } | Op::CallIndirect { .. } | Op::AtomicWait { .. }
            )
        })
    };
    if has_blocking_op(hdr) {
        return false;
    }
    let Term::CmpBranch {
        kind,
        a,
        b,
        then_bb,
        then_args,
        else_bb,
        else_args,
    } = hdr.term
    else {
        return false;
    };

    // Identify either a 1-block self-loop (`hdr -> hdr`) or a 2-block top-tested loop
    // (`hdr -> body -> hdr` with `body` exclusively entered from `hdr`).
    let (body_bid, latch_args, cmp_on_then) = if then_bb.0 == bid && else_bb.0 != bid {
        (bid, then_args, true)
    } else if else_bb.0 == bid && then_bb.0 != bid {
        (bid, else_args, false)
    } else if then_bb.0 != bid && else_bb.0 != bid {
        let try_two_block = |cand_body: u32, on_then: bool| -> Option<(u32, ValRange, bool)> {
            let bbb = &ir.blocks[cand_body as usize];
            if bbb.is_loop_header || !bbb.params.is_empty() || has_blocking_op(bbb) {
                return None;
            }
            if let Term::Jump { target, args } = bbb.term
                && target.0 == bid
            {
                // Ensure `cand_body` has no other predecessors besides `hdr`.
                let mut preds = 0usize;
                for ob in &ir.blocks {
                    ob.term.for_each_succ(&ir.br_tables, |s| {
                        if s.0 == cand_body {
                            preds += 1;
                        }
                    });
                }
                if preds == 1 {
                    return Some((cand_body, args, on_then));
                }
            }
            None
        };
        if let Some(found) = try_two_block(then_bb.0, true) {
            found
        } else if let Some(found) = try_two_block(else_bb.0, false) {
            found
        } else {
            return false;
        }
    } else {
        return false;
    };

    // Lowering only reads the IR. Share this index across all loop headers
    // and both the prologue and block emission, building it only on demand.
    let const_i32 = loop_constants.get_or_insert_with(|| {
        let mut constants = vec![None; ir.val_tys.len()];
        for bb in &ir.blocks {
            for inst in &bb.insts {
                if let (Some(r), Op::ConstI32(c)) = (inst.res, inst.op) {
                    constants[r.0 as usize] = Some(c);
                }
            }
        }
        constants
    });

    // Extract normalized `(cmp_val, backedge_cmp_op, lim)` for the condition that stays in the loop.
    let (cmp_val, raw_op, lim) = match kind {
        CmpBranchKind::I32Imm(op, imm) => (a, op, imm),
        CmpBranchKind::I32(op) => {
            if let Some(c) = const_i32[b.0 as usize] {
                (a, op, c)
            } else if let Some(c) = const_i32[a.0 as usize] {
                let swapped = match op {
                    CmpOp::Eq => CmpOp::Eq,
                    CmpOp::Ne => CmpOp::Ne,
                    CmpOp::LtS => CmpOp::GtS,
                    CmpOp::LeS => CmpOp::GeS,
                    CmpOp::GtS => CmpOp::LtS,
                    CmpOp::GeS => CmpOp::LeS,
                    CmpOp::LtU => CmpOp::GtU,
                    CmpOp::LeU => CmpOp::GeU,
                    CmpOp::GtU => CmpOp::LtU,
                    CmpOp::GeU => CmpOp::LeU,
                };
                (b, swapped, c)
            } else {
                return false;
            }
        }
        _ => return false,
    };
    let stay_op = if cmp_on_then {
        raw_op
    } else {
        match raw_op {
            CmpOp::Eq => CmpOp::Ne,
            CmpOp::Ne => CmpOp::Eq,
            CmpOp::LtS => CmpOp::GeS,
            CmpOp::LeS => CmpOp::GtS,
            CmpOp::GtS => CmpOp::LeS,
            CmpOp::GeS => CmpOp::LtS,
            CmpOp::LtU => CmpOp::GeU,
            CmpOp::LeU => CmpOp::GtU,
            CmpOp::GtU => CmpOp::LeU,
            CmpOp::GeU => CmpOp::LtU,
        }
    };

    // Match inductive step `iv_next = iv + step` (including same-sign chains produced by
    // loop unrolling, e.g. `(((iv + 1) + 1) + 1) + 1`) on the latch block.
    let latch_slice = ir.pool_slice(latch_args);
    if latch_slice.len() != hdr.params.len() {
        return false;
    }
    let body_bb = &ir.blocks[body_bid as usize];
    let mut found_iv: Option<(usize, i32, u32, bool)> = None;
    for (pi, (&iv, &iv_next)) in hdr.params.iter().zip(latch_slice.iter()).enumerate() {
        if ir.val_tys[iv.0 as usize] != Ty::I32 {
            continue;
        }
        let mut cur = iv_next;
        let mut total_step: i32 = 0;
        let mut chain_len: u32 = 0;
        let mut step_sign: i32 = 0;
        let mut matched = false;
        for _ in 0..16 {
            let Some((prev, imm)) = body_bb.insts.iter().find_map(|inst| {
                if inst.res == Some(cur)
                    && let Op::I32BinImm(IntBinOp::Add, lhs, imm) = inst.op
                    && imm != 0
                {
                    Some((lhs, imm))
                } else {
                    None
                }
            }) else {
                break;
            };
            let sgn = imm.signum();
            if step_sign == 0 {
                step_sign = sgn;
            } else if step_sign != sgn {
                break;
            }
            let Some(next_total) = total_step.checked_add(imm) else {
                break;
            };
            if next_total.unsigned_abs() > 64 {
                break;
            }
            total_step = next_total;
            chain_len += 1;
            if prev == iv {
                matched = true;
                break;
            }
            cur = prev;
        }
        if !matched || total_step == 0 {
            continue;
        }
        if cmp_val == iv {
            found_iv = Some((pi, total_step, chain_len, false));
            break;
        }
        if cmp_val == iv_next && body_bid == bid {
            found_iv = Some((pi, total_step, chain_len, true));
            break;
        }
    }
    let Some((iv_param_idx, step, chain_len, cmp_is_post_step)) = found_iv else {
        return false;
    };

    // Gather min/max constant initial value of `hdr.params[iv_param_idx]` across ALL external edges
    // into `hdr`, rejecting any non-constant or `BrTable` predecessor.
    let mut ext_min = i32::MAX;
    let mut ext_max = i32::MIN;
    let mut saw_ext = false;
    for (obi, ob) in ir.blocks.iter().enumerate() {
        if obi as u32 == body_bid {
            continue;
        }
        let mut check_edge = |target: crate::x64::ir::BlockId, args: ValRange| -> bool {
            if target.0 != bid {
                return true;
            }
            let s = ir.pool_slice(args);
            let Some(&arg_v) = s.get(iv_param_idx) else {
                return false;
            };
            let Some(c) = const_i32[arg_v.0 as usize] else {
                return false;
            };
            ext_min = ext_min.min(c);
            ext_max = ext_max.max(c);
            saw_ext = true;
            true
        };
        match ob.term {
            Term::Jump { target, args } => {
                if !check_edge(target, args) {
                    return false;
                }
            }
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                if !check_edge(then_bb, then_args) || !check_edge(else_bb, else_args) {
                    return false;
                }
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                if bt.default.0.0 == bid || bt.targets.iter().any(|&(t, _)| t.0 == bid) {
                    return false;
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                if ok_bb.0 == bid || catch_bb.0 == bid {
                    return false;
                }
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }
    if !saw_ext {
        return false;
    }

    // Compute exact worst-case trip count in `i64` with strict no-wraparound guards.
    let s = i64::from(step);
    let min0 = i64::from(ext_min) + if cmp_is_post_step { s } else { 0 };
    let max0 = i64::from(ext_max) + if cmp_is_post_step { s } else { 0 };
    if min0 < i64::from(i32::MIN) || max0 > i64::from(i32::MAX) {
        return false;
    }
    let lim_s = i64::from(lim);
    let max_trips: Option<i64> = if s > 0 {
        match stay_op {
            CmpOp::LtS | CmpOp::LeS => {
                let excl = if stay_op == CmpOp::LeS {
                    lim_s + 1
                } else {
                    lim_s
                };
                if min0 >= excl {
                    Some(0)
                } else {
                    let trips = (excl - min0 + s - 1) / s;
                    let end_hi = max0.saturating_add(trips.saturating_mul(s));
                    if end_hi <= i64::from(i32::MAX) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::LtU | CmpOp::LeU if min0 >= 0 && lim_s >= 0 => {
                let excl = if stay_op == CmpOp::LeU {
                    lim_s + 1
                } else {
                    lim_s
                };
                if min0 >= excl {
                    Some(0)
                } else {
                    let trips = (excl - min0 + s - 1) / s;
                    let end_hi = max0.saturating_add(trips.saturating_mul(s));
                    if end_hi <= i64::from(i32::MAX) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::Ne if ext_min == ext_max && lim_s >= min0 && (lim_s - min0) % s == 0 => {
                let trips = (lim_s - min0) / s;
                if min0 + trips * s <= i64::from(i32::MAX) {
                    Some(trips)
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        let dec = -s;
        match stay_op {
            CmpOp::GtS | CmpOp::GeS => {
                let excl = if stay_op == CmpOp::GeS {
                    lim_s - 1
                } else {
                    lim_s
                };
                if max0 <= excl {
                    Some(0)
                } else {
                    let trips = (max0 - excl + dec - 1) / dec;
                    let end_lo = min0.saturating_sub(trips.saturating_mul(dec));
                    if end_lo >= i64::from(i32::MIN) {
                        Some(trips)
                    } else {
                        None
                    }
                }
            }
            CmpOp::Ne if ext_min == ext_max && lim_s <= max0 && (max0 - lim_s) % dec == 0 => {
                let trips = (max0 - lim_s) / dec;
                if max0 - trips * dec >= i64::from(i32::MIN) {
                    Some(trips)
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    max_trips.is_some_and(|t| {
        t.saturating_add(i64::from(cmp_is_post_step))
            .saturating_mul(i64::from(chain_len))
            <= MAX_ELIDED_TRIPS
    })
}
