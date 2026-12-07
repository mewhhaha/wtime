//! GC instructions, allocation planning, and safepoints.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2};
use crate::x64::asm::{Cond, Gp, Label, Mem, RelocTarget};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, GcFieldLoadKind, GcHeapTarget, IrFunc, Op, Term, Ty, Val, ValRange,
};
use crate::x64::module::{
    GC_DISPLAY_LEN, GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN,
    GC_HDR_KIND_STRUCT, GC_HOST_EXTERN_TAG_HI, GcCompositeInfo, GcRefShape, GcStorageKind,
    X64Module,
};
use crate::x64::regalloc::{AllocResult, Loc, RematConst};
use crate::x64::{
    HELPER_GC_ARRAY_COPY, HELPER_GC_ARRAY_FILL, HELPER_GC_ARRAY_FILL_RAW,
    HELPER_GC_ARRAY_INIT_DATA, HELPER_GC_ARRAY_INIT_ELEM, OFF_SCRATCH_TMP, OFF_STORE_CANON_MAP,
    OFF_STORE_PTR, STORE_OFF_TYPE_DESCS_PTR, gc_rt,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SharedGcKey {
    pub(super) spill_gc_regs: Vec<Gp>,
    pub(super) spill_ext_regs: Vec<Gp>,
    pub(super) gc_slots: Vec<i32>,
    pub(super) ext_slots: Vec<i32>,
    pub(super) live_callee_mask: u8,
}

pub(super) fn store_gc_key(plan: &crate::x64::regalloc::SafepointPlan) -> SharedGcKey {
    let mut spill_gc_regs = Vec::new();
    let mut spill_ext_regs = Vec::new();
    let mut live_callee_mask = 0u8;
    for &g in &plan.gc_regs {
        if let Some(bit) = Lower::callee_gp_bit(g) {
            live_callee_mask |= bit;
        } else {
            spill_gc_regs.push(g);
        }
    }
    for &g in &plan.ext_regs {
        if let Some(bit) = Lower::callee_gp_bit(g) {
            live_callee_mask |= bit;
        } else {
            spill_ext_regs.push(g);
        }
    }
    SharedGcKey {
        spill_gc_regs,
        spill_ext_regs,
        gc_slots: plan.gc_slots.clone(),
        ext_slots: plan.ext_slots.clone(),
        live_callee_mask,
    }
}

pub(super) const MIN_NON_LOOP_FIXED_SITES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GcAllocBatchAction {
    /// Standard individual bump-pointer check + cold GC stub.
    Normal,
    /// First allocation in a folded batch: reserve and commit `total_bytes` in one
    /// check/stub/store, returning `batch_base` for this first object.
    ReserveAndAlloc(u32),
    /// Subsequent allocation in a folded batch whose space was already committed by the
    /// leading `ReserveAndAlloc`. When `anchor` is `Some((reg, delta))`, `reg` holds an
    /// earlier live object from the same batch so `new_obj = lea [reg + delta]` with zero
    /// memory traffic; otherwise `new_obj = gc_alloc_ptr - tail_offset` with zero stores.
    PreReserved {
        tail_offset: u32,
        anchor: Option<(Gp, u32)>,
    },
}

#[derive(Clone, Copy)]
pub(super) enum ColdGcAllocKind {
    FixedStore(i32),
    FixedStandalone(u32),
    DynStore,
    DynStandalone,
}

#[derive(Clone, Copy)]
pub(super) struct ColdGcAllocStub {
    pub(super) slow_lbl: Label,
    pub(super) ret_lbl: Label,
    pub(super) bb: u32,
    pub(super) inst: u32,
    pub(super) kind: ColdGcAllocKind,
}

impl<'a> Lower<'a> {
    #[inline]
    pub(super) fn is_known_nonnull(&self, v: Val) -> bool {
        let idx = v.0 as usize;
        self.global_nonnull.get(idx).copied().unwrap_or(false)
            || self.known_nonnull.get(idx).copied().unwrap_or(false)
    }

    #[inline]
    pub(super) fn mark_known_nonnull(&mut self, v: Val) {
        let idx = v.0 as usize;
        if self.global_nonnull.get(idx).copied().unwrap_or(false) {
            return;
        }
        if let Some(slot) = self.known_nonnull.get_mut(idx)
            && !*slot
        {
            *slot = true;
            self.nonnull_trail.push(v.0);
        }
    }

    #[inline]
    pub(super) fn clear_known_nonnull(&mut self) {
        for idx in self.nonnull_trail.drain(..) {
            self.known_nonnull[idx as usize] = false;
        }
    }

    #[inline]
    fn is_known_young(&self, v: Val) -> bool {
        self.known_young.get(v.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    fn mark_known_young(&mut self, v: Val) {
        if let Some(slot) = self.known_young.get_mut(v.0 as usize)
            && !*slot
        {
            *slot = true;
            self.young_trail.push(v.0);
        }
    }

    #[inline]
    pub(super) fn clear_known_young(&mut self) {
        for idx in self.young_trail.drain(..) {
            self.known_young[idx as usize] = false;
        }
    }

    #[inline]
    fn val_needs_write_barrier(&self, v: Val) -> bool {
        if matches!(
            self.loc(v),
            Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
        ) {
            return false;
        }
        !self.val_is_i31.get(v.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    pub(super) fn frame_caller_ret_off(&self) -> u32 {
        (self.frame_size as u32) + (self.used_callee_gp.len() as u32) * 8
    }

    #[inline]
    pub(super) const fn callee_gp_bit(g: Gp) -> Option<u8> {
        match g {
            Gp::Rbx => Some(1 << 0),
            Gp::Rbp => Some(1 << 1),
            Gp::R12 => Some(1 << 2),
            Gp::R13 => Some(1 << 3),
            Gp::R14 => Some(1 << 4),
            _ => None,
        }
    }

    #[inline]
    pub(super) const fn callee_gp_rank(g: Gp) -> u8 {
        match g {
            Gp::Rbx => 0,
            Gp::Rbp => 1,
            Gp::R12 => 2,
            Gp::R13 => 3,
            Gp::R14 => 4,
            _ => u8::MAX,
        }
    }

    #[inline]
    pub(super) fn pushed_callee_mask(&self) -> u8 {
        if !self.layout.is_store {
            return 0;
        }
        let mut mask = 0u8;
        for &g in &self.used_callee_gp {
            if let Some(bit) = Self::callee_gp_bit(g) {
                mask |= bit;
            }
        }
        mask
    }

    /// Records a machine-code GC safepoint at the current `asm.pos()` (the return address
    /// immediately following a `call` instruction) for `(self.cur_bb, inst_idx)`.
    pub(super) fn record_gc_safepoint(&mut self, inst_idx: u32) -> Result<(), String> {
        if !self.ir.uses_gc {
            return Ok(());
        }
        let plan = self
            .alloc
            .safepoint_for(self.cur_bb, inst_idx)
            .ok_or_else(|| {
                format!(
                    "x64: missing SafepointPlan for fn {} bb{} inst {inst_idx}",
                    self.ir.func_index, self.cur_bb
                )
            })?;
        let mut live_callee_mask = 0u8;
        if self.layout.is_store {
            for &g in plan.gc_regs.iter().chain(plan.ext_regs.iter()) {
                let bit = Self::callee_gp_bit(g).ok_or_else(|| {
                    format!(
                        "x64: non-callee-saved GC reg {g:?} at call safepoint fn {} bb{} inst {inst_idx}",
                        self.ir.func_index, self.cur_bb
                    )
                })?;
                live_callee_mask |= bit;
            }
        } else if !plan.gc_regs.is_empty() || !plan.ext_regs.is_empty() {
            return Err(format!(
                "x64: unexpected live GC regs at call safepoint fn {} bb{} inst {inst_idx}",
                self.ir.func_index, self.cur_bb
            ));
        }
        let pushed_callee_mask = self.pushed_callee_mask();
        self.asm.record_safepoint_with_callee_masks(
            self.frame_caller_ret_off(),
            plan.gc_slots.clone(),
            plan.ext_slots.clone(),
            live_callee_mask,
            pushed_callee_mask,
        );
        Ok(())
    }

    /// Emits the generational GC card-marking write barrier for `StoreCdylib` when storing a
    /// traced reference (`GcRef`/`ExternRef`) into a GC struct or array.
    ///
    /// Fast path (Young target `obj >= nursery_base`): 3 instructions, zero memory writes.
    /// Slow path (Old target `< nursery_base` receiving a Young/extern ref): marks 512-byte card
    /// `card_table[(obj - arena_base) >> 9] = 1` through a leaf helper. Only `SCRATCH_GP1` is clobbered.
    fn emit_store_gc_write_barrier(&mut self, obj_reg: Gp, val_reg: Option<Gp>, check_null: bool) {
        if !self.layout.is_store {
            return;
        }
        debug_assert_ne!(obj_reg, SCRATCH_GP1);
        let lbl_done = self.asm.new_label();
        if check_null {
            self.asm.test_rr(true, obj_reg, obj_reg);
            self.asm.jcc(Cond::E, lbl_done);
        }
        self.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
        self.asm.cmp_rm(
            true,
            obj_reg,
            Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_TO_CAP),
        );
        self.asm.jcc(Cond::Ae, lbl_done);
        if let Some(vr) = val_reg
            && vr != SCRATCH_GP1
        {
            self.asm
                .cmp_rm(true, vr, Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_TO_CAP));
            self.asm.jcc(Cond::B, lbl_done);
        }
        self.asm.mov_rr(true, SCRATCH_GP1, obj_reg);
        self.asm
            .call_reloc(RelocTarget::Helper(crate::x64::store_rt::HELPER_MARK_CARD));
        self.asm.bind(lbl_done);
    }

    /// Decompresses a zero-extended 32-bit compressed GC/Extern heap word in `d` into a full
    /// 64-bit register value for `StoreCdylib` (8 GiB-aligned shift-by-1 cage: `ptr = base + (raw << 1)`).
    /// Returns `true` if `SCRATCH_GP2` was clobbered.
    fn emit_store_gc_decompress(
        &mut self,
        d: Gp,
        storage: GcStorageKind,
        shape: GcRefShape,
        non_null: bool,
    ) -> bool {
        debug_assert!(self.layout.is_store && storage.is_compressed_ref());
        let tmp = if d == SCRATCH_GP1 {
            SCRATCH_GP2
        } else {
            SCRATCH_GP1
        };
        match storage {
            GcStorageKind::GcRef => match shape {
                GcRefShape::I31Only => false,
                GcRefShape::HeapOnly => {
                    if non_null {
                        self.asm
                            .mov_rm(true, tmp, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                        self.asm
                            .mov_rm(true, tmp, Mem::base_disp(tmp, gc_rt::GC_OFF_FROM_BASE));
                        self.asm.lea(true, d, Mem::indexed(tmp, d, 2, 0));
                    } else {
                        let lbl_done = self.asm.new_label();
                        self.asm.test_rr(false, d, d);
                        self.asm.jcc(Cond::E, lbl_done);
                        self.asm
                            .mov_rm(true, tmp, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                        self.asm
                            .mov_rm(true, tmp, Mem::base_disp(tmp, gc_rt::GC_OFF_FROM_BASE));
                        self.asm.lea(true, d, Mem::indexed(tmp, d, 2, 0));
                        self.asm.bind(lbl_done);
                    }
                    tmp == SCRATCH_GP2
                }
                GcRefShape::Any => {
                    let lbl_done = self.asm.new_label();
                    if !non_null {
                        self.asm.test_rr(false, d, d);
                        self.asm.jcc(Cond::E, lbl_done);
                    }
                    self.asm.test_ri(false, d, 1);
                    self.asm.jcc(Cond::Ne, lbl_done);
                    self.asm
                        .mov_rm(true, tmp, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm
                        .mov_rm(true, tmp, Mem::base_disp(tmp, gc_rt::GC_OFF_FROM_BASE));
                    self.asm.lea(true, d, Mem::indexed(tmp, d, 2, 0));
                    self.asm.bind(lbl_done);
                    tmp == SCRATCH_GP2
                }
            },
            GcStorageKind::ExternRef => {
                let lbl_done = self.asm.new_label();
                let lbl_ext_i31 = self.asm.new_label();
                let lbl_host_ext = self.asm.new_label();
                if !non_null {
                    self.asm.test_rr(false, d, d);
                    self.asm.jcc(Cond::E, lbl_done);
                }
                self.asm.test_ri(false, d, 1);
                self.asm.jcc(Cond::Ne, lbl_ext_i31);
                self.asm.test_ri(false, d, 2);
                self.asm.jcc(Cond::Ne, lbl_host_ext);
                self.asm
                    .mov_rm(true, tmp, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                self.asm
                    .mov_rm(true, tmp, Mem::base_disp(tmp, gc_rt::GC_OFF_FROM_BASE));
                self.asm.lea(true, d, Mem::indexed(tmp, d, 2, 0));
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_ext_i31);
                self.asm.mov_ri64(tmp, GC_EXT_I31_TAG_HI);
                self.asm.or_rr(true, d, tmp);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_host_ext);
                self.asm.mov_ri64(tmp, GC_HOST_EXTERN_TAG_HI);
                self.asm.or_rr(true, d, tmp);
                self.asm.bind(lbl_done);
                tmp == SCRATCH_GP2
            }
            _ => unreachable!("non-compressed storage in emit_store_gc_decompress"),
        }
    }

    /// Compresses a 64-bit GC/Extern ABI word in `vr` into a 32-bit shift-by-1 cage slot and
    /// stores it to `dst`. Preserves `vr` whenever `vr != SCRATCH_GP1` (required by subsequent
    /// write barriers); `dst` must not address via `SCRATCH_GP1`. Returns `true` if `SCRATCH_GP1`
    /// was modified.
    fn emit_store_gc_compress_store(
        &mut self,
        dst: Mem,
        vr: Gp,
        storage: GcStorageKind,
        shape: GcRefShape,
    ) -> bool {
        debug_assert!(self.layout.is_store && storage.is_compressed_ref());
        match (storage, shape) {
            (GcStorageKind::GcRef, GcRefShape::I31Only) => {
                self.asm.mov_mr(false, dst, vr);
                false
            }
            (GcStorageKind::GcRef, GcRefShape::HeapOnly) => {
                if vr != SCRATCH_GP1 {
                    self.asm.mov_rr(true, SCRATCH_GP1, vr);
                }
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.mov_mr(false, dst, SCRATCH_GP1);
                true
            }
            (GcStorageKind::GcRef, GcRefShape::Any) | (GcStorageKind::ExternRef, _) => {
                let mask = if storage == GcStorageKind::ExternRef {
                    3
                } else {
                    1
                };
                if vr != SCRATCH_GP1 {
                    self.asm.mov_rr(true, SCRATCH_GP1, vr);
                    self.asm.shr_imm(true, SCRATCH_GP1, 1);
                    self.asm.test_ri(false, vr, mask);
                    self.asm.cmovcc(Cond::Ne, false, SCRATCH_GP1, vr);
                    self.asm.mov_mr(false, dst, SCRATCH_GP1);
                } else {
                    let lbl_imm = self.asm.new_label();
                    self.asm.test_ri(false, SCRATCH_GP1, mask);
                    self.asm.jcc(Cond::Ne, lbl_imm);
                    self.asm.shr_imm(true, SCRATCH_GP1, 1);
                    self.asm.bind(lbl_imm);
                    self.asm.mov_mr(false, dst, SCRATCH_GP1);
                }
                true
            }
            _ => unreachable!("non-compressed storage in emit_store_gc_compress_store"),
        }
    }

    /// Compresses a 64-bit GC/Extern ABI word in `reg` (`reg != SCRATCH_GP1`) in place so its low
    /// 32 bits hold the shift-by-1 cage encoding for bulk `HELPER_GC_ARRAY_FILL[_RAW]` helpers.
    fn emit_store_gc_compress_in_place(
        &mut self,
        reg: Gp,
        storage: GcStorageKind,
        shape: GcRefShape,
    ) {
        debug_assert!(self.layout.is_store && storage.is_compressed_ref());
        debug_assert_ne!(reg, SCRATCH_GP1);
        match (storage, shape) {
            (GcStorageKind::GcRef, GcRefShape::I31Only) => {}
            (GcStorageKind::GcRef, GcRefShape::HeapOnly) => {
                self.asm.shr_imm(true, reg, 1);
            }
            (GcStorageKind::GcRef, GcRefShape::Any) | (GcStorageKind::ExternRef, _) => {
                let mask = if storage == GcStorageKind::ExternRef {
                    3
                } else {
                    1
                };
                self.asm.mov_rr(true, SCRATCH_GP1, reg);
                self.asm.shr_imm(true, SCRATCH_GP1, 1);
                self.asm.test_ri(false, reg, mask);
                self.asm.cmovcc(Cond::E, false, reg, SCRATCH_GP1);
            }
            _ => unreachable!("non-compressed storage in emit_store_gc_compress_in_place"),
        }
    }

    /// Writes the 32-bit (or zero-extended 64-bit for structs) GC object header word to `[obj_reg + 0]`.
    /// Clobbers ONLY `SCRATCH_GP1 (R11)`.
    fn emit_write_gc_header(
        &mut self,
        obj_reg: Gp,
        gt: &crate::x64::module::GcCanonType,
        is_struct_64: bool,
    ) {
        if self.layout.is_store {
            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize) as i32) * 4;
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
            );
            self.asm
                .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, hdr_off));
            self.asm
                .mov_mr(is_struct_64, Mem::base_disp(obj_reg, 0), SCRATCH_GP1);
        } else if is_struct_64 {
            self.asm.mov_ri64(SCRATCH_GP1, u64::from(gt.header_word()));
            self.asm
                .mov_mr(true, Mem::base_disp(obj_reg, 0), SCRATCH_GP1);
        } else {
            self.asm
                .mov_mi32(false, Mem::base_disp(obj_reg, 0), gt.header_word() as i32);
        }
    }

    /// Bump-pointer allocation of a fixed `size_bytes` (multiple of 8, `>= 8`) GC object
    /// with a cold out-of-line preserve-all `HELPER_GC_COLLECT` safepoint.
    /// Returns the new object pointer in `SCRATCH_GP2 (R10)` while preserving all allocatable GP/XMM regs.
    fn emit_gc_alloc_fixed(&mut self, size_bytes: u32) -> Result<(), String> {
        let action = std::mem::replace(&mut self.cur_gc_alloc_action, GcAllocBatchAction::Normal);
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC alloc without GcCtxLayout")?
            .gc_state_off;
        if let GcAllocBatchAction::PreReserved {
            tail_offset,
            anchor,
        } = action
        {
            // Guaranteed sufficient contiguous nursery space already committed by the
            // leading folded `ReserveAndAlloc`; no GC can trigger here, so `known_young`
            // remains valid and zero bump-pointer stores are needed.
            if let Some((anchor_reg, delta)) = anchor {
                let delta_i32 = i32::try_from(delta)
                    .map_err(|_| "x64: folded GC alloc anchor delta exceeds i32")?;
                self.asm
                    .lea(true, SCRATCH_GP2, Mem::base_disp(anchor_reg, delta_i32));
                return Ok(());
            }
            let tail_i32 = i32::try_from(tail_offset)
                .map_err(|_| "x64: folded GC alloc tail offset exceeds i32")?;
            if self.layout.is_store {
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                );
            } else {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP2,
                    Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
                );
            }
            self.asm.sub_ri(true, SCRATCH_GP2, tail_i32);
            return Ok(());
        }
        let reserve_bytes = match action {
            GcAllocBatchAction::ReserveAndAlloc(total) if total > size_bytes => total,
            _ => size_bytes,
        };
        self.clear_known_young();
        if self.outline_store_alloc
            || (self.outline_fixed_alloc && action == GcAllocBatchAction::Normal)
        {
            let plan = self
                .alloc
                .safepoint_for(self.cur_bb, self.cur_inst)
                .ok_or("x64: missing safepoint for outlined fixed allocation")?;
            let label = *self
                .bump_helpers
                .entry(store_gc_key(plan))
                .or_insert_with(|| self.asm.new_label());
            self.asm.mov_ri32(SCRATCH_GP2, reserve_bytes);
            self.asm.call_label(label);
            return Ok(());
        }
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let _ = self.trap_alloc_lbl();
        if self.layout.is_store {
            let res_i32 = i32::try_from(reserve_bytes)
                .map_err(|_| "x64: StoreCdylib fixed GC alloc size exceeds i32")?;
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
            );
            self.asm.add_ri(true, SCRATCH_GP2, res_i32);
            self.asm.cmp_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
            );
            self.asm.jcc(Cond::A, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR),
                SCRATCH_GP2,
            );
            self.asm.sub_ri(true, SCRATCH_GP2, res_i32);
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::FixedStore(res_i32),
            });
            return Ok(());
        }
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
        );
        if let Ok(res_i32) = i32::try_from(reserve_bytes) {
            self.asm
                .lea(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, res_i32));
        } else {
            self.asm.mov_ri64(SCRATCH_GP1, u64::from(reserve_bytes));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        }
        self.asm.cmp_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_LIMIT),
        );
        self.asm.jcc(Cond::A, slow_lbl);
        self.asm.bind(ret_lbl);
        self.asm.mov_mr(
            true,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
            SCRATCH_GP1,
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
    /// with a cold preserve-all collection safepoint. Returns the old bump pointer
    /// in reserved Xmm14 after collection. This keeps it out of the GP argument
    /// shuffle (including cycles) and leaves all allocatable registers intact.
    fn emit_gc_alloc_array_dyn(&mut self, len_val: Val, elem_sz: u32) -> Result<(), String> {
        if (self.outline_fixed_alloc || self.outline_store_alloc)
            && let Some(size) = constant_array_bytes(self.loc(len_val), elem_sz)
        {
            // The outlined bump helper also leaves the object pointer in Xmm14,
            // as required across the array fill argument shuffle.
            return self.emit_gc_alloc_fixed(size);
        }
        self.clear_known_young();
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC array alloc without GcCtxLayout")?
            .gc_state_off;
        let slow_lbl = self.asm.new_label();
        let ret_lbl = self.asm.new_label();
        let trap_alloc = self.trap_alloc_lbl();
        let lr = self.gp_read(len_val, SCRATCH_GP1);
        // R10 = align8(8 + (len as u64) * elem_sz)
        self.asm.mov_rr(false, SCRATCH_GP2, lr); // zero-ext u32 -> u64
        if elem_sz > 1 {
            if elem_sz.is_power_of_two() {
                self.asm
                    .shl_imm(true, SCRATCH_GP2, elem_sz.trailing_zeros() as u8);
            } else {
                self.asm.mov_ri64(SCRATCH_GP1, u64::from(elem_sz));
                self.asm.imul_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            }
        }
        self.asm.add_ri(true, SCRATCH_GP2, 15);
        self.asm.and_ri(true, SCRATCH_GP2, -8);

        if self.outline_store_alloc {
            let plan = self
                .alloc
                .safepoint_for(self.cur_bb, self.cur_inst)
                .ok_or("x64: missing safepoint for outlined dynamic allocation")?;
            let label = *self
                .bump_helpers
                .entry(store_gc_key(plan))
                .or_insert_with(|| self.asm.new_label());
            self.asm.call_label(label);
            return Ok(());
        }
        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            let cursor = Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_PTR);
            self.asm.add_rm(true, SCRATCH_GP2, cursor);
            self.asm.jcc(Cond::B, trap_alloc);
            self.asm.cmp_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_ALLOC_LIMIT),
            );
            self.asm.jcc(Cond::A, slow_lbl);
            self.asm.bind(ret_lbl);
            self.asm.movsd_xm(SCRATCH_FP2, cursor);
            self.asm.mov_mr(true, cursor, SCRATCH_GP2);
            self.gc_alloc_stubs.push(ColdGcAllocStub {
                slow_lbl,
                ret_lbl,
                bb: self.cur_bb,
                inst: self.cur_inst,
                kind: ColdGcAllocKind::DynStore,
            });
            return Ok(());
        }

        self.asm.mov_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR),
        );
        self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
        self.asm.jcc(Cond::B, trap_alloc); // u64 wrap guard
        self.asm.cmp_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_LIMIT),
        );
        self.asm.jcc(Cond::A, slow_lbl);
        self.asm.bind(ret_lbl);
        self.gc_alloc_stubs.push(ColdGcAllocStub {
            slow_lbl,
            ret_lbl,
            bb: self.cur_bb,
            inst: self.cur_inst,
            kind: ColdGcAllocKind::DynStandalone,
        });
        let cursor = Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_ALLOC_PTR);
        self.asm.movsd_xm(SCRATCH_FP2, cursor);
        self.asm.mov_mr(true, cursor, SCRATCH_GP1);
        Ok(())
    }

    /// Emits O(1) type-check logic testing whether the non-null value in `val_reg` (which may be
    /// `SCRATCH_GP2` or an allocatable GP register) matches `target`, jumping to `lbl_false` on
    /// mismatch and falling through on match. Uses ONLY `SCRATCH_GP1` and `SCRATCH_GP2` (clobbers
    /// `val_reg` only if `val_reg == SCRATCH_GP2`).
    fn emit_gc_nonnull_matches_target(
        &mut self,
        val_reg: Gp,
        target: GcHeapTarget,
        lbl_false: Label,
    ) -> Result<(), String> {
        let gc = self
            .layout
            .gc
            .as_ref()
            .ok_or("x64: GC type test without GcCtxLayout")?;
        match target {
            GcHeapTarget::Any
            | GcHeapTarget::Extern
            | GcHeapTarget::Func
            | GcHeapTarget::Exn
            | GcHeapTarget::Cont => {
                // Non-null values in the same hierarchy always match the top type.
            }
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn
            | GcHeapTarget::NoCont => {
                self.asm.jmp(lbl_false);
            }
            GcHeapTarget::I31 => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::E, lbl_false);
            }
            GcHeapTarget::Eq => {
                // Match iff i31 (`bit0 == 1`) OR heap object with `kind != InternalExternBox (4)`.
                let lbl_match = self.asm.new_label();
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_match);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_INTERNAL_EXTERN as i32);
                self.asm.jcc(Cond::E, lbl_false);
                self.asm.bind(lbl_match);
            }
            GcHeapTarget::Struct => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_false);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_STRUCT as i32);
                self.asm.jcc(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Array => {
                self.asm.test_ri(false, val_reg, 1);
                self.asm.jcc(Cond::Ne, lbl_false);
                self.asm.mov_rm(false, SCRATCH_GP1, Mem::base(val_reg));
                self.asm.and_ri(false, SCRATCH_GP1, 6);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, GC_HDR_KIND_ARRAY as i32);
                self.asm.jcc(Cond::Ne, lbl_false);
            }
            GcHeapTarget::Concrete {
                canon_id,
                is_func,
                exact,
            } => {
                let gt = &self.module.gc_canon_types[canon_id as usize];
                if is_func {
                    if self.layout.is_store {
                        // Non-null `funcref` is `*const StoreFuncRef`; `+16` is global `canon_type_id: u32`.
                        self.asm
                            .mov_rm(false, SCRATCH_GP2, Mem::base_disp(val_reg, 16));
                        if gt.is_final || exact {
                            self.asm.mov_rm(
                                true,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                            );
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, (gt.canon_id as i32) * 4),
                            );
                            self.asm.jcc(Cond::Ne, lbl_false);
                        } else {
                            self.emit_gc_canon_subtype_check(
                                gc.type_desc_ro_off,
                                gt.canon_id,
                                gt.depth,
                                lbl_false,
                            );
                        }
                    } else {
                        // Non-null `funcref` = `func_idx + 1`.
                        if val_reg != SCRATCH_GP2 {
                            self.asm.mov_rr(true, SCRATCH_GP2, val_reg);
                        }
                        self.asm.sub_ri(true, SCRATCH_GP2, 1);
                        self.asm
                            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.func_canon_ro_off));
                        self.asm.mov_rm(
                            false,
                            SCRATCH_GP2,
                            Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0),
                        );
                        if gt.is_final || exact {
                            self.asm.cmp_ri(false, SCRATCH_GP2, gt.canon_id as i32);
                            self.asm.jcc(Cond::Ne, lbl_false);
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
                    self.asm.test_ri(false, val_reg, 1);
                    self.asm.jcc(Cond::Ne, lbl_false);
                    self.asm.mov_rm(false, SCRATCH_GP2, Mem::base(val_reg));
                    if gt.is_final || exact {
                        if self.layout.is_store {
                            let hdr_off = ((self.module.gc_canon_types.len() + gt.canon_id as usize)
                                as i32)
                                * 4;
                            self.asm.mov_rm(
                                true,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                            );
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(SCRATCH_GP1, hdr_off),
                            );
                            self.asm.jcc(Cond::Ne, lbl_false);
                        } else {
                            self.asm.cmp_ri(false, SCRATCH_GP2, gt.header_word() as i32);
                            self.asm.jcc(Cond::Ne, lbl_false);
                        }
                    } else {
                        // Verify kind bits match (rejects `InternalExternBox` whose `canon_id` is 0!).
                        self.asm.mov_rr(false, SCRATCH_GP1, SCRATCH_GP2);
                        self.asm.and_ri(false, SCRATCH_GP1, 6);
                        self.asm.cmp_ri(false, SCRATCH_GP1, expected_kind as i32);
                        self.asm.jcc(Cond::Ne, lbl_false);
                        self.asm.shr_imm(false, SCRATCH_GP2, 3);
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
                // Non-null Store continuation handle points to a host object whose `+0: u32` holds
                // its Store-global `canon_type_id`.
                self.asm.mov_rm(false, SCRATCH_GP2, Mem::base(val_reg));
                if gt.is_final || exact {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                    );
                    self.asm.cmp_rm(
                        false,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, (gt.canon_id as i32) * 4),
                    );
                    self.asm.jcc(Cond::Ne, lbl_false);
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

    /// Checks whether `actual_cid` (in `SCRATCH_GP2`, zero-extended) is a subtype of
    /// `(target_canon_id, target_depth)` using O(1) Cohen display / overflow table lookup.
    /// Clobbers `SCRATCH_GP1` and `SCRATCH_GP2`; jumps to `lbl_false` on mismatch.
    fn emit_gc_canon_subtype_check(
        &mut self,
        type_desc_ro_off: u32,
        target_canon_id: u32,
        target_depth: u32,
        lbl_false: Label,
    ) {
        self.asm.shl_imm(true, SCRATCH_GP2, 6); // actual_cid * 64
        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP1, STORE_OFF_TYPE_DESCS_PTR),
            );
            if (target_depth as usize) < GC_DISPLAY_LEN {
                let disp_off = 16 + (target_depth as i32) * 4;
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, disp_off),
                );
            } else {
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &StoreTypeDesc[actual_cid]
                self.asm
                    .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 8)); // actual_depth
                self.asm.cmp_ri(false, SCRATCH_GP1, target_depth as i32);
                self.asm.jcc(Cond::B, lbl_false);
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP2, 56)); // supertypes_all_ptr
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::base_disp(SCRATCH_GP2, (target_depth as i32) * 4),
                );
            }
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
            );
            self.asm.cmp_rm(
                false,
                SCRATCH_GP2,
                Mem::base_disp(SCRATCH_GP1, (target_canon_id as i32) * 4),
            );
            self.asm.jcc(Cond::Ne, lbl_false);
            return;
        }
        self.asm
            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(type_desc_ro_off));
        if (target_depth as usize) < GC_DISPLAY_LEN {
            let disp_off = 24 + (target_depth as i32) * 4;
            self.asm.mov_rm(
                false,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 1, disp_off),
            );
            self.asm.cmp_ri(false, SCRATCH_GP2, target_canon_id as i32);
            self.asm.jcc(Cond::Ne, lbl_false);
        } else {
            self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &TypeDesc[actual_cid]
            self.asm
                .mov_rm(false, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 20)); // actual_depth
            self.asm.cmp_ri(false, SCRATCH_GP1, target_depth as i32);
            self.asm.jcc(Cond::B, lbl_false);
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::base_disp(SCRATCH_GP2, 16)); // super_overflow_rel
            self.asm
                .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(type_desc_ro_off));
            self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1); // &supertypes_all[0]
            self.asm.mov_rm(
                false,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP2, (target_depth as i32) * 4),
            );
            self.asm.cmp_ri(false, SCRATCH_GP1, target_canon_id as i32);
            self.asm.jcc(Cond::Ne, lbl_false);
        }
    }

    pub(super) fn emit_gc_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::GcNull | Op::ExternNull => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.xor_rr(false, d, d);
                    self.gp_commit(r, d);
                }
            }
            Op::GcConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_ri64(d, u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::ExternConstI31(enc) => {
                let r = res.unwrap();
                if !matches!(self.loc(r), Loc::Remat(_)) {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_ri64(d, GC_EXT_I31_TAG_HI | u64::from(enc));
                    self.gp_commit(r, d);
                }
            }
            Op::RefEq(a, b) => {
                let r = res.unwrap();
                let ar = self.gp_read(a, SCRATCH_GP1);
                let br = self.gp_read(b, SCRATCH_GP2);
                self.asm.cmp_rr(true, ar, br);
                let d = self.gp_write_reg(r);
                self.asm.setcc(Cond::E, d);
                self.asm.movzx_rr8(d, d);
                self.gp_commit(r, d);
            }
            Op::RefI31(x) => {
                let r = res.unwrap();
                let xr = self.gp_read(x, SCRATCH_GP1);
                let d = self.gp_write_reg(r);
                self.asm.lea(false, d, Mem::indexed(xr, xr, 1, 1));
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
            }
            Op::I31GetS(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP1);
                if !self.is_known_nonnull(v) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, vr, vr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(v);
                }
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(false, d, vr);
                }
                self.asm.sar_imm(false, d, 1);
                self.gp_commit(r, d);
            }
            Op::I31GetU(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP1);
                if !self.is_known_nonnull(v) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, vr, vr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(v);
                }
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(false, d, vr);
                }
                self.asm.shr_imm(false, d, 1);
                self.gp_commit(r, d);
            }
            Op::ExternConvertAny(v) => {
                let r = res.unwrap();
                let vr = self.gp_read(v, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                if d != vr {
                    self.asm.mov_rr(true, d, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_i31 = self.asm.new_label();
                self.asm.test_rr(true, d, d);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.test_ri(false, d, 1);
                self.asm.jcc(Cond::Ne, lbl_i31);
                let tmp = if d == SCRATCH_GP1 {
                    SCRATCH_GP2
                } else {
                    SCRATCH_GP1
                };
                self.asm.mov_rm(false, tmp, Mem::base(d));
                self.asm.and_ri(false, tmp, 6);
                self.asm
                    .cmp_ri(false, tmp, GC_HDR_KIND_INTERNAL_EXTERN as i32);
                self.asm.jcc(Cond::Ne, lbl_done);
                self.asm.mov_rm(true, d, Mem::base_disp(d, 8));
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_i31);
                self.asm.mov_ri64(tmp, GC_EXT_I31_TAG_HI);
                self.asm.or_rr(true, d, tmp);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::AnyConvertExtern(v) => {
                let r = res.unwrap();
                let gc_off = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("x64: AnyConvertExtern without GcCtxLayout")?
                    .gc_state_off;
                let vr = self.gp_read(v, SCRATCH_GP2);
                if vr != SCRATCH_GP2 {
                    self.asm.mov_rr(true, SCRATCH_GP2, vr);
                }
                let lbl_done = self.asm.new_label();
                let lbl_untag_i31 = self.asm.new_label();
                let lbl_box = self.asm.new_label();
                self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, lbl_done);
                self.asm.mov_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.shr_imm(true, SCRATCH_GP1, 32);
                self.asm
                    .cmp_ri(false, SCRATCH_GP1, (GC_EXT_I31_TAG_HI >> 32) as i32);
                self.asm.jcc(Cond::E, lbl_untag_i31);
                self.asm.test_ri(true, SCRATCH_GP2, 7);
                self.asm.jcc(Cond::Ne, lbl_box);
                if self.layout.is_store {
                    let lbl_box_restore = self.asm.new_label();
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jcc(Cond::B, lbl_box);
                    self.asm.sub_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_CAP),
                    );
                    self.asm.jcc(Cond::Ae, lbl_box_restore);
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_box_restore);
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(SCRATCH_GP1, gc_rt::GC_OFF_FROM_BASE),
                    );
                } else {
                    self.asm.cmp_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.jcc(Cond::B, lbl_box);
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_BASE),
                    );
                    self.asm.add_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, gc_off + gc_rt::GC_OFF_FROM_CAP),
                    );
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.jcc(Cond::B, lbl_done);
                }

                // Cold path: allocate 16-byte `InternalExternBox` wrapping opaque host externref.
                self.asm.bind(lbl_box);
                self.asm
                    .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP2);
                self.emit_gc_alloc_fixed(16)?;
                self.asm
                    .mov_ri64(SCRATCH_GP1, u64::from(GC_HDR_KIND_INTERNAL_EXTERN));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP2, 0), SCRATCH_GP1);
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP2, 8), SCRATCH_GP1);
                self.asm.jmp(lbl_done);

                self.asm.bind(lbl_untag_i31);
                self.asm.mov_rr(false, SCRATCH_GP2, SCRATCH_GP2);

                self.asm.bind(lbl_done);
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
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
                    } => (fields.as_slice(), *total_bytes),
                    _ => return Err("x64: StructNew on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                // `SCRATCH_GP2 (R10)` holds `new_obj`; write header + all fields BEFORE committing `r`.
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let fvals = self.ir.pool_slice(fields).to_vec();
                let mut zero_in_sgp1 = false;
                for (&fv, fd) in fvals.iter().zip(field_defs.iter()) {
                    let dst = Mem::base_disp(SCRATCH_GP2, fd.offset as i32);
                    match fd.storage {
                        GcStorageKind::I8
                        | GcStorageKind::I16
                        | GcStorageKind::I32
                        | GcStorageKind::I64
                        | GcStorageKind::GcRef
                        | GcStorageKind::ExternRef
                        | GcStorageKind::OtherRef => {
                            let is_zero = matches!(
                                self.loc(fv),
                                Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                            );
                            let vr = if is_zero {
                                if !zero_in_sgp1 {
                                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                                    zero_in_sgp1 = true;
                                }
                                SCRATCH_GP1
                            } else {
                                let vr = self.gp_read(fv, SCRATCH_GP1);
                                if vr == SCRATCH_GP1 {
                                    zero_in_sgp1 = false;
                                }
                                vr
                            };
                            match fd.storage {
                                GcStorageKind::I8 => self.asm.mov_mr8(dst, vr),
                                GcStorageKind::I16 => self.asm.mov_mr16(dst, vr),
                                GcStorageKind::I32 => self.asm.mov_mr(false, dst, vr),
                                GcStorageKind::GcRef | GcStorageKind::ExternRef
                                    if self.layout.is_store =>
                                {
                                    if is_zero {
                                        self.asm.mov_mr(false, dst, vr);
                                    } else if self.emit_store_gc_compress_store(
                                        dst,
                                        vr,
                                        fd.storage,
                                        fd.ref_shape,
                                    ) {
                                        zero_in_sgp1 = false;
                                    }
                                }
                                _ => self.asm.mov_mr(true, dst, vr),
                            }
                        }
                        GcStorageKind::F32 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movss_mx(dst, fx);
                        }
                        GcStorageKind::F64 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movsd_mx(dst, fx);
                        }
                        GcStorageKind::V128 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movdqu_mx(dst, fx);
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::StructNewDefault(ty) => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let total_bytes = match gt.composite {
                    GcCompositeInfo::Struct { total_bytes, .. } => total_bytes,
                    _ => return Err("x64: StructNewDefault on non-struct type".into()),
                };
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let zero_qwords = (total_bytes - 8) / 8;
                if zero_qwords > 0 {
                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    for q in 0..zero_qwords {
                        self.asm.mov_mr(
                            true,
                            Mem::base_disp(SCRATCH_GP2, 8 + (q as i32) * 8),
                            SCRATCH_GP1,
                        );
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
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
                    } => (fields.as_slice(), *total_bytes),
                    _ => return Err("x64: StructNewDesc on non-described struct type".into()),
                };
                if !self.is_known_nonnull(desc) {
                    let trap = self.trap_ci_lbl();
                    let dr = self.gp_read(desc, SCRATCH_GP1);
                    self.asm.test_rr(true, dr, dr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(desc);
                }
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let dr = self.gp_read(desc, SCRATCH_GP1);
                if self.layout.is_store {
                    self.emit_store_gc_compress_store(
                        Mem::base_disp(SCRATCH_GP2, 8),
                        dr,
                        GcStorageKind::GcRef,
                        GcRefShape::HeapOnly,
                    );
                } else {
                    self.asm.mov_mr(true, Mem::base_disp(SCRATCH_GP2, 8), dr);
                }
                let fvals = self.ir.pool_slice(fields).to_vec();
                let mut zero_in_sgp1 = false;
                for (&fv, fd) in fvals.iter().zip(field_defs.iter()) {
                    let dst = Mem::base_disp(SCRATCH_GP2, fd.offset as i32);
                    match fd.storage {
                        GcStorageKind::I8
                        | GcStorageKind::I16
                        | GcStorageKind::I32
                        | GcStorageKind::I64
                        | GcStorageKind::GcRef
                        | GcStorageKind::ExternRef
                        | GcStorageKind::OtherRef => {
                            let is_zero = matches!(
                                self.loc(fv),
                                Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                            );
                            let vr = if is_zero {
                                if !zero_in_sgp1 {
                                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                                    zero_in_sgp1 = true;
                                }
                                SCRATCH_GP1
                            } else {
                                let vr = self.gp_read(fv, SCRATCH_GP1);
                                if vr == SCRATCH_GP1 {
                                    zero_in_sgp1 = false;
                                }
                                vr
                            };
                            match fd.storage {
                                GcStorageKind::I8 => self.asm.mov_mr8(dst, vr),
                                GcStorageKind::I16 => self.asm.mov_mr16(dst, vr),
                                GcStorageKind::I32 => self.asm.mov_mr(false, dst, vr),
                                GcStorageKind::GcRef | GcStorageKind::ExternRef
                                    if self.layout.is_store =>
                                {
                                    if is_zero {
                                        self.asm.mov_mr(false, dst, vr);
                                    } else if self.emit_store_gc_compress_store(
                                        dst,
                                        vr,
                                        fd.storage,
                                        fd.ref_shape,
                                    ) {
                                        zero_in_sgp1 = false;
                                    }
                                }
                                _ => self.asm.mov_mr(true, dst, vr),
                            }
                        }
                        GcStorageKind::F32 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movss_mx(dst, fx);
                        }
                        GcStorageKind::F64 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movsd_mx(dst, fx);
                        }
                        GcStorageKind::V128 => {
                            let fx = self.fp_read(fv, SCRATCH_FP1);
                            self.asm.movdqu_mx(dst, fx);
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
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
                        return Err("x64: StructNewDefaultDesc on non-described struct type".into());
                    }
                };
                if !self.is_known_nonnull(desc) {
                    let trap = self.trap_ci_lbl();
                    let dr = self.gp_read(desc, SCRATCH_GP1);
                    self.asm.test_rr(true, dr, dr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(desc);
                }
                self.emit_gc_alloc_fixed(total_bytes)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, true);
                let dr = self.gp_read(desc, SCRATCH_GP1);
                if self.layout.is_store {
                    self.emit_store_gc_compress_store(
                        Mem::base_disp(SCRATCH_GP2, 8),
                        dr,
                        GcStorageKind::GcRef,
                        GcRefShape::HeapOnly,
                    );
                } else {
                    self.asm.mov_mr(true, Mem::base_disp(SCRATCH_GP2, 8), dr);
                }
                let zero_qwords = (total_bytes - 16) / 8;
                if self.layout.is_store || zero_qwords > 0 {
                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    if self.layout.is_store {
                        self.asm
                            .mov_mr(false, Mem::base_disp(SCRATCH_GP2, 12), SCRATCH_GP1);
                    }
                    for q in 0..zero_qwords {
                        self.asm.mov_mr(
                            true,
                            Mem::base_disp(SCRATCH_GP2, 16 + (q as i32) * 8),
                            SCRATCH_GP1,
                        );
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::RefGetDesc { ty: _, obj } => {
                let r = res.unwrap();
                let or = self.gp_read(obj, SCRATCH_GP2);
                if !self.is_known_nonnull(obj) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, or, or);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(obj);
                }
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.mov_rm(false, d, Mem::base_disp(or, 8));
                    self.emit_store_gc_decompress(
                        d,
                        GcStorageKind::GcRef,
                        GcRefShape::HeapOnly,
                        true,
                    );
                } else {
                    self.asm.mov_rm(true, d, Mem::base_disp(or, 8));
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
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
                    _ => return Err("x64: StructGet on non-struct type".into()),
                };
                let foff = fd.offset as i32;
                let or = self.gp_read(obj, SCRATCH_GP2);
                if !self.is_known_nonnull(obj) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, or, or);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(obj);
                }
                let mem = Mem::base_disp(or, foff);
                let mut clobbered_sgp2 = false;
                match kind {
                    GcFieldLoadKind::I8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I32) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I64) => {
                        let d = self.gp_write_reg(r);
                        if self.layout.is_store && fd.storage.is_compressed_ref() {
                            self.asm.mov_rm(false, d, mem);
                            clobbered_sgp2 = self.emit_store_gc_decompress(
                                d,
                                fd.storage,
                                fd.ref_shape,
                                fd.non_null,
                            );
                        } else {
                            self.asm.mov_rm(true, d, mem);
                        }
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F32) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movss_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F64) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movsd_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::V128) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movdqu_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                }
                if or == SCRATCH_GP2 && !clobbered_sgp2 {
                    self.sgp2_val = Some((obj, self.asm.code.len()));
                }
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
                    _ => return Err("x64: StructSet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SCRATCH_GP2);
                if !self.is_known_nonnull(obj) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, or, or);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(obj);
                }
                let mem = Mem::base_disp(or, fd.offset as i32);
                match fd.storage {
                    GcStorageKind::I8 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr8(mem, vr);
                    }
                    GcStorageKind::I16 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr16(mem, vr);
                    }
                    GcStorageKind::I32 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(false, mem, vr);
                    }
                    GcStorageKind::I64
                    | GcStorageKind::GcRef
                    | GcStorageKind::ExternRef
                    | GcStorageKind::OtherRef => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        if self.layout.is_store && fd.storage.is_compressed_ref() {
                            self.emit_store_gc_compress_store(mem, vr, fd.storage, fd.ref_shape);
                        } else {
                            self.asm.mov_mr(true, mem, vr);
                        }
                        if matches!(fd.storage, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                            && !self.is_known_young(obj)
                            && self.val_needs_write_barrier(val)
                        {
                            self.emit_store_gc_write_barrier(or, Some(vr), false);
                        }
                    }
                    GcStorageKind::F32 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movss_mx(mem, fx);
                    }
                    GcStorageKind::F64 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movsd_mx(mem, fx);
                    }
                    GcStorageKind::V128 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movdqu_mx(mem, fx);
                    }
                }
                if or == SCRATCH_GP2 {
                    self.sgp2_val = Some((obj, self.asm.code.len()));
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
                    _ => return Err("x64: ArrayNew on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                match elem {
                    GcStorageKind::F32 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        self.asm.movd_rx(Gp::Rdx, fx);
                    }
                    GcStorageKind::F64 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        self.asm.movq_rx(Gp::Rdx, fx);
                    }
                    GcStorageKind::V128 => {
                        emit_parallel_moves(
                            &mut self.asm,
                            &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)],
                        );
                        let fx = self.fp_read(init, SCRATCH_FP1);
                        if fx != SCRATCH_FP1 {
                            self.asm.movaps_rr(SCRATCH_FP1, fx);
                        }
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32),
                            (
                                MoveLoc::Gp(Gp::Rdx),
                                MoveLoc::from(self.loc(init)),
                                self.ty(init),
                            ),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                        if self.layout.is_store && elem.is_compressed_ref() {
                            self.emit_store_gc_compress_in_place(Gp::Rdx, elem, elem_ref_shape);
                        }
                    }
                }
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rsi);
                self.asm.mov_ri32(Gp::Rcx, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(true, d, Gp::Rax);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayNewDefault { ty, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNewDefault on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let len_ml = MoveLoc::from(self.loc(len));
                emit_parallel_moves(&mut self.asm, &[(MoveLoc::Gp(Gp::Rsi), len_ml, Ty::I32)]);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rsi);
                if elem_sz == 16 {
                    self.asm.xorps(SCRATCH_FP1, SCRATCH_FP1);
                } else {
                    self.asm.xor_rr(false, Gp::Rdx, Gp::Rdx);
                }
                self.asm.mov_ri32(Gp::Rcx, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL_RAW));
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(true, d, Gp::Rax);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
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
                    _ => return Err("x64: ArrayNewFixed on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let evals = self.ir.pool_slice(elems).to_vec();
                let byte_size = u32::try_from((8usize + evals.len() * (elem_sz as usize) + 7) & !7)
                    .map_err(|_| "x64: ArrayNewFixed byte size exceeds u32")?;
                self.emit_gc_alloc_fixed(byte_size)?;
                self.emit_write_gc_header(SCRATCH_GP2, gt, false);
                self.asm
                    .mov_mi32(false, Mem::base_disp(SCRATCH_GP2, 4), evals.len() as i32);
                let mut zero_in_sgp1 = false;
                for (i, &ev) in evals.iter().enumerate() {
                    let dst = Mem::base_disp(SCRATCH_GP2, 8 + (i as i32) * (elem_sz as i32));
                    match elem {
                        GcStorageKind::I8
                        | GcStorageKind::I16
                        | GcStorageKind::I32
                        | GcStorageKind::I64
                        | GcStorageKind::GcRef
                        | GcStorageKind::ExternRef
                        | GcStorageKind::OtherRef => {
                            let is_zero = matches!(
                                self.loc(ev),
                                Loc::Remat(RematConst::I32(0) | RematConst::I64(0))
                            );
                            let vr = if is_zero {
                                if !zero_in_sgp1 {
                                    self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                                    zero_in_sgp1 = true;
                                }
                                SCRATCH_GP1
                            } else {
                                let vr = self.gp_read(ev, SCRATCH_GP1);
                                if vr == SCRATCH_GP1 {
                                    zero_in_sgp1 = false;
                                }
                                vr
                            };
                            match elem {
                                GcStorageKind::I8 => self.asm.mov_mr8(dst, vr),
                                GcStorageKind::I16 => self.asm.mov_mr16(dst, vr),
                                GcStorageKind::I32 => self.asm.mov_mr(false, dst, vr),
                                GcStorageKind::GcRef | GcStorageKind::ExternRef
                                    if self.layout.is_store =>
                                {
                                    if is_zero {
                                        self.asm.mov_mr(false, dst, vr);
                                    } else if self.emit_store_gc_compress_store(
                                        dst,
                                        vr,
                                        elem,
                                        elem_ref_shape,
                                    ) {
                                        zero_in_sgp1 = false;
                                    }
                                }
                                _ => self.asm.mov_mr(true, dst, vr),
                            }
                        }
                        GcStorageKind::F32 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movss_mx(dst, fx);
                        }
                        GcStorageKind::F64 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movsd_mx(dst, fx);
                        }
                        GcStorageKind::V128 => {
                            let fx = self.fp_read(ev, SCRATCH_FP1);
                            self.asm.movdqu_mx(dst, fx);
                        }
                    }
                }
                let d = self.gp_write_reg(r);
                if d != SCRATCH_GP2 {
                    self.asm.mov_rr(true, d, SCRATCH_GP2);
                }
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
                if matches!(self.loc(r), Loc::Spill(_)) {
                    self.sgp2_val = Some((r, self.asm.code.len()));
                }
            }
            Op::ArrayNewData { ty, data, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("x64: ArrayNewData on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let drop_off = self
                    .layout
                    .data_dropped_off
                    .ok_or("x64: ArrayNewData missing data_dropped_off")?;
                let trap_oob = self.trap_oob_lbl();
                // Pre-alloc data segment bounds check (`src + len * elem_sz <= seg_len`) using ONLY R10/R11!
                let lr = self.gp_read(len, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP2, lr);
                if elem_sz > 1 {
                    self.asm
                        .shl_imm(true, SCRATCH_GP2, elem_sz.trailing_zeros() as u8);
                }
                let sr = self.gp_read(src, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP1, sr);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::B, trap_oob);
                let lbl_not_dropped = self.asm.new_label();
                self.asm.movzx_rm8(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, drop_off + data as i32),
                );
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::E, lbl_not_dropped);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                let lbl_cmp_seg = self.asm.new_label();
                self.asm.jmp(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm.lea_rip(
                    SCRATCH_GP1,
                    RelocTarget::Rodata(self.layout.passive_data_table_off),
                );
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, (data as i32) * 8 + 4),
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::A, trap_oob);

                // Allocate array (with GC safepoint), then fill via `HELPER_GC_ARRAY_INIT_DATA`.
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rcx);
                self.asm.xor_rr(false, Gp::Rsi, Gp::Rsi); // dst_elem_off = 0
                self.asm
                    .mov_ri64(Gp::R8, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let d = self.gp_write_reg(r);
                // The segment initializer is an integer-only leaf without a safepoint.
                self.asm.movq_rx(d, SCRATCH_FP2);
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
            }
            Op::ArrayNewElem { ty, elem, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size_for(self.layout.is_store),
                    _ => return Err("x64: ArrayNewElem on non-array type".into()),
                };
                let gc_elem_desc_ro = self
                    .layout
                    .gc
                    .as_ref()
                    .ok_or("x64: ArrayNewElem missing GcCtxLayout")?
                    .gc_elem_desc_ro_off;
                let drop_off = self
                    .layout
                    .elem_dropped_off
                    .ok_or("x64: ArrayNewElem missing elem_dropped_off")?;
                let trap_oob = self.trap_oob_lbl();
                // Pre-alloc elem segment bounds check (`src + len <= seg_len`) using ONLY R10/R11!
                let lr = self.gp_read(len, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP2, lr);
                let sr = self.gp_read(src, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP1, sr);
                self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                let lbl_not_dropped = self.asm.new_label();
                let lbl_cmp_seg = self.asm.new_label();
                self.asm.movzx_rm8(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, drop_off + elem as i32),
                );
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::E, lbl_not_dropped);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jmp(lbl_cmp_seg);
                self.asm.bind(lbl_not_dropped);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc_elem_desc_ro));
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, (elem as i32) * 16 + 4),
                );
                self.asm.bind(lbl_cmp_seg);
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                self.asm.jcc(Cond::A, trap_oob);

                // Allocate array (with GC safepoint), then fill via `HELPER_GC_ARRAY_INIT_ELEM`.
                self.emit_gc_alloc_array_dyn(len, elem_sz)?;
                let moves = [
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.movq_rx(Gp::Rdi, SCRATCH_FP2);
                self.emit_write_gc_header(Gp::Rdi, gt, false);
                self.asm.mov_mr(false, Mem::base_disp(Gp::Rdi, 4), Gp::Rcx);
                self.asm.xor_rr(false, Gp::Rsi, Gp::Rsi);
                self.asm.mov_ri32(Gp::R8, elem);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let d = self.gp_write_reg(r);
                // The segment initializer is an integer-only leaf without a safepoint.
                self.asm.movq_rx(d, SCRATCH_FP2);
                self.gp_commit(r, d);
                self.mark_known_nonnull(r);
                self.mark_known_young(r);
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
                    _ => return Err("x64: ArrayGet on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !checked && !self.is_known_nonnull(arr) {
                    let trap_ci = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap_ci);
                    self.mark_known_nonnull(arr);
                }
                let ir = self.gp_read(idx, SCRATCH_GP1);
                if !checked {
                    let trap_oob = self.trap_oob_lbl();
                    self.asm.cmp_rm(false, ir, Mem::base_disp(ar, 4));
                    self.asm.jcc(Cond::Ae, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.mov_rr(false, SCRATCH_GP1, ir); // zero-ext u32 -> u64
                let mem = if elem_sz == 16 {
                    self.asm.shl_imm(true, SCRATCH_GP1, 4);
                    Mem::indexed(ar, SCRATCH_GP1, 1, 8)
                } else {
                    Mem::indexed(ar, SCRATCH_GP1, elem_sz as u8, 8)
                };
                let mut clobbered_sgp2 = false;
                match kind {
                    GcFieldLoadKind::I8S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I8U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm8(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16S => {
                        let d = self.gp_write_reg(r);
                        self.asm.movsx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::I16U => {
                        let d = self.gp_write_reg(r);
                        self.asm.movzx_rm16(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I32) => {
                        let d = self.gp_write_reg(r);
                        self.asm.mov_rm(false, d, mem);
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::I64) => {
                        let d = self.gp_write_reg(r);
                        if self.layout.is_store && elem.is_compressed_ref() {
                            self.asm.mov_rm(false, d, mem);
                            clobbered_sgp2 = self.emit_store_gc_decompress(
                                d,
                                elem,
                                elem_ref_shape,
                                elem_non_null,
                            );
                        } else {
                            self.asm.mov_rm(true, d, mem);
                        }
                        self.gp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F32) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movss_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::F64) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movsd_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                    GcFieldLoadKind::Val(Ty::V128) => {
                        let d = self.fp_write_reg(r);
                        self.asm.movdqu_xm(d, mem);
                        self.fp_commit(r, d);
                    }
                }
                if ar == SCRATCH_GP2 && !clobbered_sgp2 {
                    self.sgp2_val = Some((arr, self.asm.code.len()));
                }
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
                    _ => return Err("x64: ArraySet on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !checked && !self.is_known_nonnull(arr) {
                    let trap_ci = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap_ci);
                    self.mark_known_nonnull(arr);
                }
                let ir = self.gp_read(idx, SCRATCH_GP1);
                if !checked {
                    let trap_oob = self.trap_oob_lbl();
                    self.asm.cmp_rm(false, ir, Mem::base_disp(ar, 4));
                    self.asm.jcc(Cond::Ae, trap_oob);
                    self.emit_speculation_barrier();
                }
                self.asm.mov_rr(false, SCRATCH_GP1, ir);
                if elem_sz == 16 {
                    self.asm.shl_imm(true, SCRATCH_GP1, 4);
                    self.asm
                        .lea(true, SCRATCH_GP2, Mem::indexed(ar, SCRATCH_GP1, 1, 8));
                } else {
                    self.asm.lea(
                        true,
                        SCRATCH_GP2,
                        Mem::indexed(ar, SCRATCH_GP1, elem_sz as u8, 8),
                    );
                }
                let dst = Mem::base(SCRATCH_GP2);
                match elem {
                    GcStorageKind::I8 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr8(dst, vr);
                    }
                    GcStorageKind::I16 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr16(dst, vr);
                    }
                    GcStorageKind::I32 => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        self.asm.mov_mr(false, dst, vr);
                    }
                    GcStorageKind::I64
                    | GcStorageKind::GcRef
                    | GcStorageKind::ExternRef
                    | GcStorageKind::OtherRef => {
                        let vr = self.gp_read(val, SCRATCH_GP1);
                        if self.layout.is_store && elem.is_compressed_ref() {
                            self.emit_store_gc_compress_store(dst, vr, elem, elem_ref_shape);
                        } else {
                            self.asm.mov_mr(true, dst, vr);
                        }
                        if self.layout.is_store
                            && matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                            && !self.is_known_young(arr)
                            && self.val_needs_write_barrier(val)
                        {
                            let ar_wb = self.gp_read(arr, SCRATCH_GP2);
                            self.emit_store_gc_write_barrier(ar_wb, Some(vr), false);
                        }
                    }
                    GcStorageKind::F32 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movss_mx(dst, fx);
                    }
                    GcStorageKind::F64 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movsd_mx(dst, fx);
                    }
                    GcStorageKind::V128 => {
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        self.asm.movdqu_mx(dst, fx);
                    }
                }
            }
            Op::ArrayLen(arr) => {
                let r = res.unwrap();
                let ar = self.gp_read(arr, SCRATCH_GP2);
                if !self.is_known_nonnull(arr) {
                    let trap = self.trap_ci_lbl();
                    self.asm.test_rr(true, ar, ar);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(arr);
                }
                let d = self.gp_write_reg(r);
                self.asm.mov_rm(false, d, Mem::base_disp(ar, 4));
                self.gp_commit(r, d);
                if ar == SCRATCH_GP2 {
                    self.sgp2_val = Some((arr, self.asm.code.len()));
                }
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
                    _ => return Err("x64: ArrayFill on non-array type".into()),
                };
                let elem_sz = elem.byte_size_for(self.layout.is_store);
                match elem {
                    GcStorageKind::F32 | GcStorageKind::F64 | GcStorageKind::V128 => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                        let fx = self.fp_read(val, SCRATCH_FP1);
                        match elem {
                            GcStorageKind::F32 => self.asm.movd_rx(Gp::Rdx, fx),
                            GcStorageKind::F64 => self.asm.movq_rx(Gp::Rdx, fx),
                            GcStorageKind::V128 => {
                                if fx != SCRATCH_FP1 {
                                    self.asm.movaps_rr(SCRATCH_FP1, fx);
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    _ => {
                        let moves = [
                            (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                            (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                            (
                                MoveLoc::Gp(Gp::Rdx),
                                MoveLoc::from(self.loc(val)),
                                self.ty(val),
                            ),
                            (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                        ];
                        emit_parallel_moves(&mut self.asm, &moves);
                    }
                }
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(arr)
                    && self.val_needs_write_barrier(val)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, Some(Gp::Rdx), true);
                }
                if self.layout.is_store && elem.is_compressed_ref() {
                    self.emit_store_gc_compress_in_place(Gp::Rdx, elem, elem_ref_shape);
                }
                self.asm.mov_ri32(Gp::R8, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_FILL));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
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
                    _ => return Err("x64: ArrayCopy on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(dst)), Ty::I64),
                    (
                        MoveLoc::Gp(Gp::Rsi),
                        MoveLoc::from(self.loc(dst_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I64),
                    (
                        MoveLoc::Gp(Gp::Rcx),
                        MoveLoc::from(self.loc(src_off)),
                        Ty::I32,
                    ),
                    (MoveLoc::Gp(Gp::R8), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !self.is_known_young(dst)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, None, true);
                }
                self.asm.mov_ri32(Gp::R9, elem_sz);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_COPY));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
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
                    _ => return Err("x64: ArrayInitData on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm
                    .mov_ri64(Gp::R8, (u64::from(data) << 32) | u64::from(elem_sz));
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_DATA));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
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
                    _ => return Err("x64: ArrayInitElem on non-array type".into()),
                };
                let moves = [
                    (MoveLoc::Gp(Gp::Rdi), MoveLoc::from(self.loc(arr)), Ty::I64),
                    (MoveLoc::Gp(Gp::Rsi), MoveLoc::from(self.loc(dst)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rdx), MoveLoc::from(self.loc(src)), Ty::I32),
                    (MoveLoc::Gp(Gp::Rcx), MoveLoc::from(self.loc(len)), Ty::I32),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                if matches!(
                    elem_storage,
                    GcStorageKind::GcRef | GcStorageKind::ExternRef
                ) && !self.is_known_young(arr)
                {
                    self.emit_store_gc_write_barrier(Gp::Rdi, None, true);
                }
                self.asm.mov_ri32(Gp::R8, elem);
                self.asm
                    .call_reloc(RelocTarget::Helper(HELPER_GC_ARRAY_INIT_ELEM));
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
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
                let vr = self.gp_read(val, SCRATCH_GP2);
                if !self.is_known_nonnull(val) {
                    self.asm.test_rr(true, vr, vr);
                    self.asm
                        .jcc(Cond::E, if nullable { lbl_true } else { lbl_false });
                }
                self.emit_gc_nonnull_matches_target(vr, heap, lbl_false)?;
                self.asm.bind(lbl_true);
                let d = self.gp_write_reg(r);
                self.asm.mov_ri32(d, 1);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_false);
                self.asm.xor_rr(false, d, d);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::RefCast {
                val,
                heap,
                nullable,
            } => {
                let r = res.unwrap();
                let trap = self.trap_ci_lbl();
                let lbl_ok = self.asm.new_label();
                let was_nonnull = self.is_known_nonnull(val);
                match (self.loc(val), self.loc(r)) {
                    (Loc::Gp(g), _) => {
                        if !was_nonnull {
                            self.asm.test_rr(true, g, g);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(g, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        let d = self.gp_write_reg(r);
                        if d != g {
                            self.asm.mov_rr(true, d, g);
                        }
                        self.gp_commit(r, d);
                    }
                    (_, Loc::Gp(dg)) => {
                        let vr = self.gp_read(val, dg);
                        if vr != dg {
                            self.asm.mov_rr(true, dg, vr);
                        }
                        if !was_nonnull {
                            self.asm.test_rr(true, dg, dg);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(dg, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        self.gp_commit(r, dg);
                    }
                    _ => {
                        let vr = self.gp_read(val, SCRATCH_GP2);
                        if !was_nonnull {
                            self.asm.test_rr(true, vr, vr);
                            self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                        }
                        self.emit_gc_nonnull_matches_target(vr, heap, trap)?;
                        self.asm.bind(lbl_ok);
                        if self.loc(val) != self.loc(r) {
                            let vr2 = self.gp_read(val, SCRATCH_GP1);
                            self.gp_commit(r, vr2);
                        }
                    }
                }
                if !nullable || was_nonnull {
                    self.mark_known_nonnull(val);
                    self.mark_known_nonnull(r);
                }
                if self.is_known_young(val) {
                    self.mark_known_young(r);
                }
            }
            Op::RefTestDescEq {
                val,
                desc,
                nullable,
                heap,
            } => {
                let r = res.unwrap();
                if !self.is_known_nonnull(desc) {
                    let trap = self.trap_ci_lbl();
                    let dr = self.gp_read(desc, SCRATCH_GP1);
                    self.asm.test_rr(true, dr, dr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(desc);
                }
                let lbl_true = self.asm.new_label();
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                let vr = self.gp_read(val, SCRATCH_GP2);
                if !self.is_known_nonnull(val) {
                    self.asm.test_rr(true, vr, vr);
                    self.asm
                        .jcc(Cond::E, if nullable { lbl_true } else { lbl_false });
                }
                self.emit_gc_nonnull_matches_target(vr, heap, lbl_false)?;
                let vr2 = self.gp_read(val, SCRATCH_GP2);
                self.asm
                    .mov_rm(!self.layout.is_store, SCRATCH_GP2, Mem::base_disp(vr2, 8));
                let dr2 = self.gp_read(desc, SCRATCH_GP1);
                if self.layout.is_store {
                    if dr2 != SCRATCH_GP1 {
                        self.asm.mov_rr(true, SCRATCH_GP1, dr2);
                    }
                    self.asm.shr_imm(true, SCRATCH_GP1, 1);
                    self.asm.cmp_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                } else {
                    self.asm.cmp_rr(true, SCRATCH_GP2, dr2);
                }
                self.asm.jcc(Cond::Ne, lbl_false);
                self.asm.bind(lbl_true);
                let d = self.gp_write_reg(r);
                self.asm.mov_ri32(d, 1);
                self.asm.jmp(lbl_done);
                self.asm.bind(lbl_false);
                self.asm.xor_rr(false, d, d);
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
                let trap = self.trap_ci_lbl();
                let lbl_ok = self.asm.new_label();
                let was_nonnull = self.is_known_nonnull(val);
                if !self.is_known_nonnull(desc) {
                    let dr = self.gp_read(desc, SCRATCH_GP1);
                    self.asm.test_rr(true, dr, dr);
                    self.asm.jcc(Cond::E, trap);
                    self.mark_known_nonnull(desc);
                }
                let vr = self.gp_read(val, SCRATCH_GP2);
                if !was_nonnull {
                    self.asm.test_rr(true, vr, vr);
                    self.asm.jcc(Cond::E, if nullable { lbl_ok } else { trap });
                }
                self.emit_gc_nonnull_matches_target(vr, heap, trap)?;
                let vr2 = self.gp_read(val, SCRATCH_GP2);
                self.asm
                    .mov_rm(!self.layout.is_store, SCRATCH_GP2, Mem::base_disp(vr2, 8));
                let dr2 = self.gp_read(desc, SCRATCH_GP1);
                if self.layout.is_store {
                    if dr2 != SCRATCH_GP1 {
                        self.asm.mov_rr(true, SCRATCH_GP1, dr2);
                    }
                    self.asm.shr_imm(true, SCRATCH_GP1, 1);
                    self.asm.cmp_rr(false, SCRATCH_GP2, SCRATCH_GP1);
                } else {
                    self.asm.cmp_rr(true, SCRATCH_GP2, dr2);
                }
                self.asm.jcc(Cond::Ne, trap);
                self.asm.bind(lbl_ok);
                match (self.loc(val), self.loc(r)) {
                    (Loc::Gp(g), _) => {
                        let d = self.gp_write_reg(r);
                        if d != g {
                            self.asm.mov_rr(true, d, g);
                        }
                        self.gp_commit(r, d);
                    }
                    (_, Loc::Gp(dg)) => {
                        let vr3 = self.gp_read(val, dg);
                        if vr3 != dg {
                            self.asm.mov_rr(true, dg, vr3);
                        }
                        self.gp_commit(r, dg);
                    }
                    _ => {
                        if self.loc(val) != self.loc(r) {
                            let vr3 = self.gp_read(val, SCRATCH_GP1);
                            self.gp_commit(r, vr3);
                        }
                    }
                }
                if !nullable || was_nonnull {
                    self.mark_known_nonnull(val);
                    self.mark_known_nonnull(r);
                }
                if self.is_known_young(val) {
                    self.mark_known_young(r);
                }
            }
            _ => unreachable!("expected a gc opcode"),
        }
        Ok(())
    }
}

/// Computes static non-nullable Wasm-GC SSA values and sound forward RPO cross-block
/// non-null facts (`bb_nonnull_in[bid]`) to eliminate redundant `test r, r; je trap`
/// checks across `br_on_null`, `br_on_non_null`, `ref.is_null`, and dominating dereferences.
pub(super) fn compute_gc_nonnull_info(
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
) -> (Vec<bool>, Vec<Vec<u32>>) {
    const MAX_TRACKED_NN: usize = 32;
    let n_vals = ir.val_tys.len();
    let n_blocks = ir.blocks.len();
    let mut global_nn = vec![false; n_vals];

    let is_nonnull_vt =
        |vt: wtime_types::ValType| matches!(vt, wtime_types::ValType::Ref(rt) if !rt.nullable);

    if let Some(fty) = module.func_type(ir.func_index) {
        for (&pv, &vt) in ir.params.iter().zip(&fty.params) {
            if is_nonnull_vt(vt) {
                global_nn[pv.0 as usize] = true;
            }
        }
    }

    for &bid in &alloc.block_order {
        let bb = &ir.blocks[bid as usize];
        for inst in &bb.insts {
            let Some(res) = inst.res else {
                match inst.op {
                    Op::Call { func, rets, .. } => {
                        if let Some(fty) = module.func_type(func as usize) {
                            for (&rv, &vt) in ir.pool_slice(rets).iter().zip(&fty.results) {
                                if is_nonnull_vt(vt) {
                                    global_nn[rv.0 as usize] = true;
                                }
                            }
                        }
                    }
                    Op::CallIndirect { ci_id, rets, .. } => {
                        if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                            && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                        {
                            for (&rv, &vt) in ir.pool_slice(rets).iter().zip(&fty.results) {
                                if is_nonnull_vt(vt) {
                                    global_nn[rv.0 as usize] = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            };
            let nn = match inst.op {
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
                // Late live-range splitting and select fusion preserve a proven
                // non-null reference when every possible source is non-null.
                Op::Copy(v)
                | Op::AnyConvertExtern(v)
                | Op::ExternConvertAny(v)
                | Op::RefCast {
                    val: v,
                    nullable: true,
                    ..
                }
                | Op::RefCastDescEq {
                    val: v,
                    nullable: true,
                    ..
                } => global_nn[v.0 as usize],
                Op::Select { a, b, .. } | Op::CmpSelect { tv: a, fv: b, .. } => {
                    global_nn[a.0 as usize] && global_nn[b.0 as usize]
                }
                Op::StructGet { ty, field, .. } => {
                    matches!(
                        &module.gc_type(ty).composite,
                        GcCompositeInfo::Struct { fields, .. }
                            if fields.get(field as usize).is_some_and(|f| f.non_null)
                    )
                }
                Op::ArrayGet { ty, .. } => {
                    matches!(
                        module.gc_type(ty).composite,
                        GcCompositeInfo::Array {
                            elem_non_null: true,
                            ..
                        }
                    )
                }
                Op::GlobalGet(g) => module
                    .globals
                    .get(g as usize)
                    .is_some_and(|&(vt, _)| is_nonnull_vt(vt)),
                _ => false,
            };
            if nn {
                global_nn[res.0 as usize] = true;
            }
        }
        match bb.term {
            Term::CallCatch { func, ok_bb, .. } => {
                if let Some(fty) = module.func_type(func as usize) {
                    for (&pv, &vt) in ir.blocks[ok_bb.0 as usize].params.iter().zip(&fty.results) {
                        if is_nonnull_vt(vt) {
                            global_nn[pv.0 as usize] = true;
                        }
                    }
                }
            }
            Term::CallIndirectCatch { ci_id, ok_bb, .. } => {
                if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                    && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                {
                    for (&pv, &vt) in ir.blocks[ok_bb.0 as usize].params.iter().zip(&fty.results) {
                        if is_nonnull_vt(vt) {
                            global_nn[pv.0 as usize] = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut pred_count = vec![0u32; n_blocks];
    for &bid in &alloc.block_order {
        let bb = &ir.blocks[bid as usize];
        match bb.term {
            Term::Jump { target, .. } => pred_count[target.0 as usize] += 1,
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => {
                pred_count[then_bb.0 as usize] += 1;
                pred_count[else_bb.0 as usize] += 1;
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                pred_count[bt.default.0.0 as usize] += 1;
                for &(tbb, _) in &bt.targets {
                    pred_count[tbb.0 as usize] += 1;
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                pred_count[ok_bb.0 as usize] += 1;
                pred_count[catch_bb.0 as usize] += 1;
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }

    let is_nn = |set: &[u32], gnn: &[bool], v: Val| -> bool {
        let idx = v.0 as usize;
        gnn.get(idx).copied().unwrap_or(false) || set.binary_search(&v.0).is_ok()
    };
    let insert_nn = |set: &mut Vec<u32>, gnn: &[bool], v: Val| {
        if gnn.get(v.0 as usize).copied().unwrap_or(false) || set.len() >= MAX_TRACKED_NN {
            return;
        }
        if let Err(pos) = set.binary_search(&v.0) {
            set.insert(pos, v.0);
        }
    };

    let mut pred_seen = vec![0u32; n_blocks];
    let mut bb_in: Vec<Option<Vec<u32>>> = vec![None; n_blocks];
    let mut bb_entry_out = vec![Vec::new(); n_blocks];

    for &bid in &alloc.block_order {
        let mut cur = if pred_count[bid as usize] > 0
            && pred_seen[bid as usize] == pred_count[bid as usize]
        {
            bb_in[bid as usize].take().unwrap_or_default()
        } else {
            Vec::new()
        };
        bb_entry_out[bid as usize] = cur.clone();

        let bb = &ir.blocks[bid as usize];
        for inst in &bb.insts {
            match inst.op {
                Op::StructGet { obj, .. }
                | Op::StructSet { obj, .. }
                | Op::RefGetDesc { obj, .. } => {
                    insert_nn(&mut cur, &global_nn, obj);
                }
                Op::StructNewDesc { desc, .. }
                | Op::StructNewDefaultDesc { desc, .. }
                | Op::RefTestDescEq { desc, .. } => {
                    insert_nn(&mut cur, &global_nn, desc);
                }
                Op::RefCastDescEq {
                    val,
                    desc,
                    nullable: false,
                    ..
                } => {
                    insert_nn(&mut cur, &global_nn, desc);
                    insert_nn(&mut cur, &global_nn, val);
                }
                Op::RefCastDescEq {
                    val,
                    desc,
                    nullable: true,
                    ..
                } => {
                    insert_nn(&mut cur, &global_nn, desc);
                    if is_nn(&cur, &global_nn, val)
                        && let Some(r) = inst.res
                    {
                        insert_nn(&mut cur, &global_nn, r);
                    }
                }
                Op::ArrayGet { arr, .. } | Op::ArraySet { arr, .. } | Op::ArrayLen(arr) => {
                    insert_nn(&mut cur, &global_nn, arr);
                }
                Op::I31GetS(v) | Op::I31GetU(v) => {
                    insert_nn(&mut cur, &global_nn, v);
                }
                Op::RefCast {
                    val,
                    nullable: false,
                    ..
                } => {
                    insert_nn(&mut cur, &global_nn, val);
                }
                Op::RefCast {
                    val,
                    nullable: true,
                    ..
                } => {
                    if is_nn(&cur, &global_nn, val)
                        && let Some(r) = inst.res
                    {
                        insert_nn(&mut cur, &global_nn, r);
                    }
                }
                _ => {}
            }
        }

        let mut contribute = |target: u32, args: ValRange, extra: Option<Val>, base: &[u32]| {
            pred_seen[target as usize] += 1;
            let mut edge_set = base.to_vec();
            if let Some(ev) = extra {
                insert_nn(&mut edge_set, &global_nn, ev);
            }
            if args.len > 0 {
                for (&param, &arg) in ir.blocks[target as usize]
                    .params
                    .iter()
                    .zip(ir.pool_slice(args))
                {
                    if is_nn(&edge_set, &global_nn, arg) {
                        insert_nn(&mut edge_set, &global_nn, param);
                    }
                }
            }
            match &mut bb_in[target as usize] {
                None => bb_in[target as usize] = Some(edge_set),
                Some(existing) => {
                    existing.retain(|v| edge_set.binary_search(v).is_ok());
                }
            }
        };

        match bb.term {
            Term::Jump { target, args } => contribute(target.0, args, None, &cur),
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let else_extra = bb.insts.last().and_then(|last| match last.op {
                    Op::I64Eqz(a) if last.res == Some(cond) => Some(a),
                    _ => None,
                });
                contribute(then_bb.0, then_args, None, &cur);
                contribute(else_bb.0, else_args, else_extra, &cur);
            }
            Term::CmpBranch {
                kind,
                a,
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                let (then_extra, else_extra) = match kind {
                    CmpBranchKind::I64Imm(CmpOp::Eq, 0) => (None, Some(a)),
                    CmpBranchKind::I64Imm(CmpOp::Ne, 0) => (Some(a), None),
                    _ => (None, None),
                };
                contribute(then_bb.0, then_args, then_extra, &cur);
                contribute(else_bb.0, else_args, else_extra, &cur);
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &ir.br_tables[table_idx as usize];
                contribute(bt.default.0.0, bt.default.1, None, &cur);
                for &(tbb, targs) in &bt.targets {
                    contribute(tbb.0, targs, None, &cur);
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                contribute(ok_bb.0, ValRange::EMPTY, None, &cur);
                contribute(catch_bb.0, ValRange::EMPTY, None, &[]);
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }

    (global_nn, bb_entry_out)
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

fn constant_array_bytes(len: Loc, elem_size: u32) -> Option<u32> {
    let Loc::Remat(RematConst::I32(n)) = len else {
        return None;
    };
    let bytes = (n as u32).checked_mul(elem_size)?.checked_add(15)? & !7;
    (bytes <= 65536).then_some(bytes)
}

/// Count only unbatched fixed sites. SCC membership protects all loop body
/// blocks, including latches and conditionals without a loop-header marker.
pub(super) fn non_loop_alloc_blocks(
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
    batches: &[Vec<GcAllocBatchAction>],
) -> Vec<bool> {
    let mut counts = vec![0usize; ir.blocks.len()];
    for sp in &alloc.safepoints {
        let bb = sp.block_id as usize;
        let i = sp.inst_idx as usize;
        let Some(inst) = ir.blocks[bb].insts.get(i) else {
            continue;
        };
        if batches[bb]
            .get(i)
            .is_some_and(|&a| a != GcAllocBatchAction::Normal)
        {
            continue;
        }
        let fixed = match inst.op {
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
        counts[bb] += usize::from(fixed);
    }
    if counts.iter().sum::<usize>() < MIN_NON_LOOP_FIXED_SITES {
        return Vec::new();
    }
    let non_loop = non_loop_blocks(ir);
    if counts
        .iter()
        .zip(&non_loop)
        .filter(|(_, outside)| **outside)
        .map(|(n, _)| n)
        .sum::<usize>()
        < MIN_NON_LOOP_FIXED_SITES
    {
        return Vec::new();
    }
    non_loop
}

pub(super) fn non_loop_blocks(ir: &IrFunc) -> Vec<bool> {
    let edges: Vec<_> = ir
        .blocks
        .iter()
        .map(|bb| {
            let mut succ = Vec::new();
            bb.term
                .for_each_succ(&ir.br_tables, |s| succ.push(s.0 as usize));
            succ
        })
        .collect();
    let Some((cyclic, _)) = crate::x64::opt::try_call_graph_sccs_from_edges(&edges) else {
        return Vec::new();
    };
    cyclic.into_iter().map(|c| !c).collect()
}

/// Precomputes bump-pointer allocation folding batches within one basic block: consecutive
/// fixed GC allocations separated only by pure (trap-free, side-effect-free) instructions and
/// totaling `<= 1024` bytes share a single `alloc_ptr + total <= alloc_limit` check, cold stub,
/// and bump-pointer store. Subsequent objects in the batch derive their pointers via a single
/// `lea [anchor_reg + delta]` from an earlier live in-register object in the batch (zero memory
/// traffic), or fall back to `gc_alloc_ptr - tail_offset` (zero stores).
pub(super) fn compute_gc_alloc_batches(
    bb: &crate::x64::ir::Block,
    bid: u32,
    ir: &IrFunc,
    module: &X64Module,
    alloc: &AllocResult,
) -> Vec<GcAllocBatchAction> {
    const MAX_FOLDED_ALLOC_BYTES: u32 = 1024;
    let n = bb.insts.len();
    if n < 2 {
        return Vec::new();
    }
    let val_used_from = |target: Val, from_idx: usize| -> bool {
        let mut used = false;
        for inst in &bb.insts[from_idx..] {
            inst.op.for_each_use(&ir.val_pool, |u| {
                if u == target {
                    used = true;
                }
            });
            if used {
                return true;
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |u| {
            if u == target {
                used = true;
            }
        });
        used
    };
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
                let mut anchor: Option<(Gp, u32)> = None;
                if let Some(sp) = sp_m {
                    for &(idx_p, off_p) in batch[..m].iter().rev() {
                        let Some(anchor_val) = bb.insts[idx_p].res else {
                            continue;
                        };
                        let Loc::Gp(anchor_reg) = alloc.locs[anchor_val.0 as usize] else {
                            continue;
                        };
                        if !sp.gc_regs.contains(&anchor_reg) {
                            continue;
                        }
                        if !val_used_from(anchor_val, idx_m) {
                            continue;
                        }
                        let clobbered = bb.insts[idx_p + 1..idx_m].iter().any(|mid| {
                            mid.res.is_some_and(|rv| {
                                matches!(alloc.locs[rv.0 as usize], Loc::Gp(g) if g == anchor_reg)
                            })
                        });
                        if !clobbered {
                            anchor = Some((anchor_reg, off_m - off_p));
                            break;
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
