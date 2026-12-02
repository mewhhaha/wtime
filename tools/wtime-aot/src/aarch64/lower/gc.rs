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
    GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GcCanonType, GcCompositeInfo, GcStorageKind,
    X64Module,
};
use crate::x64::opt::CfgDom;
use crate::x64::{
    CtxLayout, HELPER_GC_ARRAY_COPY, HELPER_GC_ARRAY_FILL, HELPER_GC_ARRAY_FILL_RAW,
    HELPER_GC_ARRAY_INIT_DATA, HELPER_GC_ARRAY_INIT_ELEM, HELPER_GC_COLLECT, OFF_SCRATCH_TMP,
    OFF_STORE_CANON_MAP, OFF_STORE_PTR, STORE_OFF_TYPE_DESCS_PTR, TRAP_ALLOC_FAILED,
    TRAP_INDIRECT_CALL, TRAP_OOB,
};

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

    #[inline]
    fn frame_caller_ret_off(&self) -> u32 {
        debug_assert!(self.alloc.has_calls);
        (self.alloc.saved_fp_lr_off + 8) as u32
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
        let frame_caller_ret_off = self.frame_caller_ret_off();
        self.asm.record_safepoint(
            frame_caller_ret_off,
            plan.gc_slots.clone(),
            plan.ext_slots.clone(),
            plan.live_callee_mask,
            plan.pushed_callee_mask,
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
        if self.outline_blocks.get(self.cur_bb as usize) == Some(&true) {
            self.asm.mov_imm64(SGP2, u64::from(size_bytes));
            self.asm
                .bl_reloc(A64RelocTarget::Helper(crate::aarch64::HELPER_STORE_BUMP));
            self.record_gc_safepoint(self.cur_inst)?;
            let trap = self.trap_label(TRAP_ALLOC_FAILED);
            self.asm.cbnz(false, SGP1, trap);
            return Ok(());
        }
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("aarch64: GC alloc without GcCtxLayout")?
            .gc_state_off;
        let lbl_have = self.asm.new_label();
        let trap_alloc = self.trap_label(TRAP_ALLOC_FAILED);
        let sz_i32 =
            i32::try_from(size_bytes).map_err(|_| "aarch64: fixed GC alloc size exceeds i32")?;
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
            self.asm.add_i32_checked(true, SGP2, SGP2, sz_i32, SGP3);
            self.asm
                .ldr_uimm(true, SGP3, SGP1, GC_OFF_ALLOC_LIMIT as u32);
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Ls, lbl_have);
            self.asm.mov_imm64(SGP2, u64::from(size_bytes));
            self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
            self.record_gc_safepoint(self.cur_inst)?;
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
            self.asm.add_i32_checked(true, SGP2, SGP2, sz_i32, SGP3);
            self.asm.bind(lbl_have);
            self.asm.str_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            self.asm.add_i32_checked(true, SGP2, SGP2, -sz_i32, SGP3);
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
        self.asm.add_i32_checked(true, SGP1, SGP2, sz_i32, SGP3);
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
        self.asm.b_cond(Cond::Ls, lbl_have);
        self.asm.mov_imm64(SGP2, u64::from(size_bytes));
        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
        self.record_gc_safepoint(self.cur_inst)?;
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
        self.asm.add_i32_checked(true, SGP1, SGP2, sz_i32, SGP3);
        self.asm.bind(lbl_have);
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        Ok(())
    }

    /// Inline bump-pointer allocation of a dynamic-length GC array (`align8(8 + len * elem_sz)`)
    /// with a cold preserve-all `HELPER_GC_COLLECT` safepoint, preserving ALL allocatable regs.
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
        let gc_off = self
            .layout
            .gc
            .as_ref()
            .ok_or("aarch64: GC array alloc without GcCtxLayout")?
            .gc_state_off;
        let lbl_have = self.asm.new_label();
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
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );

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
            self.asm.b_cond(Cond::Ls, lbl_have);
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
            self.record_gc_safepoint(self.cur_inst)?;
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
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            self.asm.add_r(true, SGP2, SGP2, SGP3);
            self.asm.bind(lbl_have);
            self.asm.str_uimm(true, SGP2, SGP1, GC_OFF_ALLOC_PTR as u32);
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            self.asm.sub_r(true, SGP2, SGP2, SGP3);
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
        self.asm.b_cond(Cond::Ls, lbl_have);
        self.asm.bl_reloc(A64RelocTarget::Helper(HELPER_GC_COLLECT));
        self.record_gc_safepoint(self.cur_inst)?;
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
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );
        self.asm.add_r(true, SGP1, SGP1, SGP2);
        self.asm.bind(lbl_have);
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            gc_off + GC_OFF_ALLOC_PTR,
            SGP3,
        );
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );
        self.asm.sub_r(true, SGP1, SGP1, SGP2);
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP1),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );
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
            GcHeapTarget::Any | GcHeapTarget::Extern | GcHeapTarget::Func | GcHeapTarget::Exn => {}
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn => {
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
            GcHeapTarget::Concrete { canon_id, is_func } => {
                let gt = &self.module.gc_canon_types[canon_id as usize];
                if is_func {
                    if self.layout.is_store {
                        self.asm.ldr_uimm(false, SGP2, val_reg, 16);
                        if gt.is_final {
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
                        if gt.is_final {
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
                        GcCompositeInfo::Func => unreachable!(),
                    };
                    self.asm.tst_imm_low_bits(false, val_reg, 1);
                    self.asm.b_cond(Cond::Ne, lbl_false);
                    self.asm.ldr_uimm(false, SGP2, val_reg, 0);
                    if gt.is_final {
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
        }
        Ok(())
    }

    /// Emits the generational GC card-marking write barrier for `StoreCdylib` on AArch64.
    /// Uses only `SGP1` and `SGP3` (never clobbers `obj_reg`, `val_reg`, or `SGP2`).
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
        if check_null {
            self.asm.cbz(true, obj_reg, lbl_done);
        }
        self.asm.ldr_uimm(true, SGP1, CTX_REG, OFF_STORE_PTR as u32);
        self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_TO_CAP as u32);
        self.asm.cmp_r(true, obj_reg, SGP3);
        self.asm.b_cond(Cond::Hs, lbl_done);
        if let Some(vr) = val_reg
            && vr != SGP1
            && vr != SGP3
        {
            self.asm.cmp_r(true, vr, SGP3);
            self.asm.b_cond(Cond::Lo, lbl_done);
        }
        self.asm.ldr_uimm(true, SGP3, SGP1, GC_OFF_FROM_BASE as u32);
        self.asm.sub_r(true, SGP3, obj_reg, SGP3);
        self.asm.lsr_imm(true, SGP3, SGP3, 9);
        self.asm.ldr_uimm(true, SGP1, SGP1, GC_OFF_TO_BASE as u32);
        self.asm.add_r(true, SGP1, SGP1, SGP3);
        self.asm.movz(false, SGP3, 1, 0);
        self.asm.strb_uimm(SGP3, SGP1, 0);
        self.asm.bind(lbl_done);
    }

    /// Stores a GC struct/array field of `storage` kind from SSA `val` into `[base + off]`.
    /// Must NOT clobber `base` (caller passes `SGP2` or an allocatable GP reg; uses `SGP1`/`SGP3`/`SFP1`).
    fn emit_gc_storage_store(&mut self, base: Reg, off: i32, storage: GcStorageKind, val: Val) {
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
    fn emit_gc_field_load(&mut self, r: Val, base: Reg, off: i32, kind: GcFieldLoadKind) {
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
                    emit_load_off(&mut self.asm, ty, Some(d), None, base, off, SGP3);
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
                    self.emit_gc_storage_store(SGP2, fd.offset as i32, fd.storage, fv);
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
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
            }
            Op::StructGet {
                obj,
                ty,
                field,
                kind,
            } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let foff = match &gt.composite {
                    GcCompositeInfo::Struct { fields, .. } => fields[field as usize].offset as i32,
                    _ => return Err("aarch64: StructGet on non-struct type".into()),
                };
                let or = self.gp_read(obj, SGP2);
                self.emit_gc_null_check(or);
                self.emit_gc_field_load(r, or, foff, kind);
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
                self.emit_gc_storage_store(or, fd.offset as i32, fd.storage, val);
                if matches!(fd.storage, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !matches!(
                        self.loc(val),
                        A64Loc::Remat(A64RematConst::I32(0) | A64RematConst::I64(0))
                    )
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
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNew on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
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
            }
            Op::ArrayNewDefault { ty, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNewDefault on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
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
            }
            Op::ArrayNewFixed { ty, elems } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNewFixed on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
                let evals = self.ir.pool_slice(elems).to_vec();
                let byte_size = u32::try_from((8usize + evals.len() * (elem_sz as usize) + 7) & !7)
                    .map_err(|_| "aarch64: ArrayNewFixed byte size exceeds u32")?;
                self.emit_gc_alloc_fixed(byte_size)?;
                self.emit_write_gc_header(SGP2, gt, false);
                self.asm.mov_imm32(SGP1, evals.len() as u32);
                self.asm.str_uimm(false, SGP1, SGP2, 4);
                for (i, &ev) in evals.iter().enumerate() {
                    self.emit_gc_storage_store(SGP2, 8 + (i as i32) * (elem_sz as i32), elem, ev);
                }
                let d = self.gp_write_reg(r);
                if d != SGP2 {
                    self.asm.mov_r(true, d, SGP2);
                }
                self.gp_commit(r, d);
            }
            Op::ArrayNewData { ty, data, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayNewData on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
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
            }
            Op::ArrayNewElem { ty, elem, src, len } => {
                let r = res.unwrap();
                let gt = self.module.gc_type(ty);
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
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
                let elem_sz = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
                    _ => return Err("aarch64: ArrayGet on non-array type".into()),
                };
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
                self.emit_gc_field_load(r, SGP2, 0, kind);
            }
            Op::ArraySet {
                arr,
                idx,
                val,
                ty,
                checked,
            } => {
                let gt = self.module.gc_type(ty);
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArraySet on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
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
                self.emit_gc_storage_store(SGP2, 0, elem, val);
                if self.layout.is_store
                    && matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && !matches!(
                        self.loc(val),
                        A64Loc::Remat(A64RematConst::I32(0) | A64RematConst::I64(0))
                    )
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
                let elem = match gt.composite {
                    GcCompositeInfo::Array { elem, .. } => elem,
                    _ => return Err("aarch64: ArrayFill on non-array type".into()),
                };
                let elem_sz = elem.byte_size();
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
                    && !matches!(
                        self.loc(val),
                        A64Loc::Remat(A64RematConst::I32(0) | A64RematConst::I64(0))
                    )
                {
                    self.emit_store_gc_write_barrier(Reg::X0, Some(Reg::X2), true);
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
                    GcCompositeInfo::Array { elem, .. } => (elem, elem.byte_size()),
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
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef) {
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
                    GcCompositeInfo::Array { elem, .. } => elem.byte_size(),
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
                ) {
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
            }
            _ => unreachable!("expected gc IR op"),
        }
        Ok(())
    }
}

/// Returns the checked operand and whether continuing proves it non-null.
fn gc_null_check_input(op: Op) -> Option<(Val, bool)> {
    Some(match op {
        Op::StructGet { obj, .. } | Op::StructSet { obj, .. } => (obj, true),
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
    let mut has_null_checks = false;
    for inst in ir.blocks.iter().flat_map(|bb| &bb.insts) {
        has_null_checks |= gc_null_check_input(inst.op).is_some();
        if let Some(res) = inst.res
            && matches!(
                inst.op,
                Op::FuncRef(_)
                    | Op::GcConstI31(_)
                    | Op::ExternConstI31(_)
                    | Op::RefI31(_)
                    | Op::StructNew { .. }
                    | Op::StructNewDefault(_)
                    | Op::ArrayNew { .. }
                    | Op::ArrayNewDefault { .. }
                    | Op::ArrayNewFixed { .. }
                    | Op::ArrayNewData { .. }
                    | Op::ArrayNewElem { .. }
                    | Op::RefCast {
                        nullable: false,
                        ..
                    }
            )
        {
            let (word, mask) = bit(res);
            always_nonnull[word] |= mask;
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

fn constant_array_bytes(len: A64Loc, elem_bytes: u32) -> Option<u32> {
    let A64Loc::Remat(A64RematConst::I32(n)) = len else {
        return None;
    };
    let bytes = (n as u32).checked_mul(elem_bytes)?.checked_add(15)? & !7;
    (bytes <= 65536).then_some(bytes)
}

pub(super) fn outline_fixed_alloc_blocks(
    ir: &IrFunc,
    alloc: &A64AllocResult,
    layout: &CtxLayout,
    module: &X64Module,
) -> Vec<bool> {
    if !layout.is_store || !ir.uses_gc {
        return Vec::new();
    }
    if module.is_squid_cold(ir.func_index - module.imports.len()) {
        return vec![true; ir.blocks.len()];
    }

    const MIN_SITES: usize = 8;
    if !alloc.optimize_for_size && alloc.safepoints.len() < MIN_SITES {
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
        Op::StructNew { .. }
        | Op::StructNewDefault(_)
        | Op::ArrayNewFixed { .. }
        | Op::AnyConvertExtern(_) => true,
        Op::ArrayNew { ty, len, .. }
        | Op::ArrayNewDefault { ty, len }
        | Op::ArrayNewData { ty, len, .. }
        | Op::ArrayNewElem { ty, len, .. } => {
            matches!(module.gc_type(ty).composite, GcCompositeInfo::Array { elem, .. }
                if constant_array_bytes(alloc.locs[len.0 as usize],elem.byte_size()).is_some())
        }
        _ => false,
    };
    if !alloc.optimize_for_size
        && alloc
            .block_order
            .iter()
            .copied()
            .filter(|&b| !cyclic[b as usize])
            .flat_map(|b| &ir.blocks[b as usize].insts)
            .filter(|i| fixed(i))
            .take(MIN_SITES)
            .count()
            < MIN_SITES
    {
        return Vec::new();
    }
    cyclic.into_iter().map(|c| !c).collect()
}
