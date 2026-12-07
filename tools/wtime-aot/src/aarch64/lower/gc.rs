//! GC allocation, reference operations, and null-check analysis.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{CTX_REG, LowerA64, SFP1, SGP1, SGP2, SGP3, emit_load_off, emit_store_off};
use crate::aarch64::asm::{A64RelocTarget, Cond, Label, Reg};
use crate::aarch64::regalloc::{A64AllocResult, A64Loc, A64RematConst};
use crate::x64::gc_rt::{
    GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR, GC_OFF_FROM_BASE, GC_OFF_FROM_CAP, GC_OFF_TO_BASE,
    GC_OFF_TO_CAP,
};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, GcFieldLoadKind, GcHeapTarget, Inst, IrFunc, Op, Term, Ty, Val, ValRange,
};
use crate::x64::module::{
    CompileBudget, GC_DISPLAY_LEN, GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY,
    GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GC_HOST_EXTERN_TAG_HI, GcCanonType,
    GcCompositeInfo, GcRefShape, GcStorageKind, X64Module,
};
use crate::x64::opt::CfgDom;
use crate::x64::{
    CtxLayout, HELPER_GC_ARRAY_COPY, HELPER_GC_ARRAY_FILL, HELPER_GC_ARRAY_FILL_RAW,
    HELPER_GC_ARRAY_INIT_DATA, HELPER_GC_ARRAY_INIT_ELEM, HELPER_GC_COLLECT, OFF_SCRATCH_TMP,
    OFF_STORE_CANON_MAP, OFF_STORE_PTR, STORE_OFF_TYPE_DESCS_PTR, TRAP_ALLOC_FAILED,
    TRAP_INDIRECT_CALL, TRAP_OOB,
};

pub(super) const MIN_NON_LOOP_FIXED_SITES: usize = 8;

#[derive(Clone, Copy)]
pub(super) enum ColdGcAllocKind {
    FixedStore(i32),
    FixedStandalone(u32),
    DynStore,
    DynStandalone,
}

pub(super) struct ColdGcAllocStub {
    pub(super) slow_lbl: Label,
    pub(super) ret_lbl: Label,
    pub(super) bb: u32,
    pub(super) inst: u32,
    pub(super) kind: ColdGcAllocKind,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SharedGcKey {
    gc_slots: Vec<i32>,
    ext_slots: Vec<i32>,
    gc_regs: Vec<u8>,
    ext_regs: Vec<u8>,
    live_callee_mask: u8,
}

pub(super) struct CardMarkStub {
    pub(super) slow_lbl: Label,
    pub(super) done_lbl: Label,
    pub(super) obj_reg: Reg,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GcAllocBatchAction {
    /// Standard individual bump-pointer check + slow-path GC collect safepoint.
    Normal,
    /// First allocation in a folded batch: reserve and commit `total_bytes` in one
    /// check/safepoint/store, returning `batch_base` for this first object.
    ReserveAndAlloc(u32),
    /// Subsequent allocation in a folded batch whose space was already committed by the
    /// leading `ReserveAndAlloc`. When `anchor` is `Some((reg, delta))`, `reg` holds an
    /// earlier live object from the same batch so `new_obj = add x17, reg, #delta` with
    /// zero memory traffic; otherwise `new_obj = gc_alloc_ptr - tail_offset` with zero stores.
    PreReserved {
        tail_offset: u32,
        anchor: Option<(Reg, u32)>,
    },
}

impl<'a> LowerA64<'a> {
    fn needs_gc_null_check(&self) -> bool {
        !self
            .elided_gc_null_checks
            .get(self.cur_bb as usize)
            .is_some_and(|insts| insts.binary_search(&self.cur_inst).is_ok())
    }

    fn emit_gc_null_check(&mut self, r: Reg) {
        if self.needs_gc_null_check() {
            let trap = self.trap_label(TRAP_INDIRECT_CALL);
            self.asm.cbz(true, r, trap);
        }
    }

    /// Marks SSA `v` as guaranteed nursery-resident (young) within the current basic block
    /// until the next potentially collecting GC allocation or call.
    pub(super) fn mark_young(&mut self, v: Val) {
        if !self.layout.is_store || !self.ir.uses_gc {
            return;
        }
        let vi = v.0 as usize;
        if self.known_young.is_empty() {
            self.known_young.resize(self.ir.val_tys.len(), false);
        }
        if vi < self.known_young.len() && !self.known_young[vi] {
            self.known_young[vi] = true;
            self.young_trail.push(v.0);
        }
    }

    #[inline]
    pub(super) fn is_known_young(&self, v: Val) -> bool {
        self.known_young.get(v.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    pub(super) fn clear_known_young(&mut self) {
        for vi in self.young_trail.drain(..) {
            self.known_young[vi as usize] = false;
        }
    }

    #[inline]
    pub(super) fn propagate_young(&mut self, dst: Val, src: Val) {
        if self.is_known_young(src) {
            self.mark_young(dst);
        }
    }

    /// Returns `true` when `val` is statically known to be null or an immediate i31/extern-i31
    /// (never a nursery heap pointer), allowing card-marking write barriers to be elided.
    #[inline]
    fn val_is_non_heap_ref(&self, val: Val) -> bool {
        if self
            .val_is_i31
            .get(val.0 as usize)
            .copied()
            .unwrap_or(false)
        {
            return true;
        }
        match self.loc(val) {
            A64Loc::Remat(A64RematConst::I32(0)) => true,
            A64Loc::Remat(A64RematConst::I64(c)) => {
                let u = c as u64;
                u == 0 || (u & 1) != 0 || (u & GC_EXT_I31_TAG_HI) != 0
            }
            _ => false,
        }
    }

    #[inline]
    fn frame_caller_ret_off(&self) -> u32 {
        debug_assert!(self.alloc.has_calls);
        (self.saved_fp_lr_off + 8) as u32
    }

    /// Spills `gc_regs`, `ext_regs`, and optionally `LR` onto a 16-byte aligned temporary stack
    /// extension `[SP + 0 .. pad)` before a cold `bl HELPER_GC_COLLECT`, returning `pad`.
    fn emit_spill_cold_gc_regs(&mut self, gc_regs: &[u8], ext_regs: &[u8], save_lr: bool) -> i32 {
        let total = gc_regs.len() + ext_regs.len() + usize::from(save_lr);
        if total == 0 {
            return 0;
        }
        let pad = (((total * 8) + 15) & !15) as i32;
        self.asm.sub_imm(true, Reg::SP, Reg::SP, pad as u16);
        let mut regs: Vec<Reg> = Vec::with_capacity(total);
        regs.extend(gc_regs.iter().map(|&r| Reg(r)));
        regs.extend(ext_regs.iter().map(|&r| Reg(r)));
        if save_lr {
            regs.push(Reg::LR);
        }
        let mut i = 0usize;
        while i < regs.len() {
            let off = (i as i32) * 8;
            if i + 1 < regs.len() {
                self.asm.stp_x(regs[i], regs[i + 1], Reg::SP, off);
                i += 2;
            } else {
                self.asm.str_uimm(true, regs[i], Reg::SP, off as u32);
                i += 1;
            }
        }
        pad
    }

    /// Reloads `gc_regs`, `ext_regs`, and optionally `LR` from `[SP + 0 .. pad)` and restores `SP`.
    /// Preserves `W16` (`SGP1`) and `X17` (`SGP2`).
    fn emit_reload_cold_gc_regs(
        &mut self,
        gc_regs: &[u8],
        ext_regs: &[u8],
        save_lr: bool,
        pad: i32,
    ) {
        if pad == 0 {
            return;
        }
        let mut regs: Vec<Reg> =
            Vec::with_capacity(gc_regs.len() + ext_regs.len() + usize::from(save_lr));
        regs.extend(gc_regs.iter().map(|&r| Reg(r)));
        regs.extend(ext_regs.iter().map(|&r| Reg(r)));
        if save_lr {
            regs.push(Reg::LR);
        }
        let mut i = 0usize;
        while i < regs.len() {
            let off = (i as i32) * 8;
            if i + 1 < regs.len() {
                self.asm.ldp_x(regs[i], regs[i + 1], Reg::SP, off);
                i += 2;
            } else {
                self.asm.ldr_uimm(true, regs[i], Reg::SP, off as u32);
                i += 1;
            }
        }
        self.asm.add_imm(true, Reg::SP, Reg::SP, pad as u16);
    }

    fn record_cold_gc_safepoint(
        &mut self,
        base_gc_slots: &[i32],
        base_ext_slots: &[i32],
        n_gc_regs: usize,
        n_ext_regs: usize,
        live_callee_mask: u8,
        pad: i32,
    ) {
        if !self.ir.uses_gc {
            return;
        }
        if let Some(reg) = self.hoisted_int_reg {
            debug_assert!((19..=23).contains(&reg.0));
            debug_assert_eq!(
                live_callee_mask & (1u8 << (reg.0 - 19)),
                0,
                "aarch64: hoisted interrupt pointer register must not be marked live as a GC root"
            );
        }
        let mut gc_slots = Vec::with_capacity(n_gc_regs + base_gc_slots.len());
        for i in 0..n_gc_regs {
            gc_slots.push((i as i32) * 8);
        }
        for &off in base_gc_slots {
            gc_slots.push(off + pad);
        }
        let mut ext_slots = Vec::with_capacity(n_ext_regs + base_ext_slots.len());
        for j in 0..n_ext_regs {
            ext_slots.push(((n_gc_regs + j) as i32) * 8);
        }
        for &off in base_ext_slots {
            ext_slots.push(off + pad);
        }
        let frame_caller_ret_off = self.frame_caller_ret_off() + pad as u32;
        self.asm.record_safepoint(
            frame_caller_ret_off,
            gc_slots,
            ext_slots,
            live_callee_mask,
            self.pushed_callee_mask,
        );
    }

    /// Emits all deferred cold out-of-line GC collect stubs, per-function bump helpers, and
    /// card-marking slow paths into the currently active fragment (`Entry` or `Cold`).
    pub(super) fn flush_gc_stubs(&mut self) -> Result<(), String> {
        let gc_stubs = std::mem::take(&mut self.gc_alloc_stubs);
        let fuel_stubs = std::mem::take(&mut self.fuel_yield_stubs);
        let bump_order = std::mem::take(&mut self.bump_helper_order);
        self.bump_helpers.clear();
        let card_stubs = std::mem::take(&mut self.card_mark_stubs);

        if !gc_stubs.is_empty() {
            let gc_off = self.layout.gc.as_ref().map(|g| g.gc_state_off).unwrap_or(0);
            let trap_alloc = self.trap_label(TRAP_ALLOC_FAILED);
            for stub in gc_stubs {
                self.asm.bind(stub.slow_lbl);
                let plan = self
                    .alloc
                    .safepoint_for(stub.bb, stub.inst)
                    .ok_or_else(|| {
                        format!(
                            "aarch64: missing SafepointPlan for cold GC stub fn {} bb{} inst {}",
                            self.ir.func_index, stub.bb, stub.inst
                        )
                    })?;
                let gc_regs: Vec<u8> = plan.gc_regs.iter().map(|r| r.0).collect();
                let ext_regs: Vec<u8> = plan.ext_regs.iter().map(|r| r.0).collect();
                match stub.kind {
                    ColdGcAllocKind::FixedStore(res_i32) => {
                        let pad = self.emit_spill_cold_gc_regs(&gc_regs, &ext_regs, false);
                        self.asm.mov_imm64(SGP2, res_i32 as u32 as u64);
                        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
                        self.record_cold_gc_safepoint(
                            &plan.gc_slots,
                            &plan.ext_slots,
                            gc_regs.len(),
                            ext_regs.len(),
                            plan.live_callee_mask,
                            pad,
                        );
                        self.emit_reload_cold_gc_regs(&gc_regs, &ext_regs, false, pad);
                        self.asm.cbnz(false, SGP1, trap_alloc);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_PTR,
                            SGP3,
                        );
                        self.asm.ldr_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
                        self.asm.add_i32_checked(true, SGP2, SGP2, res_i32, SGP3);
                        self.asm.b(stub.ret_lbl);
                    }
                    ColdGcAllocKind::FixedStandalone(reserve_bytes) => {
                        let res_i32 = reserve_bytes as i32;
                        let pad = self.emit_spill_cold_gc_regs(&gc_regs, &ext_regs, false);
                        self.asm.mov_imm64(SGP2, u64::from(reserve_bytes));
                        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
                        self.record_cold_gc_safepoint(
                            &plan.gc_slots,
                            &plan.ext_slots,
                            gc_regs.len(),
                            ext_regs.len(),
                            plan.live_callee_mask,
                            pad,
                        );
                        self.emit_reload_cold_gc_regs(&gc_regs, &ext_regs, false, pad);
                        self.asm.cbnz(false, SGP1, trap_alloc);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            CTX_REG,
                            gc_off + GC_OFF_ALLOC_PTR,
                            SGP3,
                        );
                        self.asm.add_i32_checked(true, SGP1, SGP2, res_i32, SGP3);
                        self.asm.b(stub.ret_lbl);
                    }
                    ColdGcAllocKind::DynStore => {
                        // On entry: SGP1 = store_ptr, SGP2 = old_ptr + req_bytes, [SGP1+ALLOC_PTR] = old_ptr.
                        self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
                        self.asm.sub_r(true, SGP2, SGP2, SGP3);
                        let pad = self.emit_spill_cold_gc_regs(&gc_regs, &ext_regs, false);
                        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
                        self.record_cold_gc_safepoint(
                            &plan.gc_slots,
                            &plan.ext_slots,
                            gc_regs.len(),
                            ext_regs.len(),
                            plan.live_callee_mask,
                            pad,
                        );
                        self.emit_reload_cold_gc_regs(&gc_regs, &ext_regs, false, pad);
                        self.asm.cbnz(false, SGP1, trap_alloc);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_PTR,
                            SGP3,
                        );
                        self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
                        self.asm.add_r(true, SGP2, SGP3, SGP2);
                        self.asm.b(stub.ret_lbl);
                    }
                    ColdGcAllocKind::DynStandalone => {
                        // On entry: SGP1 = old_ptr + req_bytes, [CTX+gc_off+ALLOC_PTR] = old_ptr.
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            CTX_REG,
                            gc_off + GC_OFF_ALLOC_PTR,
                            SGP3,
                        );
                        self.asm.sub_r(true, SGP2, SGP1, SGP2);
                        let pad = self.emit_spill_cold_gc_regs(&gc_regs, &ext_regs, false);
                        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
                        self.record_cold_gc_safepoint(
                            &plan.gc_slots,
                            &plan.ext_slots,
                            gc_regs.len(),
                            ext_regs.len(),
                            plan.live_callee_mask,
                            pad,
                        );
                        self.emit_reload_cold_gc_regs(&gc_regs, &ext_regs, false, pad);
                        self.asm.cbnz(false, SGP1, trap_alloc);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            gc_off + GC_OFF_ALLOC_PTR,
                            SGP3,
                        );
                        self.asm.add_r(true, SGP1, SGP1, SGP2);
                        self.asm.b(stub.ret_lbl);
                    }
                }
            }
        }

        // Per-function deduplicated bump helpers for `outline_blocks` sites with live caller-saved
        // (or reclaimed callee-saved) GC register roots.
        for (key, helper_lbl) in bump_order {
            let slow_lbl = self.asm.active.new_label();
            let ret_err = self.asm.active.new_label();
            self.asm.active.bind(helper_lbl);
            // Fast path: identical to module-wide `HELPER_STORE_BUMP` (X17 = req_bytes -> X17 = obj, W16 = 0).
            self.asm
                .active
                .ldr_uimm(true, SGP1, CTX_REG, OFF_STORE_PTR as u32);
            self.asm
                .active
                .ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.active.add_r(true, SGP3, SGP3, SGP2);
            self.asm
                .active
                .ldr_uimm(true, SGP1, SGP1, GC_OFF_ALLOC_LIMIT as u32);
            self.asm.active.cmp_r(true, SGP3, SGP1);
            self.asm.active.b_cond(Cond::Hi, slow_lbl);
            self.asm
                .active
                .ldr_uimm(true, SGP1, CTX_REG, OFF_STORE_PTR as u32);
            self.asm
                .active
                .str_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.active.sub_r(true, SGP2, SGP3, SGP2);
            self.asm.active.movz(false, SGP1, 0, 0);
            self.asm.active.ret();

            // Slow path: save LR + caller-saved GC regs, collect, reload, commit bump.
            self.asm.active.bind(slow_lbl);
            let pad = self.emit_spill_cold_gc_regs(&key.gc_regs, &key.ext_regs, true);
            self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
            self.record_cold_gc_safepoint(
                &key.gc_slots,
                &key.ext_slots,
                key.gc_regs.len(),
                key.ext_regs.len(),
                key.live_callee_mask,
                pad,
            );
            self.emit_reload_cold_gc_regs(&key.gc_regs, &key.ext_regs, true, pad);
            self.asm.active.cbnz(false, SGP1, ret_err);
            self.asm
                .active
                .ldr_uimm(true, SGP1, CTX_REG, OFF_STORE_PTR as u32);
            self.asm
                .active
                .ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.active.add_r(true, SGP2, SGP3, SGP2);
            self.asm
                .active
                .str_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.active.mov_r(true, SGP2, SGP3);
            self.asm.active.movz(false, SGP1, 0, 0);
            self.asm.active.bind(ret_err);
            self.asm.active.ret();
        }

        // Cold out-of-line card-marking slow paths (7 insns moved out of hot blocks; shared via
        // fragment-local `bl` helper when `has_calls && stubs.len() >= 2`).
        if !card_stubs.is_empty() {
            if self.alloc.has_calls && card_stubs.len() >= 2 {
                let shared_lbl = self.asm.active.new_label();
                for stub in card_stubs {
                    self.asm.bind(stub.slow_lbl);
                    if stub.obj_reg != SGP2 {
                        self.asm.mov_r(true, SGP2, stub.obj_reg);
                    }
                    self.asm.active.bl_label(shared_lbl);
                    self.asm.b(stub.done_lbl);
                }
                self.asm.active.bind(shared_lbl);
                self.asm
                    .active
                    .ldr_uimm(true, SGP3, SGP1, GC_OFF_FROM_BASE as u32);
                self.asm.active.sub_r(true, SGP3, SGP2, SGP3);
                self.asm.active.lsr_imm(true, SGP3, SGP3, 9);
                self.asm
                    .active
                    .ldr_uimm(true, SGP1, SGP1, GC_OFF_TO_BASE as u32);
                self.asm.active.add_r(true, SGP1, SGP1, SGP3);
                self.asm.active.movz(false, SGP3, 1, 0);
                self.asm.active.strb_uimm(SGP3, SGP1, 0);
                self.asm.active.ret();
            } else {
                for stub in card_stubs {
                    self.asm.bind(stub.slow_lbl);
                    self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_FROM_BASE as u32);
                    self.asm.sub_r(true, SGP3, stub.obj_reg, SGP3);
                    self.asm.lsr_imm(true, SGP3, SGP3, 9);
                    self.asm.ldr_uimm(true, SGP1, SGP1, GC_OFF_TO_BASE as u32);
                    self.asm.add_r(true, SGP1, SGP1, SGP3);
                    self.asm.movz(false, SGP3, 1, 0);
                    self.asm.strb_uimm(SGP3, SGP1, 0);
                    self.asm.b(stub.done_lbl);
                }
            }
        }

        if !fuel_stubs.is_empty() {
            let ep_trap = self.epilogue_trap_lbl();
            for stub in fuel_stubs {
                self.asm.bind(stub.slow_lbl);
                if self.ir.uses_gc {
                    let plan = self
                        .alloc
                        .safepoint_for(stub.bb, crate::x64::regalloc::SAFEPOINT_BLOCK_ENTRY)
                        .ok_or_else(|| {
                            format!(
                                "aarch64: missing SafepointPlan for cold fuel stub fn {} bb{}",
                                self.ir.func_index, stub.bb
                            )
                        })?;
                    let gc_regs: Vec<u8> = plan.gc_regs.iter().map(|r| r.0).collect();
                    let ext_regs: Vec<u8> = plan.ext_regs.iter().map(|r| r.0).collect();
                    let pad = self.emit_spill_cold_gc_regs(&gc_regs, &ext_regs, false);
                    self.asm.mov_imm64(SGP2, u64::from(stub.cost));
                    self.asm
                        .bl_reloc(A64RelocTarget::Helper(crate::x64::HELPER_STORE_FUEL_YIELD));
                    self.record_cold_gc_safepoint(
                        &plan.gc_slots,
                        &plan.ext_slots,
                        gc_regs.len(),
                        ext_regs.len(),
                        plan.live_callee_mask,
                        pad,
                    );
                    self.emit_reload_cold_gc_regs(&gc_regs, &ext_regs, false, pad);
                } else {
                    self.asm.mov_imm64(SGP2, u64::from(stub.cost));
                    self.asm
                        .bl_reloc(A64RelocTarget::Helper(crate::x64::HELPER_STORE_FUEL_YIELD));
                }
                let lbl_ok = self.asm.new_label();
                self.asm.cbz(false, SGP1, lbl_ok);
                self.asm.b(ep_trap);
                self.asm.bind(lbl_ok);
                self.asm.b(stub.retry_lbl);
            }
        }
        Ok(())
    }

    /// Records a machine-code GC safepoint at the current `asm.pos()` (immediately after a `bl`/`blr`).
    pub(super) fn record_gc_safepoint(&mut self, inst_idx: u32) -> Result<(), String> {
        if !self.ir.uses_gc {
            return Ok(());
        }
        let plan = self
            .alloc
            .safepoint_for(self.cur_bb, inst_idx)
            .ok_or_else(|| {
                format!(
                    "aarch64: missing SafepointPlan for fn {} bb{} inst {inst_idx}",
                    self.ir.func_index, self.cur_bb
                )
            })?;
        if let Some(reg) = self.hoisted_int_reg {
            debug_assert!((19..=23).contains(&reg.0));
            debug_assert_eq!(
                plan.live_callee_mask & (1u8 << (reg.0 - 19)),
                0,
                "aarch64: hoisted interrupt pointer register must not be marked live as a GC root"
            );
        }
        let frame_caller_ret_off = self.frame_caller_ret_off();
        self.asm.record_safepoint(
            frame_caller_ret_off,
            plan.gc_slots.clone(),
            plan.ext_slots.clone(),
            plan.live_callee_mask,
            self.pushed_callee_mask,
        );
        Ok(())
    }

    /// Writes the 32-bit (or zero-extended 64-bit for structs) GC object header word to `[obj_reg + 0]`.
    /// Clobbers ONLY `SGP1 (X16)` and `SGP3 (X24)`.
    fn emit_write_gc_header(&mut self, obj_reg: Reg, gt: &GcCanonType, is_struct_64: bool) {
        if self.layout.is_store {
            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize) as i32) * 4;
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_CANON_MAP,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I32,
                Some(SGP1),
                None,
                SGP1,
                hdr_off,
                SGP3,
            );
            self.asm.str_uimm(is_struct_64, SGP1, obj_reg, 0);
        } else if is_struct_64 {
            self.asm.mov_imm64(SGP1, u64::from(gt.header_word()));
            self.asm.str_uimm(true, SGP1, obj_reg, 0);
        } else {
            self.asm.mov_imm32(SGP1, gt.header_word());
            self.asm.str_uimm(false, SGP1, obj_reg, 0);
        }
    }

    /// Inline bump-pointer allocation of a fixed `size_bytes` (multiple of 8, `>= 8`) GC object
    /// with a cold preserve-all `HELPER_GC_COLLECT` safepoint.
    /// Returns the new object pointer in `SGP2 (X17)` while preserving all allocatable GP/FP regs.
    fn emit_gc_alloc_fixed(&mut self, size_bytes: u32) -> Result<(), String> {
        let action = std::mem::replace(&mut self.cur_gc_alloc_action, GcAllocBatchAction::Normal);
        if let GcAllocBatchAction::PreReserved {
            tail_offset,
            anchor,
        } = action
        {
            // Guaranteed sufficient contiguous nursery space already committed by the
            // leading folded `ReserveAndAlloc`; no GC can trigger here and zero
            // bump-pointer stores are needed.
            if let Some((anchor_reg, delta)) = anchor {
                let delta_i32 = i32::try_from(delta)
                    .map_err(|_| "aarch64: folded GC alloc anchor delta exceeds i32")?;
                self.asm
                    .add_i32_checked(true, SGP2, anchor_reg, delta_i32, SGP3);
                return Ok(());
            }
            let tail_i32 = i32::try_from(tail_offset)
                .map_err(|_| "aarch64: folded GC alloc tail offset exceeds i32")?;
            if self.layout.is_store {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_PTR,
                    SGP3,
                );
                self.asm.ldr_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            } else {
                let gc_off = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("aarch64: GC alloc without GcCtxLayout")?
                    .gc_state_off;
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP2),
                    None,
                    CTX_REG,
                    gc_off + GC_OFF_ALLOC_PTR,
                    SGP3,
                );
            }
            self.asm.add_i32_checked(true, SGP2, SGP2, -tail_i32, SGP3);
            return Ok(());
        }
        // Any non-PreReserved allocation may trigger a minor GC, invalidating nursery-residency
        // facts for previously allocated objects in the current basic block.
        self.clear_known_young();
        let reserve_bytes = match action {
            GcAllocBatchAction::ReserveAndAlloc(total) if total > size_bytes => total,
            _ => size_bytes,
        };
        if self.outline_blocks.get(self.cur_bb as usize) == Some(&true)
            && (self.alloc.optimize_for_size
                || self.is_cold
                || action == GcAllocBatchAction::Normal)
        {
            let plan = self
                .alloc
                .safepoint_for(self.cur_bb, self.cur_inst)
                .ok_or_else(|| {
                    format!(
                        "aarch64: missing SafepointPlan for outlined alloc fn {} bb{} inst {}",
                        self.ir.func_index, self.cur_bb, self.cur_inst
                    )
                })?;
            let trap = self.trap_label(TRAP_ALLOC_FAILED);
            if plan.gc_regs.is_empty() && plan.ext_regs.is_empty() {
                self.asm.mov_imm64(SGP2, u64::from(reserve_bytes));
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(crate::aarch64::HELPER_STORE_BUMP));
                self.record_gc_safepoint(self.cur_inst)?;
                self.asm.cbnz(false, SGP1, trap);
            } else {
                let key = SharedGcKey {
                    gc_slots: plan.gc_slots.clone(),
                    ext_slots: plan.ext_slots.clone(),
                    gc_regs: plan.gc_regs.iter().map(|r| r.0).collect(),
                    ext_regs: plan.ext_regs.iter().map(|r| r.0).collect(),
                    live_callee_mask: plan.live_callee_mask,
                };
                let helper_lbl = if let Some(&lbl) = self.bump_helpers.get(&key) {
                    lbl
                } else {
                    let lbl = self.asm.active.new_label();
                    self.bump_helpers.insert(key.clone(), lbl);
                    self.bump_helper_order.push((key, lbl));
                    lbl
                };
                self.asm.mov_imm64(SGP2, u64::from(reserve_bytes));
                self.asm.active.bl_label(helper_lbl);
                self.asm.cbnz(false, SGP1, trap);
            }
            return Ok(());
        }
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("aarch64: GC alloc without GcCtxLayout")?
            .gc_state_off;
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let res_i32 =
            i32::try_from(reserve_bytes).map_err(|_| "aarch64: fixed GC alloc size exceeds i32")?;
        if self.layout.is_store {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_PTR,
                SGP3,
            );
            self.asm.ldr_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.add_i32_checked(true, SGP2, SGP2, res_i32, SGP3);
            self.asm
                .ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_LIMIT as u32);
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.str_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.add_i32_checked(true, SGP2, SGP2, -res_i32, SGP3);
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::FixedStore(res_i32),
            });
            return Ok(());
        }
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        self.asm.add_i32_checked(true, SGP1, SGP2, res_i32, SGP3);
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP3),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_LIMIT,
            SGP3,
        );
        self.asm.cmp_r(true, SGP1, SGP3);
        self.asm.b_cond(Cond::Hi, slow_lbl);
        self.asm.bind(ret_lbl);
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        self.gc_alloc_stubs.push(ColdGcAllocStub {
            slow_lbl,
            ret_lbl,
            bb: self.cur_bb,
            inst: self.cur_inst,
            kind: ColdGcAllocKind::FixedStandalone(reserve_bytes),
        });
        Ok(())
    }

    /// Inline bump-pointer allocation of a dynamic-length GC array (`align8(8 + len * elem_sz)`)
    /// with a cold out-of-line preserve-all `HELPER_GC_COLLECT` safepoint, preserving ALL allocatable regs.
    /// Stores the freshly allocated `new_obj` pointer into `[CTX_REG + OFF_SCRATCH_TMP]`.
    fn emit_gc_alloc_array_dyn(&mut self, len_val: Val, elem_sz: u32) -> Result<(), String> {
        if self.outline_blocks.get(self.cur_bb as usize) == Some(&true)
            && let Some(bytes) = constant_array_bytes(self.loc(len_val), elem_sz)
        {
            self.emit_gc_alloc_fixed(bytes)?;
            emit_store_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            return Ok(());
        }
        self.clear_known_young();
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("aarch64: GC array alloc without GcCtxLayout")?
            .gc_state_off;
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let trap_alloc = self.trap_label(TRAP_ALLOC_FAILED);
        let lr = self.gp_read(len_val, SGP1);
        self.asm.uxtw(SGP2, lr);
        if elem_sz > 1 {
            debug_assert!(elem_sz.is_power_of_two());
            self.asm
                .lsl_imm(true, SGP2, SGP2, elem_sz.trailing_zeros() as u8);
        }
        self.asm.add_imm(true, SGP2, SGP2, 15);
        self.asm.and_imm_align8(SGP2, SGP2);

        if self.layout.is_store {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_PTR,
                SGP3,
            );
            self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.adds_r(true, SGP2, SGP3, SGP2);
            self.asm.b_cond(Cond::Hs, trap_alloc);
            self.asm
                .ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_LIMIT as u32);
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.str_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            emit_store_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP2,
            );
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::DynStore,
            });
            return Ok(());
        }

        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        self.asm.adds_r(true, SGP1, SGP1, SGP2);
        self.asm.b_cond(Cond::Hs, trap_alloc);
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP3),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_LIMIT,
            SGP3,
        );
        self.asm.cmp_r(true, SGP1, SGP3);
        self.asm.b_cond(Cond::Hi, slow_lbl);
        self.asm.bind(ret_lbl);
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );
        self.gc_alloc_stubs.push(ColdGcAllocStub {
            slow_lbl,
            ret_lbl,
            bb: self.cur_bb,
            inst: self.cur_inst,
            kind: ColdGcAllocKind::DynStandalone,
        });
        Ok(())
    }

    /// Checks whether `actual_cid` (in `SGP2`, zero-extended u32) is a subtype of
    /// `(target_canon_id, target_depth)` using O(1) Cohen display / overflow table lookup.
    /// Clobbers `SGP1`, `SGP2`, `SGP3`; jumps to `lbl_false` on mismatch.
    fn emit_gc_canon_subtype_check(
        &mut self,
        type_desc_ro_off: u32,
        target_canon_id: u32,
        target_depth: u32,
        lbl_false: Label,
    ) {
        self.asm.lsl_imm(true, SGP2, SGP2, 6); // actual_cid * 64
        if self.layout.is_store {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_PTR,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                SGP1,
                STORE_OFF_TYPE_DESCS_PTR,
                SGP3,
            );
            self.asm.add_r(true, SGP2, SGP1, SGP2); // &StoreTypeDesc[actual_cid]
            if (target_depth as usize) < GC_DISPLAY_LEN {
                let disp_off = 16 + target_depth * 4;
                self.asm.ldr_uimm(false, SGP2, SGP2, disp_off);
            } else {
                self.asm.ldr_uimm(false, SGP1, SGP2, 8); // actual_depth
                self.asm.mov_imm32(SGP3, target_depth);
                self.asm.cmp_r(false, SGP1, SGP3);
                self.asm.b_cond(Cond::Lo, lbl_false);
                self.asm.ldr_uimm(true, SGP2, SGP2, 56); // supertypes_all_ptr
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(SGP2),
                    None,
                    SGP2,
                    (target_depth as i32) * 4,
                    SGP3,
                );
            }
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_CANON_MAP,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I32,
                Some(SGP1),
                None,
                SGP1,
                (target_canon_id as i32) * 4,
                SGP3,
            );
            self.asm.cmp_r(false, SGP2, SGP1);
            self.asm.b_cond(Cond::Ne, lbl_false);
            return;
        }
        self.asm
            .adr_reloc(SGP1, A64RelocTarget::Rodata(type_desc_ro_off));
        self.asm.add_r(true, SGP2, SGP1, SGP2); // &TypeDesc[actual_cid]
        if (target_depth as usize) < GC_DISPLAY_LEN {
            let disp_off = 24 + target_depth * 4;
            self.asm.ldr_uimm(false, SGP2, SGP2, disp_off);
            self.asm.mov_imm32(SGP1, target_canon_id);
            self.asm.cmp_r(false, SGP2, SGP1);
            self.asm.b_cond(Cond::Ne, lbl_false);
        } else {
            self.asm.ldr_uimm(false, SGP1, SGP2, 20); // actual_depth
            self.asm.mov_imm32(SGP3, target_depth);
            self.asm.cmp_r(false, SGP1, SGP3);
            self.asm.b_cond(Cond::Lo, lbl_false);
            self.asm.ldrsw_uimm(SGP2, SGP2, 16); // super_overflow_rel
            self.asm
                .adr_reloc(SGP1, A64RelocTarget::Rodata(type_desc_ro_off));
            self.asm.add_r(true, SGP2, SGP1, SGP2);
            emit_load_off(
                &mut self.asm,
                Ty::I32,
                Some(SGP1),
                None,
                SGP2,
                (target_depth as i32) * 4,
                SGP3,
            );
            self.asm.mov_imm32(SGP2, target_canon_id);
            self.asm.cmp_r(false, SGP1, SGP2);
            self.asm.b_cond(Cond::Ne, lbl_false);
        }
    }

    /// Tests whether non-null `val_reg` matches `target`, jumping to `lbl_false` on mismatch.
    /// Uses ONLY `SGP1`, `SGP2`, `SGP3`.
    fn emit_gc_nonnull_matches_target(
        &mut self,
        val_reg: Reg,
        target: GcHeapTarget,
        lbl_false: Label,
    ) -> Result<(), String> {
        let gc = self
            .layout
            .gc
            .as_ref()
            .ok_or("aarch64: GC type test without GcCtxLayout")?;
        match target {
            GcHeapTarget::Any
            | GcHeapTarget::Extern
            | GcHeapTarget::Func
            | GcHeapTarget::Exn
            | GcHeapTarget::Cont => {}
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn
            | GcHeapTarget::NoCont => {
                self.asm.b(lbl_false);
            }
            GcHeapTarget::I31 => {
                self.asm.tst_imm_low_bits(false, val_reg, 1);
                self.asm.b_cond(Cond::Eq, lbl_false);
            }
            GcHeapTarget::Eq => {
                let lbl_match = self.asm.new_label();
                self.asm.tst_imm_low_bits(false, val_reg, 1);
                self.asm.b_cond(Cond::Ne, lbl_match);
                self.asm.ldr_uimm(false, SGP1, val_reg, 0);
                self.asm.and_imm_6_w(SGP1, SGP1);
                self.asm
                    .cmp_imm(false, SGP1, GC_HDR_KIND_INTERNAL_EXTERN as u16);
                self.asm.b_cond(Cond::Eq, lbl_false);
                self.asm.bind(lbl_match);
            }
            GcHeapTarget::Struct => {
                self.asm.tst_imm_low_bits(false, val_reg, 1);
                self.asm.b_cond(Cond::Ne, lbl_false);
                self.asm.ldr_uimm(false, SGP1, val_reg, 0);
                self.asm.and_imm_6_w(SGP1, SGP1);
                self.asm.cmp_imm(false, SGP1, GC_HDR_KIND_STRUCT as u16);
                self.asm.b_cond(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Array => {
                self.asm.tst_imm_low_bits(false, val_reg, 1);
                self.asm.b_cond(Cond::Ne, lbl_false);
                self.asm.ldr_uimm(false, SGP1, val_reg, 0);
                self.asm.and_imm_6_w(SGP1, SGP1);
                self.asm.cmp_imm(false, SGP1, GC_HDR_KIND_ARRAY as u16);
                self.asm.b_cond(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Concrete {
                canon_id,
                is_func,
                exact,
            } => {
                let gt = &self.module.gc_canon_types[canon_id as usize];
                if is_func {
                    if self.layout.is_store {
                        self.asm.ldr_uimm(false, SGP2, val_reg, 16);
                        if gt.is_final || exact {
                            emit_load_off(
                                &mut self.asm,
                                Ty::I64,
                                Some(SGP1),
                                None,
                                CTX_REG,
                                OFF_STORE_CANON_MAP,
                                SGP3,
                            );
                            emit_load_off(
                                &mut self.asm,
                                Ty::I32,
                                Some(SGP1),
                                None,
                                SGP1,
                                (gt.canon_id as i32) * 4,
                                SGP3,
                            );
                            self.asm.cmp_r(false, SGP2, SGP1);
                            self.asm.b_cond(Cond::Ne, lbl_false);
                        } else {
                            self.emit_gc_canon_subtype_check(
                                gc.type_desc_ro_off,
                                gt.canon_id,
                                gt.depth,
                                lbl_false,
                            );
                        }
                    } else {
                        self.asm.sub_imm(true, SGP2, val_reg, 1);
                        self.asm
                            .adr_reloc(SGP1, A64RelocTarget::Rodata(gc.func_canon_ro_off));
                        self.asm.ldr_reg_scaled(false, SGP2, SGP1, SGP2, true);
                        if gt.is_final || exact {
                            self.asm.mov_imm32(SGP1, gt.canon_id);
                            self.asm.cmp_r(false, SGP2, SGP1);
                            self.asm.b_cond(Cond::Ne, lbl_false);
                        } else {
                            self.emit_gc_canon_subtype_check(
                                gc.type_desc_ro_off,
                                gt.canon_id,
                                gt.depth,
                                lbl_false,
                            );
                        }
                    }
                } else {
                    let expected_kind = match gt.composite {
                        GcCompositeInfo::Struct { .. } => GC_HDR_KIND_STRUCT,
                        GcCompositeInfo::Array { .. } => GC_HDR_KIND_ARRAY,
                        GcCompositeInfo::Func | GcCompositeInfo::Cont(_) => unreachable!(),
                    };
                    self.asm.tst_imm_low_bits(false, val_reg, 1);
                    self.asm.b_cond(Cond::Ne, lbl_false);
                    self.asm.ldr_uimm(false, SGP2, val_reg, 0);
                    if gt.is_final || exact {
                        if self.layout.is_store {
                            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize)
                                as i32)
                                * 4;
                            emit_load_off(
                                &mut self.asm,
                                Ty::I64,
                                Some(SGP1),
                                None,
                                CTX_REG,
                                OFF_STORE_CANON_MAP,
                                SGP3,
                            );
                            emit_load_off(
                                &mut self.asm,
                                Ty::I32,
                                Some(SGP1),
                                None,
                                SGP1,
                                hdr_off,
                                SGP3,
                            );
                            self.asm.cmp_r(false, SGP2, SGP1);
                            self.asm.b_cond(Cond::Ne, lbl_false);
                        } else {
                            self.asm.mov_imm32(SGP1, gt.header_word());
                            self.asm.cmp_r(false, SGP2, SGP1);
                            self.asm.b_cond(Cond::Ne, lbl_false);
                        }
                    } else {
                        self.asm.and_imm_6_w(SGP1, SGP2);
                        self.asm.cmp_imm(false, SGP1, expected_kind as u16);
                        self.asm.b_cond(Cond::Ne, lbl_false);
                        self.asm.lsr_imm(false, SGP2, SGP2, 3);
                        self.emit_gc_canon_subtype_check(
                            gc.type_desc_ro_off,
                            gt.canon_id,
                            gt.depth,
                            lbl_false,
                        );
                    }
                }
            }
            GcHeapTarget::ConcreteCont { canon_id, exact } => {
                let gt = &self.module.gc_canon_types[canon_id as usize];
                self.asm.ldr_uimm(false, SGP2, val_reg, 0);
                if gt.is_final || exact {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_CANON_MAP,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP1),
                        None,
                        SGP1,
                        (gt.canon_id as i32) * 4,
                        SGP3,
                    );
                    self.asm.cmp_r(false, SGP2, SGP1);
                    self.asm.b_cond(Cond::Ne, lbl_false);
                } else {
                    self.emit_gc_canon_subtype_check(
                        gc.type_desc_ro_off,
                        gt.canon_id,
                        gt.depth,
                        lbl_false,
                    );
                }
            }
        }
        Ok(())
    }

    /// Emits the generational GC card-marking write barrier for `StoreCdylib` on AArch64.
    /// Keeps the hot path to a 4-6 instruction nursery check and moves the 7-insn card-table
    /// dirtying slow path out-of-line into a cold stub (shared via fragment-local `bl` when
    /// `has_calls && stubs >= 2`). Preserves `obj_reg`, `val_reg`, and all allocatable GP/FP regs.
    fn emit_store_gc_write_barrier(
        &mut self,
        obj_reg: Reg,
        val_reg: Option<Reg>,
        check_null: bool,
    ) {
        if !self.layout.is_store {
            return;
        }
        debug_assert_ne!(obj_reg, SGP1);
        debug_assert_ne!(obj_reg, SGP3);
        let lbl_done = self.asm.new_label();
        let slow_lbl = self.asm.new_label();
        if check_null {
            self.asm.cbz(true, obj_reg, lbl_done);
        }
        self.asm.ldr_uimm(true, SGP1, CTX_REG, OFF_STORE_PTR as u32);
        self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_TO_CAP as u32);
        self.asm.cmp_r(true, obj_reg, SGP3);
        if let Some(vr) = val_reg
            && vr != SGP1
            && vr != SGP3
        {
            self.asm.b_cond(Cond::Hs, lbl_done);
            self.asm.cmp_r(true, vr, SGP3);
            self.asm.b_cond(Cond::Hs, slow_lbl);
        } else {
            self.asm.b_cond(Cond::Lo, slow_lbl);
        }
        self.asm.bind(lbl_done);
        self.card_mark_stubs.push(CardMarkStub {
            slow_lbl,
            done_lbl: lbl_done,
            obj_reg,
        });
    }

    /// Decompresses a zero-extended 32-bit compressed GC/Extern heap word in `d` into a full
    /// 64-bit register value for `StoreCdylib` (8 GiB-aligned shift-by-1 cage: `ptr = base + (raw << 1)`).
    /// Uses `SGP3` as scratch.
    fn emit_store_gc_decompress(
        &mut self,
        d: Reg,
        storage: GcStorageKind,
        shape: GcRefShape,
        non_null: bool,
    ) {
        debug_assert!(self.layout.is_store && storage.is_compressed_ref());
        debug_assert_ne!(d, SGP3);
        match storage {
            GcStorageKind::GcRef => match shape {
                GcRefShape::I31Only => {}
                GcRefShape::HeapOnly => {
                    if non_null {
                        self.asm.ldr_uimm(true, SGP3, CTX_REG, OFF_STORE_PTR as u32);
                        self.asm.ldr_uimm(true, SGP3, SGP3, GC_OFF_FROM_BASE as u32);
                        self.asm.add_r_lsl(true, d, SGP3, d, 1);
                    } else {
                        let lbl_done = self.asm.new_label();
                        self.asm.cbz(false, d, lbl_done);
                        self.asm.ldr_uimm(true, SGP3, CTX_REG, OFF_STORE_PTR as u32);
                        self.asm.ldr_uimm(true, SGP3, SGP3, GC_OFF_FROM_BASE as u32);
                        self.asm.add_r_lsl(true, d, SGP3, d, 1);
                        self.asm.bind(lbl_done);
                    }
                }
                GcRefShape::Any => {
                    let lbl_done = self.asm.new_label();
                    if !non_null {
                        self.asm.cbz(false, d, lbl_done);
                    }
                    self.asm.tst_imm_low_bits(false, d, 1);
                    self.asm.b_cond(Cond::Ne, lbl_done);
                    self.asm.ldr_uimm(true, SGP3, CTX_REG, OFF_STORE_PTR as u32);
                    self.asm.ldr_uimm(true, SGP3, SGP3, GC_OFF_FROM_BASE as u32);
                    self.asm.add_r_lsl(true, d, SGP3, d, 1);
                    self.asm.bind(lbl_done);
                }
            },
            GcStorageKind::ExternRef => {
                let lbl_done = self.asm.new_label();
                let lbl_ext_i31 = self.asm.new_label();
                let lbl_host_ext = self.asm.new_label();
                if !non_null {
                    self.asm.cbz(false, d, lbl_done);
                }
                self.asm.tst_imm_low_bits(false, d, 1);
                self.asm.b_cond(Cond::Ne, lbl_ext_i31);
                self.asm.tst_imm_low_bits(false, d, 2);
                self.asm.b_cond(Cond::Ne, lbl_host_ext);
                self.asm.ldr_uimm(true, SGP3, CTX_REG, OFF_STORE_PTR as u32);
                self.asm.ldr_uimm(true, SGP3, SGP3, GC_OFF_FROM_BASE as u32);
                self.asm.add_r_lsl(true, d, SGP3, d, 1);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_ext_i31);
                self.asm.mov_imm64(SGP3, GC_EXT_I31_TAG_HI);
                self.asm.orr_r(true, d, d, SGP3);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_host_ext);
                self.asm.mov_imm64(SGP3, GC_HOST_EXTERN_TAG_HI);
                self.asm.orr_r(true, d, d, SGP3);
                self.asm.bind(lbl_done);
            }
            _ => unreachable!("non-compressed storage in emit_store_gc_decompress"),
        }
    }

    /// Compresses a 64-bit GC/Extern ABI word in `reg` (`reg != SGP3`) in place into its low 32
    /// bits for the 8 GiB-aligned shift-by-1 pointer cage. Uses `SGP3` as scratch.
    fn emit_store_gc_compress_in_place(
        &mut self,
        reg: Reg,
        storage: GcStorageKind,
        shape: GcRefShape,
    ) {
        debug_assert!(self.layout.is_store && storage.is_compressed_ref());
        debug_assert_ne!(reg, SGP3);
        match (storage, shape) {
            (GcStorageKind::GcRef, GcRefShape::I31Only) => {}
            (GcStorageKind::GcRef, GcRefShape::HeapOnly) => {
                self.asm.lsr_imm(true, reg, reg, 1);
            }
            (GcStorageKind::GcRef, GcRefShape::Any) | (GcStorageKind::ExternRef, _) => {
                let k = if storage == GcStorageKind::ExternRef {
                    2
                } else {
                    1
                };
                self.asm.lsr_imm(true, SGP3, reg, 1);
                self.asm.tst_imm_low_bits(false, reg, k);
                self.asm.csel(false, reg, reg, SGP3, Cond::Ne);
            }
            _ => unreachable!("non-compressed storage in emit_store_gc_compress_in_place"),
        }
    }

    /// Stores a GC struct/array field of `storage` kind from SSA `val` into `[base + off]`.
    /// Must NOT clobber `base` (caller passes `SGP2` or an allocatable GP reg; uses `SGP1`/`SGP3`/`SFP1`).
    fn emit_gc_storage_store(
        &mut self,
        base: Reg,
        off: i32,
        storage: GcStorageKind,
        shape: GcRefShape,
        val: Val,
    ) {
        match storage {
            GcStorageKind::I8 => {
                let vr = self.gp_read(val, SGP1);
                if (0..=4095).contains(&off) {
                    self.asm.strb_uimm(vr, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.strb_uimm(vr, SGP3, 0);
                }
            }
            GcStorageKind::I16 => {
                let vr = self.gp_read(val, SGP1);
                if (0..=8190).contains(&off) && (off & 1) == 0 {
                    self.asm.strh_uimm(vr, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.strh_uimm(vr, SGP3, 0);
                }
            }
            GcStorageKind::I32 => {
                let vr = self.gp_read(val, SGP1);
                emit_store_off(&mut self.asm, Ty::I32, Some(vr), None, base, off, SGP3);
            }
            GcStorageKind::GcRef | GcStorageKind::ExternRef if self.layout.is_store => {
                let vr = self.gp_read(val, SGP1);
                let store_reg = match (storage, shape) {
                    (GcStorageKind::GcRef, GcRefShape::I31Only) => vr,
                    (GcStorageKind::GcRef, GcRefShape::HeapOnly) => {
                        self.asm.lsr_imm(true, SGP1, vr, 1);
                        SGP1
                    }
                    (GcStorageKind::GcRef, GcRefShape::Any) | (GcStorageKind::ExternRef, _) => {
                        let k = if storage == GcStorageKind::ExternRef {
                            2
                        } else {
                            1
                        };
                        self.asm.lsr_imm(true, SGP3, vr, 1);
                        self.asm.tst_imm_low_bits(false, vr, k);
                        self.asm.csel(false, SGP1, vr, SGP3, Cond::Ne);
                        SGP1
                    }
                    _ => unreachable!(),
                };
                emit_store_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(store_reg),
                    None,
                    base,
                    off,
                    SGP3,
                );
            }
            GcStorageKind::I64
            | GcStorageKind::GcRef
            | GcStorageKind::ExternRef
            | GcStorageKind::OtherRef => {
                let vr = self.gp_read(val, SGP1);
                emit_store_off(&mut self.asm, Ty::I64, Some(vr), None, base, off, SGP3);
            }
            GcStorageKind::F32 => {
                let fx = self.fp_read(val, SFP1);
                emit_store_off(&mut self.asm, Ty::F32, None, Some(fx), base, off, SGP3);
            }
            GcStorageKind::F64 => {
                let fx = self.fp_read(val, SFP1);
                emit_store_off(&mut self.asm, Ty::F64, None, Some(fx), base, off, SGP3);
            }
            GcStorageKind::V128 => {
                let fx = self.fp_read(val, SFP1);
                emit_store_off(&mut self.asm, Ty::V128, None, Some(fx), base, off, SGP3);
            }
        }
    }

    /// Loads a GC struct/array field of `kind` from `[base + off]` into SSA result `r`.
    #[allow(clippy::too_many_arguments)]
    fn emit_gc_field_load(
        &mut self,
        r: Val,
        base: Reg,
        off: i32,
        kind: GcFieldLoadKind,
        storage: GcStorageKind,
        ref_shape: GcRefShape,
        non_null: bool,
    ) {
        match kind {
            GcFieldLoadKind::I8S => {
                let d = self.gp_write_reg(r);
                if (0..=4095).contains(&off) {
                    self.asm.ldrsb_uimm(false, d, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.ldrsb_uimm(false, d, SGP3, 0);
                }
                self.gp_commit(r, d);
            }
            GcFieldLoadKind::I8U => {
                let d = self.gp_write_reg(r);
                if (0..=4095).contains(&off) {
                    self.asm.ldrb_uimm(d, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.ldrb_uimm(d, SGP3, 0);
                }
                self.gp_commit(r, d);
            }
            GcFieldLoadKind::I16S => {
                let d = self.gp_write_reg(r);
                if (0..=8190).contains(&off) && (off & 1) == 0 {
                    self.asm.ldrsh_uimm(false, d, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.ldrsh_uimm(false, d, SGP3, 0);
                }
                self.gp_commit(r, d);
            }
            GcFieldLoadKind::I16U => {
                let d = self.gp_write_reg(r);
                if (0..=8190).contains(&off) && (off & 1) == 0 {
                    self.asm.ldrh_uimm(d, base, off as u32);
                } else {
                    self.asm.add_i32_checked(true, SGP3, base, off, SGP3);
                    self.asm.ldrh_uimm(d, SGP3, 0);
                }
                self.gp_commit(r, d);
            }
            GcFieldLoadKind::Val(ty) => {
                if ty.is_fp() {
                    let d = self.fp_write_reg(r);
                    emit_load_off(&mut self.asm, ty, None, Some(d), base, off, SGP3);
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    if self.layout.is_store && storage.is_compressed_ref() {
                        emit_load_off(&mut self.asm, Ty::I32, Some(d), None, base, off, SGP3);
                        self.emit_store_gc_decompress(d, storage, ref_shape, non_null);
                    } else {
                        emit_load_off(&mut self.asm, ty, Some(d), None, base, off, SGP3);
                    }
                    self.gp_commit(r, d);
                }
            }
        }
    }

    pub(super) fn emit_gc_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::GcNull | Op::ExternNull => {
                let r = res.unwrap();
                if !matches!(self.loc(r), A64Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.movz(true, d, 0, 0);
                    self.gp_commit(r, d);
                }
            }
            Op::GcConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), A64Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_imm64(d, u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::ExternConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), A64Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_imm64(d, GC_EXT_I31_TAG_HI | u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::RefEq(a, b) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SGP1);
                let br = self.gp_read(b, SGP2);
                self.asm.cmp_r(true, ar, br);
                let d = self.gp_write_reg(r);
                self.asm.cset(false, d, Cond::Eq);
                self.gp_commit(r, d);
            }
            Op::RefI31(x) => {
                let r = res.unwrap();
                let xr = self.gp_read(x, SGP1);
                let d = self.gp_write_reg(r);
                self.asm.lsl_imm(false, d, xr, 1);
                self.asm.orr_imm_low_bits(false, d, d, 1);
                self.gp_commit(r, d);
            }
            Op::I31GetS(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SGP1);
                self.emit_gc_null_check(vr);
                let d = self.gp_write_reg(r);
                self.asm.asr_imm(false, d, vr, 1);
                self.gp_commit(r, d);
            }
            Op::I31GetU(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SGP1);
                self.emit_gc_null_check(vr);
                let d = self.gp_write_reg(r);
                self.asm.lsr_imm(false, d, vr, 1);
                self.gp_commit(r, d);
            }
            Op::ExternConvertAny(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SGP2);
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_r(true, d, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_i31 = self.asm.new_label();
                self.asm.cbz(true, d, lbl_done);
                self.asm.tst_imm_low_bits(false, d, 1);
                self.asm.b_cond(Cond::Ne, lbl_i31);
                let tmp = if d == SGP1 { SGP2 } else { SGP1 };
                self.asm.ldr_uimm(false, tmp, d, 0);
                self.asm.and_imm_6_w(tmp, tmp);
                self.asm
                    .cmp_imm(false, tmp, GC_HDR_KIND_INTERNAL_EXTERN as u16);
                self.asm.b_cond(Cond::Ne, lbl_done);
                self.asm.ldr_uimm(true, d, d, 8);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_i31);
                self.asm.mov_imm64(tmp, GC_EXT_I31_TAG_HI);
                self.asm.orr_r(true, d, d, tmp);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::AnyConvertExtern(v) => {
                let r = res.unwrap();
                let gc_off = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("aarch64: AnyConvertExtern without GcCtxLayout")?
                    .gc_state_off;
                let vr = self.gp_read(v, SGP2);
                if vr != SGP2 {
                    self.asm.mov_r(true, SGP2, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_untag_i31 = self.asm.new_label();
                let lbl_box = self.asm.new_label();
                self.asm.cbz(true, SGP2, lbl_done);
                self.asm.lsr_imm(true, SGP1, SGP2, 32);
                self.asm.mov_imm32(SGP3, (GC_EXT_I31_TAG_HI >> 32) as u32);
                self.asm.cmp_r(false, SGP1, SGP3);
                self.asm.b_cond(Cond::Eq, lbl_untag_i31);
                self.asm.tst_imm_low_bits(true, SGP2, 3);
                self.asm.b_cond(Cond::Ne, lbl_box);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_PTR,
                        SGP3,
                    );
                    self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_FROM_BASE as u32);
                    self.asm.subs_r(true, SGP3, SGP2, SGP3);
                    self.asm.b_cond(Cond::Lo, lbl_box);
                    self.asm.ldr_uimm(true, SGP1, SGP1, GC_OFF_FROM_CAP as u32);
                    self.asm.cmp_r(true, SGP3, SGP1);
                    self.asm.b_cond(Cond::Lo, lbl_done);
                } else {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        gc_off + GC_OFF_FROM_BASE,
                        SGP3,
                    );
                    self.asm.subs_r(true, SGP3, SGP2, SGP3);
                    self.asm.b_cond(Cond::Lo, lbl_box);
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        gc_off + GC_OFF_FROM_CAP,
                        SGP1,
                    );
                    self.asm.cmp_r(true, SGP3, SGP1);
                    self.asm.b_cond(Cond::Lo, lbl_done);
                }
                self.asm.bind(lbl_box);
                self.emit_gc_alloc_fixed(16)?;
                self.asm
                    .mov_imm64(SGP1, u64::from(GC_HDR_KIND_INTERNAL_EXTERN));
                self.asm.str_uimm(true, SGP1, SGP2, 0);
                let forwarded = self.gp_read(v, SGP1);
                self.asm.str_uimm(true, forwarded, SGP2, 8);
                self.asm.b(lbl_done);

                self.asm.bind(lbl_untag_i31);
                self.asm.uxtw(SGP2, SGP2);

                self.asm.bind(lbl_done);
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
            }
            Op::StructNew { ty, fields } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (field_defs, total_bytes) = match &gt.composite {
                    GcCompositeInfo::Struct {
                        fields,
                        total_bytes,
                        ..
                    } => (fields.clone(), *total_bytes),
                    _ => return Err("aarch64: StructNew on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SGP2, gt, true);
                let fvals = self.ir.pool_slice(fields).to_vec();
                for (&fv, fd) in fvals.iter().zip(field_defs.iter()) {
                    self.emit_gc_storage_store(
                        SGP2,
                        fd.offset as i32,
                        fd.storage,
                        fd.ref_shape,
                        fv,
                    );
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::StructNewDefault(ty) => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let total_bytes = match gt.composite {
                    GcCompositeInfo::Struct { total_bytes, .. } => total_bytes,
                    _ => return Err("aarch64: StructNewDefault on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SGP2, gt, true);
                let zero_qwords = (total_bytes - 8) / 8;
                for q in 0..zero_qwords {
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(Reg::XZR),
                        None,
                        SGP2,
                        8 + (q as i32) * 8,
                        SGP3,
                    );
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::StructNewDesc { ty, desc, fields } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (field_defs, total_bytes) = match &gt.composite {
                    GcCompositeInfo::Struct {
                        fields,
                        has_descriptor: true,
                        total_bytes,
                        ..
                    } => (fields.clone(), *total_bytes),
                    _ => return Err("aarch64: StructNewDesc on non-described struct type".into()),
                };
                let dr = self.gp_read(desc, SGP1);
                self.emit_gc_null_check(dr);
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SGP2, gt, true);
                let dr2 = self.gp_read(desc, SGP1);
                if self.layout.is_store {
                    self.asm.lsr_imm(true, SGP1, dr2, 1);
                    self.asm.str_uimm(false, SGP1, SGP2, 8);
                } else {
                    self.asm.str_uimm(true, dr2, SGP2, 8);
                }
                let fvals = self.ir.pool_slice(fields).to_vec();
                for (&fv, fd) in fvals.iter().zip(field_defs.iter()) {
                    self.emit_gc_storage_store(
                        SGP2,
                        fd.offset as i32,
                        fd.storage,
                        fd.ref_shape,
                        fv,
                    );
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::StructNewDefaultDesc { ty, desc } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let total_bytes = match gt.composite {
                    GcCompositeInfo::Struct {
                        total_bytes,
                        has_descriptor: true,
                        ..
                    } => total_bytes,
                    _ => {
                        return Err(
                            "aarch64: StructNewDefaultDesc on non-described struct type".into()
                        );
                    }
                };
                let dr = self.gp_read(desc, SGP1);
                self.emit_gc_null_check(dr);
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SGP2, gt, true);
                let dr2 = self.gp_read(desc, SGP1);
                if self.layout.is_store {
                    self.asm.lsr_imm(true, SGP1, dr2, 1);
                    self.asm.str_uimm(false, SGP1, SGP2, 8);
                } else {
                    self.asm.str_uimm(true, dr2, SGP2, 8);
                }
                if self.layout.is_store {
                    self.asm.str_uimm(false, Reg::XZR, SGP2, 12);
                }
                let zero_qwords = (total_bytes - 16) / 8;
                for q in 0..zero_qwords {
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(Reg::XZR),
                        None,
                        SGP2,
                        16 + (q as i32) * 8,
                        SGP3,
                    );
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::RefGetDesc { ty: _, obj } => {
                let r = res.unwrap();
                let or = self.gp_read(obj, SGP2);
                self.emit_gc_null_check(or);
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.ldr_uimm(false, d, or, 8);
                    self.emit_store_gc_decompress(
                        d,
                        GcStorageKind::GcRef,
                        GcRefShape::HeapOnly,
                        true,
                    );
                } else {
                    self.asm.ldr_uimm(true, d, or, 8);
                }
                self.gp_commit(r, d);
            }
            Op::StructGet {
                obj,
                ty,
                field,
                kind,
            } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let fd = match &gt.composite {
                    GcCompositeInfo::Struct { fields, .. } => fields[field as usize],
                    _ => return Err("aarch64: StructGet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SGP2);
                self.emit_gc_null_check(or);
                self.emit_gc_field_load(
                    r,
                    or,
                    fd.offset as i32,
                    kind,
                    fd.storage,
                    fd.ref_shape,
                    fd.non_null,
                );
            }
            Op::StructSet {
                obj,
                ty,
                field,
                val,
            } => {
                let gt = self.module.gc_type(ty);
                let fd = match &gt.composite {
                    GcCompositeInfo::Struct { fields, .. } => fields[field as usize],
                    _ => return Err("aarch64: StructSet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SGP2);
                self.emit_gc_null_check(or);
                self.emit_gc_storage_store(or, fd.offset as i32, fd.storage, fd.ref_shape, val);
                if matches!(fd.storage, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(obj)
                    && !self.val_is_non_heap_ref(val)
                {
                    let vr = match self.loc(val) {
                        A64Loc::Gp(g) => Some(g),
                        _ => None,
                    };
                    self.emit_store_gc_write_barrier(or, vr, false);
                }
            }
            Op::ArrayNew { ty, init, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (elem, elem_ref_shape) = match gt.composite {
                    GcCompositeInfo::Array {
                        elem,
                        elem_ref_shape,
                        ..
                    } => (elem, elem_ref_shape),
                    _ => return Err("aarch64: ArrayNew on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                match elem {
                    GcStorageKind::F32 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Reg::X1), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SFP1);
                        self.asm.fmov_gp_from_fp(false, Reg::X2, fx);
                    }
                    GcStorageKind::F64 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Reg::X1), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SFP1);
                        self.asm.fmov_gp_from_fp(true, Reg::X2, fx);
                    }
                    GcStorageKind::V128 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Reg::X1), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SFP1);
                        self.asm.mov_16b(SFP1, fx);
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Reg::X1), len_ml, Ty::I32),
                            (
                                MoveLoc::Gp(Reg::X2),
                                MoveLoc::from(self.loc(init)),
                                self.ty(init),
                            ),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                        if self.layout.is_store && elem.is_compressed_ref() {
                            self.emit_store_gc_compress_in_place(Reg::X2, elem, elem_ref_shape);
                        }
                    }
                }
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::X0),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.emit_write_gc_header(Reg::X0, gt, false);
                self.asm.str_uimm(false, Reg::X1, Reg::X0, 4);
                self.asm.mov_imm32(Reg::X3, elem_sz);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Reg::X0 {
                    self.asm.mov_r(true, d, Reg::X0);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::ArrayNewDefault { ty, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNewDefault on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                emit_parallel_moves(&mut self.asm, &[(MoveLoc::Gp(Reg::X1), len_ml, Ty::I32)]);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::X0),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.emit_write_gc_header(Reg::X0, gt, false);
                self.asm.str_uimm(false, Reg::X1, Reg::X0, 4);
                if elem_sz == 16 {
                    self.asm.movi_zero_16b(SFP1);
                } else {
                    self.asm.movz(true, Reg::X2, 0, 0);
                }
                self.asm.mov_imm32(Reg::X3, elem_sz);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Reg::X0 {
                    self.asm.mov_r(true, d, Reg::X0);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::ArrayNewFixed { ty, elems } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (elem, elem_ref_shape) = match gt.composite {
                    GcCompositeInfo::Array {
                        elem,
                        elem_ref_shape,
                        ..
                    } => (elem, elem_ref_shape),
                    _ => return Err("aarch64: ArrayNewFixed on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let evals = self.ir.pool_slice(elems).to_vec();
                let byte_size = u32::try_from((8usize + evals.len() * (elem_sz as usize) + 7) & !7)
                    .map_err(|_| "aarch64: ArrayNewFixed byte size exceeds u32")?;
                self.emit_gc_alloc_fixed(byte_size)?;
                self.emit_write_gc_header(SGP2, gt, false);
                self.asm.mov_imm32(SGP1, evals.len() as u32);
                self.asm.str_uimm(false, SGP1, SGP2, 4);
                for (i, &ev) in evals.iter().enumerate() {
                    self.emit_gc_storage_store(
                        SGP2,
                        8 + (i as i32) * (elem_sz as i32),
                        elem,
                        elem_ref_shape,
                        ev,
                    );
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::ArrayNewData { ty, data, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNewData on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let drop_off = self
                    .layout
                    .data_dropped_off
                    .ok_or("aarch64: ArrayNewData missing data_dropped_off")?;
                let trap_oob = self.trap_label(TRAP_OOB);
                let lr = self.gp_read(len, SGP1);
                self.asm.uxtw(SGP2, lr);
                if elem_sz > 1 {
                    self.asm
                        .lsl_imm(true, SGP2, SGP2, elem_sz.trailing_zeros() as u8);
                }
                let sr = self.gp_read(src, SGP1);
                self.asm.uxtw(SGP1, sr);
                self.asm.adds_r(true, SGP2, SGP2, SGP1);
                self.asm.b_cond(Cond::Hs, trap_oob);
                let lbl_not_dropped = self.asm.new_label();
                let lbl_cmp_seg = self.asm.new_label();
                self.asm
                    .add_i32_checked(true, SGP3, CTX_REG, drop_off + data as i32, SGP3);
                self.asm.ldrb_uimm(SGP1, SGP3, 0);
                self.asm.cbz(false, SGP1, lbl_not_dropped);
                self.asm.movz(true, SGP1, 0, 0);
                self.asm.b(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm.adr_reloc(
                    SGP1,
                    A64RelocTarget::Rodata(self.layout.passive_data_table_off),
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(SGP1),
                    None,
                    SGP1,
                    (data as i32) * 8 + 4,
                    SGP3,
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_r(true, SGP2, SGP1);
                self.asm.b_cond(Cond::Hi, trap_oob);

                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::X0),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.emit_write_gc_header(Reg::X0, gt, false);
                self.asm.str_uimm(false, Reg::X3, Reg::X0, 4);
                self.asm.movz(false, Reg::X1, 0, 0); // dst_elem_off = 0
                self.asm
                    .mov_imm64(Reg::X4, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
                let d = self.gp_write_reg(r);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(d),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::ArrayNewElem { ty, elem, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size_for(self.layout.is_store),
                    _ => return Err("aarch64: ArrayNewElem on non-array type".into()),
                };
                let gc_elem_desc_ro = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("aarch64: ArrayNewElem missing GcCtxLayout")?
                    .gc_elem_desc_ro_off;
                let drop_off = self
                    .layout
                    .elem_dropped_off
                    .ok_or("aarch64: ArrayNewElem missing elem_dropped_off")?;
                let trap_oob = self.trap_label(TRAP_OOB);
                let lr = self.gp_read(len, SGP1);
                self.asm.uxtw(SGP2, lr);
                let sr = self.gp_read(src, SGP1);
                self.asm.uxtw(SGP1, sr);
                self.asm.add_r(true, SGP2, SGP2, SGP1);
                let lbl_not_dropped = self.asm.new_label();
                let lbl_cmp_seg = self.asm.new_label();
                self.asm
                    .add_i32_checked(true, SGP3, CTX_REG, drop_off + elem as i32, SGP3);
                self.asm.ldrb_uimm(SGP1, SGP3, 0);
                self.asm.cbz(false, SGP1, lbl_not_dropped);
                self.asm.movz(true, SGP1, 0, 0);
                self.asm.b(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm
                    .adr_reloc(SGP1, A64RelocTarget::Rodata(gc_elem_desc_ro));
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(SGP1),
                    None,
                    SGP1,
                    (elem as i32) * 16 + 4,
                    SGP3,
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_r(true, SGP2, SGP1);
                self.asm.b_cond(Cond::Hi, trap_oob);

                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::X0),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.emit_write_gc_header(Reg::X0, gt, false);
                self.asm.str_uimm(false, Reg::X3, Reg::X0, 4);
                self.asm.movz(false, Reg::X1, 0, 0);
                self.asm.mov_imm32(Reg::X4, elem);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
                let d = self.gp_write_reg(r);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(d),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.gp_commit(r, d);
                self.mark_young(r);
            }
            Op::ArrayGet {
                arr,
                idx,
                ty,
                kind,
                checked,
            } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let (elem, elem_non_null, elem_ref_shape) = match gt.composite {
                    GcCompositeInfo::Array {
                        elem,
                        elem_non_null,
                        elem_ref_shape,
                        ..
                    } => (elem, elem_non_null, elem_ref_shape),
                    _ => return Err("aarch64: ArrayGet on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let ar = self.gp_read(arr, SGP2);
                if !checked {
                    self.emit_gc_null_check(ar);
                }
                let ir = self.gp_read(idx, SGP1);
                if !checked {
                    let trap_oob = self.trap_label(TRAP_OOB);
                    self.asm.ldr_uimm(false, SGP3, ar, 4);
                    self.asm.cmp_r(false, ir, SGP3);
                    self.asm.b_cond(Cond::Hs, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.uxtw(SGP1, ir);
                if elem_sz > 1 {
                    self.asm
                        .lsl_imm(true, SGP1, SGP1, elem_sz.trailing_zeros() as u8);
                }
                self.asm.add_imm(true, SGP1, SGP1, 8);
                self.asm.add_r(true, SGP2, ar, SGP1);
                self.emit_gc_field_load(r, SGP2, 0, kind, elem, elem_ref_shape, elem_non_null);
            }
            Op::ArraySet {
                arr,
                idx,
                val,
                ty,
                checked,
            } => {
                let gt = self.module.gc_type(ty);
                let (elem, elem_ref_shape) = match gt.composite {
                    GcCompositeInfo::Array {
                        elem,
                        elem_ref_shape,
                        ..
                    } => (elem, elem_ref_shape),
                    _ => return Err("aarch64: ArraySet on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let ar = self.gp_read(arr, SGP2);
                if !checked {
                    self.emit_gc_null_check(ar);
                }
                let ir = self.gp_read(idx, SGP1);
                if !checked {
                    let trap_oob = self.trap_label(TRAP_OOB);
                    self.asm.ldr_uimm(false, SGP3, ar, 4);
                    self.asm.cmp_r(false, ir, SGP3);
                    self.asm.b_cond(Cond::Hs, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.uxtw(SGP1, ir);
                if elem_sz > 1 {
                    self.asm
                        .lsl_imm(true, SGP1, SGP1, elem_sz.trailing_zeros() as u8);
                }
                self.asm.add_imm(true, SGP1, SGP1, 8);
                self.asm.add_r(true, SGP2, ar, SGP1);
                self.emit_gc_storage_store(SGP2, 0, elem, elem_ref_shape, val);
                if self.layout.is_store
                    && matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(arr)
                    && !self.val_is_non_heap_ref(val)
                {
                    let ar_wb = self.gp_read(arr, SGP2);
                    let vr = match self.loc(val) {
                        A64Loc::Gp(g) => Some(g),
                        _ => None,
                    };
                    self.emit_store_gc_write_barrier(ar_wb, vr, false);
                }
            }
            Op::ArrayLen(arr) => {
                let r = res.unwrap();
                let ar = self.gp_read(arr, SGP2);
                self.emit_gc_null_check(ar);
                let d = self.gp_write_reg(r);
                self.asm.ldr_uimm(false, d, ar, 4);
                self.gp_commit(r, d);
            }
            Op::ArrayFill {
                ty,
                arr,
                dst,
                val,
                len,
            } => {
                let gt = self.module.gc_type(ty);
                let (elem, elem_ref_shape) = match gt.composite {
                    GcCompositeInfo::Array {
                        elem,
                        elem_ref_shape,
                        ..
                    } => (elem, elem_ref_shape),
                    _ => return Err("aarch64: ArrayFill on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                match elem {
                    GcStorageKind::F32 | GcStorageKind::F64 | GcStorageKind::V128 => {
                        let moves = [
                            (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                        let fx = self.fp_read(val, SFP1);
                        match elem {
                            GcStorageKind::F32 => self.asm.fmov_gp_from_fp(false, Reg::X2, fx),
                            GcStorageKind::F64 => self.asm.fmov_gp_from_fp(true, Reg::X2, fx),
                            GcStorageKind::V128 => self.asm.mov_16b(SFP1, fx),
                            _ => unreachable!(),
                        }
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (
                                MoveLoc::Gp(Reg::X2),
                                MoveLoc::from(self.loc(val)),
                                self.ty(val),
                            ),
                            (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                    }
                }
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(arr)
                    && !self.val_is_non_heap_ref(val)
                {
                    self.emit_store_gc_write_barrier(Reg::X0, Some(Reg::X2), true);
                }
                if self.layout.is_store && elem.is_compressed_ref() {
                    self.emit_store_gc_compress_in_place(Reg::X2, elem, elem_ref_shape);
                }
                self.asm.mov_imm32(Reg::X4, elem_sz);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::ArrayCopy {
                dst_ty,
                dst,
                dst_off,
                src,
                src_off,
                len,
                ..
            } => {
                let gt = self.module.gc_type(dst_ty);
                let (elem, elem_sz) = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => {
                        (elem, elem.byte_size_for(self.layout.is_store))
                    }
                    _ => return Err("aarch64: ArrayCopy on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(dst)), Ty::I64),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(dst_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(src)), Ty::I64),
                    (
                        MoveLoc::Gp(Reg::X3),
                        MoveLoc::from(self.loc(src_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Reg::X4), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(dst)
                {
                    self.emit_store_gc_write_barrier(Reg::X0, None, true);
                }
                self.asm.mov_imm32(Reg::X5, elem_sz);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::ArrayInitData {
                ty,
                data,
                arr,
                dst,
                src,
                len,
            } => {
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size_for(self.layout.is_store),
                    _ => return Err("aarch64: ArrayInitData on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm
                    .mov_imm64(Reg::X4, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::ArrayInitElem {
                ty,
                elem,
                arr,
                dst,
                src,
                len,
            } => {
                let elem_storage = match self.module.gc_type(ty).composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayInitElem on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Reg::X0), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Reg::X2), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Reg::X3), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(
                    elem_storage,
                    GcStorageKind::GcRef | GcStorageKind::ExternRef
                ) && !self.is_known_young(arr)
                {
                    self.emit_store_gc_write_barrier(Reg::X0, None, true);
                }
                self.asm.mov_imm32(Reg::X4, elem);
                self.asm
                    .bl_reloc(A64RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
            }
            Op::RefTest {
                val,
                heap,
                nullable,
            } => {
                let r = res.unwrap();
                let lbl_true = self.asm.new_label();
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                let vr = self.gp_read(val, SGP2);
                if self.needs_gc_null_check() {
                    self.asm
                        .cbz(true, vr, if nullable { lbl_true } else { lbl_false });
                }
                self.emit_gc_nonnull_matches_target(vr, heap, lbl_false)?;
                self.asm.bind(lbl_true);
                let d = self.gp_write_reg(r);
                self.asm.movz(false, d, 1, 0);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_false);
                self.asm.movz(false, d, 0, 0);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::RefCast {
                val,
                heap,
                nullable,
            } => {
                let r = res.unwrap();
                let trap = self.trap_label(TRAP_INDIRECT_CALL);
                let lbl_ok = self.asm.new_label();
                let needs_null_check = self.needs_gc_null_check();
                let null_target = if nullable { lbl_ok } else { trap };
                match (self.loc(val), self.loc(r)) {
                    (A64Loc::Gp(g), _) => {
                        if needs_null_check {
                            self.asm.cbz(true, g, null_target);
                        }
                        self.emit_gc_nonnull_matches_target(g, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        let d = self.gp_write_reg(r);
                        if d != g {
                            self.asm.mov_r(true, d, g);
                        }
                        self.gp_commit(r, d);
                    }
                    (_, A64Loc::Gp(dg)) => {
                        let vr = self.gp_read(val, dg);
                        if vr != dg {
                            self.asm.mov_r(true, dg, vr);
                        }
                        if needs_null_check {
                            self.asm.cbz(true, dg, null_target);
                        }
                        self.emit_gc_nonnull_matches_target(dg, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        self.gp_commit(r, dg);
                    }
                    _ => {
                        let vr = self.gp_read(val, SGP2);
                        if needs_null_check {
                            self.asm.cbz(true, vr, null_target);
                        }
                        self.emit_gc_nonnull_matches_target(vr, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        if self.loc(val) != self.loc(r) {
                            let vr2 = self.gp_read(val, SGP1);
                            self.gp_commit(r, vr2);
                        }
                    }
                }
                self.propagate_young(r, val);
            }
            Op::RefTestDescEq {
                val,
                desc,
                nullable,
                heap,
            } => {
                let r = res.unwrap();
                let trap = self.trap_label(TRAP_INDIRECT_CALL);
                let dr = self.gp_read(desc, SGP1);
                self.asm.cbz(true, dr, trap);
                let lbl_true = self.asm.new_label();
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                let vr = self.gp_read(val, SGP2);
                self.asm
                    .cbz(true, vr, if nullable { lbl_true } else { lbl_false });
                self.emit_gc_nonnull_matches_target(vr, heap, lbl_false)?;
                let vr2 = self.gp_read(val, SGP2);
                self.asm.ldr_uimm(!self.layout.is_store, SGP2, vr2, 8);
                let dr2 = self.gp_read(desc, SGP1);
                if self.layout.is_store {
                    self.asm.lsr_imm(true, SGP1, dr2, 1);
                    self.asm.cmp_r(false, SGP2, SGP1);
                } else {
                    self.asm.cmp_r(true, SGP2, dr2);
                }
                self.asm.b_cond(Cond::Ne, lbl_false);
                self.asm.bind(lbl_true);
                let d = self.gp_write_reg(r);
                self.asm.movz(false, d, 1, 0);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_false);
                self.asm.movz(false, d, 0, 0);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::RefCastDescEq {
                val,
                desc,
                nullable,
                heap,
            } => {
                let r = res.unwrap();
                let trap = self.trap_label(TRAP_INDIRECT_CALL);
                let lbl_ok = self.asm.new_label();
                let dr = self.gp_read(desc, SGP1);
                self.asm.cbz(true, dr, trap);
                let vr = self.gp_read(val, SGP2);
                self.asm.cbz(true, vr, if nullable { lbl_ok } else { trap });
                self.emit_gc_nonnull_matches_target(vr, heap, trap)?;
                let vr2 = self.gp_read(val, SGP2);
                self.asm.ldr_uimm(!self.layout.is_store, SGP2, vr2, 8);
                let dr2 = self.gp_read(desc, SGP1);
                if self.layout.is_store {
                    self.asm.lsr_imm(true, SGP1, dr2, 1);
                    self.asm.cmp_r(false, SGP2, SGP1);
                } else {
                    self.asm.cmp_r(true, SGP2, dr2);
                }
                self.asm.b_cond(Cond::Ne, trap);
                self.asm.bind(lbl_ok);
                match (self.loc(val), self.loc(r)) {
                    (A64Loc::Gp(g), _) => {
                        let d = self.gp_write_reg(r);
                        if d != g {
                            self.asm.mov_r(true, d, g);
                        }
                        self.gp_commit(r, d);
                    }
                    (_, A64Loc::Gp(dg)) => {
                        let vr3 = self.gp_read(val, dg);
                        if vr3 != dg {
                            self.asm.mov_r(true, dg, vr3);
                        }
                        self.gp_commit(r, dg);
                    }
                    _ => {
                        if self.loc(val) != self.loc(r) {
                            let vr3 = self.gp_read(val, SGP1);
                            self.gp_commit(r, vr3);
                        }
                    }
                }
                self.propagate_young(r, val);
            }
            _ => unreachable!("expected gc IR op"),
        }
        Ok(())
    }
}

/// Returns the checked operand and whether continuing proves it non-null.
fn gc_null_check_input(op: Op) -> Option<(Val, bool)> {
    Some(match op {
        Op::StructGet { obj, .. } | Op::StructSet { obj, .. } | Op::RefGetDesc { obj, .. } => {
            (obj, true)
        }
        Op::StructNewDesc { desc, .. } | Op::StructNewDefaultDesc { desc, .. } => (desc, true),
        Op::ArrayGet { arr, .. } | Op::ArraySet { arr, .. } | Op::ArrayLen(arr) => (arr, true),
        Op::I31GetS(v) | Op::I31GetU(v) => (v, true),
        Op::RefCast { val, nullable, .. } => (val, !nullable),
        Op::RefTest { val, .. } => (val, false),
        _ => return None,
    })
}

/// Records the GC null checks that can be skipped, by block and instruction index.
pub(super) fn elided_gc_null_checks(
    ir: &IrFunc,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Result<Vec<Vec<u32>>, String> {
    if !ir.uses_gc {
        return Ok(Vec::new());
    }

    let bit = |v: Val| (v.0 as usize / 64, 1u64 << (v.0 % 64));
    let is_known = |known: &[u64], v| {
        let (word, mask) = bit(v);
        known[word] & mask != 0
    };
    let mut always_nonnull = vec![0u64; ir.val_tys.len().div_ceil(64)];
    if let Some(fty) = module.func_type(ir.func_index) {
        for (&pv, &vt) in ir.params.iter().zip(fty.params.iter()) {
            if matches!(vt, wtime_types::ValType::Ref(rt) if !rt.nullable) {
                let (word, mask) = bit(pv);
                always_nonnull[word] |= mask;
            }
        }
    }
    let mut has_null_checks = false;
    for inst in ir.blocks.iter().flat_map(|bb| &bb.insts) {
        has_null_checks |= gc_null_check_input(inst.op).is_some();
        if let Some(res) = inst.res {
            let def_nonnull = match inst.op {
                Op::FuncRef(_)
                | Op::GcConstI31(_)
                | Op::ExternConstI31(_)
                | Op::RefI31(_)
                | Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::RefGetDesc { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::RefCast {
                    nullable: false, ..
                }
                | Op::RefCastDescEq {
                    nullable: false, ..
                } => true,
                Op::StructGet { ty, field, .. } => matches!(
                    &module.gc_type(ty).composite,
                    GcCompositeInfo::Struct { fields, .. }
                    if fields.get(field as usize).is_some_and(|sf| sf.non_null)
                ),
                Op::ArrayGet { ty, .. } => matches!(
                    module.gc_type(ty).composite,
                    GcCompositeInfo::Array {
                        elem_non_null: true,
                        ..
                    }
                ),
                _ => false,
            };
            if def_nonnull {
                let (word, mask) = bit(res);
                always_nonnull[word] |= mask;
            }
        }
    }

    if !has_null_checks {
        return Ok(Vec::new());
    }

    let dom = CfgDom::compute_with_budget(ir, budget)?;
    enum Visit {
        Enter(u32),
        Exit(usize),
    }
    // SSA definitions dominate their uses. Additional facts from successful checks
    // are scoped to the current block and its dominator subtree.
    let mut known = always_nonnull;
    let mut trail = Vec::new();
    let mark = |known: &mut [u64], trail: &mut Vec<Val>, v| {
        let (word, mask) = bit(v);
        if known[word] & mask == 0 {
            known[word] |= mask;
            trail.push(v);
        }
    };
    let mut elided = vec![Vec::new(); ir.blocks.len()];
    let mut work = vec![Visit::Enter(0)];
    while let Some(visit) = work.pop() {
        let bid = match visit {
            Visit::Enter(bid) => bid,
            Visit::Exit(checkpoint) => {
                for v in trail.drain(checkpoint..) {
                    let (word, mask) = bit(v);
                    known[word] &= !mask;
                }
                continue;
            }
        };
        let bb = &ir.blocks[bid as usize];
        work.push(Visit::Exit(trail.len()));

        if bid != 0
            && let [pred] = dom.preds(bid)
        {
            let args = match ir.blocks[*pred as usize].term {
                Term::Jump { args, .. } => args,
                Term::CmpBranch {
                    kind,
                    a,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                    ..
                } if then_bb != else_bb => {
                    // `ref.as_non_null` lowers to an I64 comparison with zero.
                    let taken = then_bb.0 == bid;
                    if matches!(kind, CmpBranchKind::I64Imm(CmpOp::Ne, 0)) && taken
                        || matches!(kind, CmpBranchKind::I64Imm(CmpOp::Eq, 0)) && !taken
                    {
                        mark(&mut known, &mut trail, a);
                    }
                    if taken { then_args } else { else_args }
                }
                Term::BranchIf {
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                    ..
                } if then_bb != else_bb => {
                    if then_bb.0 == bid {
                        then_args
                    } else {
                        else_args
                    }
                }
                _ => ValRange::EMPTY,
            };
            for (&param, &arg) in bb.params.iter().zip(ir.pool_slice(args)) {
                if is_known(&known, arg) {
                    mark(&mut known, &mut trail, param);
                }
            }
        }

        for (ii, inst) in bb.insts.iter().enumerate() {
            let Some((v, proves_nonnull)) = gc_null_check_input(inst.op) else {
                match inst.op {
                    Op::Copy(v) => {
                        if let Some(res) = inst.res
                            && is_known(&known, v)
                        {
                            mark(&mut known, &mut trail, res);
                        }
                    }
                    Op::Trap(_) => break,
                    _ => {}
                }
                continue;
            };
            if is_known(&known, v) {
                elided[bid as usize].push(ii as u32);
                if matches!(inst.op, Op::RefCast { nullable: true, .. }) {
                    mark(&mut known, &mut trail, inst.res.unwrap());
                }
            } else if proves_nonnull {
                mark(&mut known, &mut trail, v);
            }
        }
        work.extend(dom.dom_children(bid).iter().copied().map(Visit::Enter));
    }
    Ok(elided)
}

/// Returns the fixed 8-byte-aligned allocation size for a foldable fixed GC allocation op.
fn fixed_gc_alloc_bytes(op: Op, module: &X64Module) -> Option<u32> {
    match op {
        Op::StructNew { ty, .. } | Op::StructNewDefault(ty) => match module.gc_type(ty).composite {
            GcCompositeInfo::Struct { total_bytes, .. } => Some(total_bytes),
            _ => None,
        },
        Op::ArrayNewFixed { ty, elems } => match module.gc_type(ty).composite {
            GcCompositeInfo::Array { elem, .. } => {
                let sz = (8usize
                    + (elems.len as usize)
                        * (elem.byte_size_for(module.compressed_gc_refs) as usize)
                    + 7)
                    & !7;
                u32::try_from(sz).ok()
            }
            _ => None,
        },
        _ => None,
    }
}

fn constant_array_bytes(len: A64Loc, elem_bytes: u32) -> Option<u32> {
    let A64Loc::Remat(A64RematConst::I32(n)) = len else {
        return None;
    };
    let bytes = (n as u32).checked_mul(elem_bytes)?.checked_add(15)? & !7;
    (bytes <= 65536).then_some(bytes)
}

/// Count only unbatched fixed sites. SCC membership protects all loop body
/// blocks, including latches and conditionals without a loop-header marker.
pub(super) fn outline_fixed_alloc_blocks(
    ir: &IrFunc,
    alloc: &A64AllocResult,
    layout: &CtxLayout,
    module: &X64Module,
    batches: &[Vec<GcAllocBatchAction>],
) -> Vec<bool> {
    if !layout.is_store || !ir.uses_gc {
        return Vec::new();
    }
    if module.is_squid_cold(ir.func_index - module.imports.len()) {
        return vec![true; ir.blocks.len()];
    }

    if !alloc.optimize_for_size && alloc.safepoints.len() < MIN_NON_LOOP_FIXED_SITES {
        return Vec::new();
    }
    let edges: Vec<_> = ir
        .blocks
        .iter()
        .map(|b| {
            let mut edges = Vec::new();
            b.term
                .for_each_succ(&ir.br_tables, |s| edges.push(s.0 as usize));
            edges
        })
        .collect();
    let Some((cyclic, _)) = crate::x64::opt::try_call_graph_sccs_from_edges(&edges) else {
        return Vec::new();
    };
    let fixed = |inst: &Inst| match inst.op {
        Op::AnyConvertExtern(_) => true,
        Op::ArrayNew { ty, len, .. }
        | Op::ArrayNewDefault { ty, len }
        | Op::ArrayNewData { ty, len, .. }
        | Op::ArrayNewElem { ty, len, .. } => {
            matches!(module.gc_type(ty).composite, GcCompositeInfo::Array { elem, .. }
                if constant_array_bytes(alloc.locs[len.0 as usize], elem.byte_size_for(module.compressed_gc_refs)).is_some())
        }
        op => fixed_gc_alloc_bytes(op, module).is_some(),
    };
    if !alloc.optimize_for_size
        && alloc
            .block_order
            .iter()
            .copied()
            .filter(|&b| !cyclic[b as usize])
            .flat_map(|b| {
                let bb_batches = batches.get(b as usize).map(Vec::as_slice).unwrap_or(&[]);
                ir.blocks[b as usize]
                    .insts
                    .iter()
                    .enumerate()
                    .filter(move |(ii, _)| {
                        bb_batches
                            .get(*ii)
                            .copied()
                            .unwrap_or(GcAllocBatchAction::Normal)
                            == GcAllocBatchAction::Normal
                    })
                    .map(|(_, inst)| inst)
            })
            .filter(|i| fixed(i))
            .take(MIN_NON_LOOP_FIXED_SITES)
            .count()
            < MIN_NON_LOOP_FIXED_SITES
    {
        return Vec::new();
    }
    cyclic.into_iter().map(|c| !c).collect()
}

/// Precomputes bump-pointer allocation folding batches within one basic block: consecutive
/// fixed GC allocations separated only by pure (trap-free, side-effect-free) instructions and
/// totaling `<= 1024` bytes share a single `alloc_ptr + total <= alloc_limit` check, collect
/// safepoint, and bump-pointer store. Subsequent objects in the batch derive their pointers via
/// a single `add x17, anchor_reg, #delta` from an earlier live in-register object in the batch
/// (zero memory traffic), or fall back to `gc_alloc_ptr - tail_offset` (zero stores).
pub(super) fn compute_gc_alloc_batches(
    bb: &crate::x64::ir::Block,
    bid: u32,
    module: &X64Module,
    alloc: &A64AllocResult,
) -> Vec<GcAllocBatchAction> {
    const MAX_FOLDED_ALLOC_BYTES: u32 = 1024;
    let n = bb.insts.len();
    if n < 2 {
        return Vec::new();
    }
    let mut actions: Vec<GcAllocBatchAction> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let Some(first_sz) = fixed_gc_alloc_bytes(bb.insts[i].op, module) else {
            i += 1;
            continue;
        };
        if first_sz == 0 || first_sz > MAX_FOLDED_ALLOC_BYTES {
            i += 1;
            continue;
        }
        let mut total = first_sz;
        let mut batch: Vec<(usize, u32)> = vec![(i, 0)];
        let mut j = i + 1;
        while j < n {
            if let Some(sz) = fixed_gc_alloc_bytes(bb.insts[j].op, module) {
                if sz > 0 && total.saturating_add(sz) <= MAX_FOLDED_ALLOC_BYTES {
                    batch.push((j, total));
                    total += sz;
                    j += 1;
                    continue;
                }
                break;
            }
            if bb.insts[j].op.has_side_effect() || matches!(bb.insts[j].op, Op::MemByteSum { .. }) {
                break;
            }
            j += 1;
        }
        if batch.len() >= 2 {
            if actions.is_empty() {
                actions.resize(n, GcAllocBatchAction::Normal);
            }
            actions[i] = GcAllocBatchAction::ReserveAndAlloc(total);
            let last_idx = batch.last().unwrap().0;
            for m in 1..batch.len() {
                let (idx_m, off_m) = batch[m];
                let tail_offset = total - off_m;
                let sp_m = alloc.safepoint_for(bid, idx_m as u32);
                let mut anchor: Option<(Reg, u32)> = None;
                if let Some(sp) = sp_m {
                    for &(idx_p, off_p) in batch[..m].iter().rev() {
                        let Some(anchor_val) = bb.insts[idx_p].res else {
                            continue;
                        };
                        let A64Loc::Gp(anchor_reg) = alloc.locs[anchor_val.0 as usize] else {
                            continue;
                        };
                        let anchor_live = ((19..=23).contains(&anchor_reg.0)
                            && (sp.live_callee_mask & (1u8 << (anchor_reg.0 - 19))) != 0)
                            || sp.gc_regs.contains(&anchor_reg);
                        if !anchor_live {
                            continue;
                        }
                        let clobbered = bb.insts[idx_p + 1..idx_m].iter().any(|mid| {
                            mid.res.is_some_and(|rv| {
                                matches!(alloc.locs[rv.0 as usize], A64Loc::Gp(g) if g == anchor_reg)
                            })
                        });
                        if !clobbered {
                            let delta = off_m - off_p;
                            if delta < 4096 {
                                anchor = Some((anchor_reg, delta));
                                break;
                            }
                        }
                    }
                }
                actions[idx_m] = GcAllocBatchAction::PreReserved {
                    tail_offset,
                    anchor,
                };
            }
            i = last_idx + 1;
        } else {
            i += 1;
        }
    }
    actions
}
