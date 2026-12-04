//! Branches, calls, exceptions, and function exits.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{
    CTX_REG, Fragment, LowerA64, MEM_BASE_REG, MEM_LEN_REG, SFP1, SFP2, SGP1, SGP2, SGP3,
    emit_load_off, emit_store_off,
};
use crate::aarch64::asm::{A64RelocTarget, Cond, Label, Reg};
use crate::aarch64::regalloc::{A64AbiSlot, layout_args, layout_rets};
use crate::x64::ir::{CmpBranchKind, ContResumeKind, Op, Term, Ty, Val, ValRange};
use crate::x64::module::GC_DISPLAY_LEN;
use crate::x64::regalloc::cont_op_buf_words;
use crate::x64::{
    HELPER_STORE_CONT_OP, HELPER_STORE_EXN_ALLOC, INTERNAL_EXN_SIGNAL, OFF_MEM_BASE,
    OFF_MEM_RESERVE_BYTES, OFF_RET_SPILL_PTR, OFF_SCRATCH_TMP, OFF_STORE_CANON_MAP,
    OFF_STORE_FUNC_REFS, OFF_STORE_PTR, OFF_STORE_TABLE_DESCS, OFF_STORE_TAG_IDS,
    STORE_CONT_OP_BIND, STORE_CONT_OP_NEW, STORE_CONT_OP_RESUME, STORE_CONT_OP_RESUME_THROW,
    STORE_CONT_OP_RESUME_THROW_REF, STORE_CONT_OP_SUSPEND, STORE_CONT_OP_SWITCH,
    STORE_OFF_EXN_ACTIVE, STORE_OFF_RET_SPILL_PTR, STORE_OFF_TYPE_DESCS_PTR, TRAP_ALLOC_FAILED,
    TRAP_INDIRECT_CALL, TRAP_TABLE_OOB, TRAP_UNREACHABLE,
};

impl<'a> LowerA64<'a> {
    pub(super) fn trap_label(&mut self, code: u8) -> Label {
        if let Some(&(_, label)) = self.trap_stubs.iter().find(|&&(c, _)| c == code) {
            return label;
        }
        let label = self.asm.label_in(Fragment::Cold);
        self.trap_stubs.push((code, label));
        label
    }

    pub(super) fn trap_prop_lbl(&mut self) -> Label {
        *self
            .trap_prop
            .get_or_insert_with(|| self.asm.label_in(Fragment::Cold))
    }

    pub(super) fn trap_interrupt_lbl(&mut self) -> Label {
        *self
            .trap_interrupt
            .get_or_insert_with(|| self.asm.label_in(Fragment::Cold))
    }

    /// Decrements shared Store-wide `[[CTX_REG + OFF_STORE_PTR] + STORE_OFF_FUEL]` (`i64`) by
    /// `cost` (`1..=i32::MAX`), branching to a cold `HELPER_STORE_FUEL_YIELD` stub when remaining
    /// fuel is `< cost` while leaving the stored fuel counter intact on trap (or retrying
    /// transparently if `fuel_yield_fn` refills fuel and returns `0`). Clobbers `SGP1`, `SGP3`
    /// (and `SGP2` if `cost > 4095`), and NZCV only.
    pub(super) fn emit_fuel_check(&mut self, bb: u32, cost: u32) {
        let cost = cost.clamp(1, i32::MAX as u32);
        let retry_lbl = self.asm.new_label();
        let slow_lbl = self.asm.new_label();
        self.asm.bind(retry_lbl);
        self.asm.ldr_uimm(true, SGP3, CTX_REG, OFF_STORE_PTR as u32);
        self.asm
            .ldr_uimm(true, SGP1, SGP3, crate::x64::STORE_OFF_FUEL as u32);
        if cost <= 4095 {
            self.asm.cmp_imm(true, SGP1, cost as u16);
            self.asm.b_cond(Cond::Lt, slow_lbl);
            self.asm.sub_imm(true, SGP1, SGP1, cost as u16);
        } else {
            self.asm.mov_imm32(SGP2, cost);
            self.asm.cmp_r(true, SGP1, SGP2);
            self.asm.b_cond(Cond::Lt, slow_lbl);
            self.asm.sub_r(true, SGP1, SGP1, SGP2);
        }
        self.asm
            .str_uimm(true, SGP1, SGP3, crate::x64::STORE_OFF_FUEL as u32);
        self.fuel_yield_stubs.push(super::ColdFuelStub {
            slow_lbl,
            retry_lbl,
            bb,
            cost,
        });
    }

    pub(super) fn epilogue_ok_lbl(&mut self) -> Label {
        *self
            .epilogue_ok
            .get_or_insert_with(|| self.asm.label_in(Fragment::Entry))
    }

    pub(super) fn epilogue_trap_lbl(&mut self) -> Label {
        *self
            .epilogue_trap
            .get_or_insert_with(|| self.asm.label_in(Fragment::Cold))
    }

    /// Publishes caller's overflow return buffer pointer (`reg`, must not be `SGP3`).
    fn emit_publish_ret_spill(&mut self, reg: Reg) {
        if self.layout.is_store {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_STORE_PTR,
                SGP3,
            );
            emit_store_off(
                &mut self.asm,
                Ty::I64,
                Some(reg),
                None,
                SGP3,
                STORE_OFF_RET_SPILL_PTR,
                SGP3,
            );
        } else {
            emit_store_off(
                &mut self.asm,
                Ty::I64,
                Some(reg),
                None,
                CTX_REG,
                OFF_RET_SPILL_PTR,
                SGP3,
            );
        }
    }

    /// Normal callees read overflow arguments from their caller's native frame.
    /// Tail callees consume a Store-owned buffer before the next safepoint or call.
    fn emit_store_overflow_args(&mut self, bytes: i32, tail: bool) {
        if !self.layout.is_store || bytes == 0 {
            return;
        }
        self.asm.ldr_uimm(true, SGP2, CTX_REG, OFF_STORE_PTR as u32);
        if tail {
            self.asm
                .ldr_uimm(true, SGP1, SGP2, crate::x64::STORE_OFF_TAIL_ARG_BUF as u32);
            self.asm
                .str_uimm(true, SGP1, SGP2, crate::x64::STORE_OFF_ARG_SPILL_PTR as u32);
            for off in (0..bytes).step_by(8) {
                emit_load_off(&mut self.asm, Ty::I64, Some(SGP2), None, Reg::SP, off, SGP3);
                emit_store_off(&mut self.asm, Ty::I64, Some(SGP2), None, SGP1, off, SGP3);
            }
        } else {
            self.asm.add_i32_checked(true, SGP1, Reg::SP, 0, SGP3);
            self.asm
                .str_uimm(true, SGP1, SGP2, crate::x64::STORE_OFF_ARG_SPILL_PTR as u32);
        }
    }

    fn emit_store_call_import(&mut self, f: u32, tail: bool) {
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            CTX_REG,
            OFF_STORE_FUNC_REFS,
            SGP3,
        );
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(SGP2),
            None,
            SGP2,
            (f as i32) * 8,
            SGP3,
        );
        self.emit_store_funcref_call(tail);
    }

    /// Dispatch the resolved StoreFuncRef in SGP2, preserving Wasm argument registers.
    fn emit_store_funcref_call(&mut self, tail: bool) {
        if !tail {
            self.emit_store_save_ctx();
        }
        self.asm.ldr_uimm(true, SGP1, SGP2, 0);
        self.asm.ldr_uimm(true, CTX_REG, SGP2, 8);
        self.asm
            .ldr_uimm(true, MEM_BASE_REG, CTX_REG, OFF_MEM_BASE as u32);
        self.asm
            .ldr_uimm(true, SGP2, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
        self.asm.ldr_uimm(true, MEM_LEN_REG, SGP2, 8);
        if !tail {
            self.asm.blr(SGP1);
        }
    }

    fn emit_store_save_ctx(&mut self) {
        if self.layout.store_context_restore == crate::x64::StoreContextRestore::Shared {
            return;
        }
        self.save_ctx_slot();
    }

    pub(super) fn save_ctx_slot(&mut self) {
        let slot = self
            .alloc
            .store_saved_ctx_off
            .expect("Store call context slot");
        emit_store_off(
            &mut self.asm,
            Ty::I64,
            Some(CTX_REG),
            None,
            Reg::SP,
            slot,
            SGP3,
        );
    }

    /// Restores caller's `X28`, `X27`, and `X26` immediately after a cross-module or indirect call.
    /// Uses ONLY `X28, X27, X26, SGP2, SGP3` — preserves `W16` (`SGP1` trap code) and all return regs!
    fn emit_store_restore_ctx(&mut self) {
        if self.layout.store_context_restore == crate::x64::StoreContextRestore::Shared {
            // Fragment-local BL uses LR and leaves SP at the caller's frame base.
            let stub = *self
                .restore_ctx_stub
                .get_or_insert_with(|| self.asm.active.new_label());
            self.asm.active.bl_label(stub);
        } else {
            self.restore_ctx_from_slot();
        }
    }

    pub(super) fn finish_restore_ctx_stub(&mut self) {
        if let Some(label) = self.restore_ctx_stub.take() {
            self.asm.active.bind(label);
            self.restore_ctx_from_slot();
            self.asm.ret();
        }
    }

    fn restore_ctx_from_slot(&mut self) {
        let slot = self
            .alloc
            .store_saved_ctx_off
            .expect("store_saved_ctx_off missing");
        emit_load_off(
            &mut self.asm,
            Ty::I64,
            Some(CTX_REG),
            None,
            Reg::SP,
            slot,
            SGP3,
        );
        if self.module.memory.is_none() {
            return;
        }
        self.asm
            .ldr_uimm(true, MEM_BASE_REG, CTX_REG, OFF_MEM_BASE as u32);
        self.asm
            .ldr_uimm(true, SGP2, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
        self.asm.ldr_uimm(true, MEM_LEN_REG, SGP2, 8);
    }

    fn emit_epilogue_teardown(&mut self) -> super::driver::EpilogueCfi {
        let mut fi = 0usize;
        let fps = &self.alloc.used_callee_fp;
        while fi < fps.len() {
            let off = self.alloc.saved_fp_base + (fi as i32) * 16;
            if fi + 1 < fps.len() && (off & 15) == 0 && (-1024..=1008).contains(&off) {
                self.asm.ldp_q(fps[fi], fps[fi + 1], Reg::SP, off);
                fi += 2;
            } else {
                emit_load_off(
                    &mut self.asm,
                    Ty::V128,
                    None,
                    Some(fps[fi]),
                    Reg::SP,
                    off,
                    SGP3,
                );
                fi += 1;
            }
        }
        let mut gp_off = self.saved_gp_base;
        let mut regs = self.used_callee_gp.iter().rev().copied();
        while let Some(low) = regs.next() {
            if gp_off <= 504
                && let Some(high) = regs.next()
            {
                self.asm.ldp_x(low, high, Reg::SP, gp_off);
                gp_off += 16;
            } else {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(low),
                    None,
                    Reg::SP,
                    gp_off,
                    SGP3,
                );
                gp_off += 8;
            }
        }
        let pre_fp_lr_restore = if self.alloc.has_calls {
            let pre = self.asm.pos() as u32;
            let fp_lr_off = self.saved_fp_lr_off;
            if (fp_lr_off & 7) == 0 && (-512..=504).contains(&fp_lr_off) {
                self.asm.ldp_x(Reg::FP, Reg::LR, Reg::SP, fp_lr_off);
            } else {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::FP),
                    None,
                    Reg::SP,
                    fp_lr_off,
                    SGP3,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(Reg::LR),
                    None,
                    Reg::SP,
                    fp_lr_off + 8,
                    SGP3,
                );
            }
            Some(pre)
        } else {
            None
        };
        let post_reg_restore = self.asm.pos() as u32;
        let mut mid_sp_restore = None;
        if self.frame_size > 0 {
            let abs = self.frame_size.unsigned_abs();
            let before_sp = self.asm.pos() as u32;
            self.asm
                .add_i32_checked(true, Reg::SP, Reg::SP, self.frame_size, SGP3);
            if (4096..(1 << 24)).contains(&abs) && (abs & 0xfff) != 0 {
                // `add_i32_checked` emitted `add sp, sp, #hi, lsl #12` (4B) + `add sp, sp, #lo` (4B).
                mid_sp_restore = Some((before_sp + 4, abs & 0xfff));
            }
        }
        let post_sp_restore = self.asm.pos() as u32;
        super::driver::EpilogueCfi {
            pre_fp_lr_restore,
            post_reg_restore,
            mid_sp_restore,
            post_sp_restore,
        }
    }

    pub(super) fn emit_epilogue_body(&mut self) -> super::driver::EpilogueCfi {
        let cfi = self.emit_epilogue_teardown();
        self.asm.ret();
        cfi
    }

    pub(super) fn emit_edge_moves(&mut self, target_bb: u32, args: ValRange) {
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        if params.is_empty() || self.trap_block_codes[target_bb as usize].is_some() {
            return;
        }
        let mut moves = Vec::with_capacity(params.len());
        for (&p, &a) in params.iter().zip(arg_vals) {
            moves.push((
                MoveLoc::from(self.loc(p)),
                MoveLoc::from(self.loc(a)),
                self.ty(p),
            ));
        }
        emit_parallel_moves(&mut self.asm, &moves);
    }

    fn edge_has_moves(&self, target_bb: u32, args: ValRange) -> bool {
        if args.len == 0 || self.trap_block_codes[target_bb as usize].is_some() {
            return false;
        }
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        params
            .iter()
            .zip(arg_vals)
            .any(|(&p, &a)| self.loc(p) != self.loc(a))
    }

    fn pgo_cond_edges_for_cur_bb(&self) -> (Option<u32>, Option<u32>) {
        let Some(ref pgo) = self.layout.pgo_gen else {
            return (None, None);
        };
        let bi = self.ir.func_index.saturating_sub(self.module.imports.len());
        pgo.func_cond_edges
            .get(bi)
            .and_then(|v| v.get(self.cur_bb as usize))
            .copied()
            .unwrap_or((None, None))
    }

    pub(super) fn emit_pgo_edge_inc(&mut self, edge_id: u32) -> Result<(), String> {
        if let Some(ref pgo) = self.layout.pgo_gen {
            let off = (crate::pgo::WTPGO2_HEADER_BYTES as u64)
                + u64::from(pgo.n_defs) * 8
                + u64::from(pgo.n_ci_sites) * (crate::pgo::WTPGO2_CI_SITE_BYTES as u64)
                + u64::from(edge_id) * (crate::pgo::WTPGO2_EDGE_ENTRY_BYTES as u64)
                + 12;
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                pgo.ctx_ptr_off,
                SGP3,
            );
            self.asm.mov_imm64(SGP3, off);
            self.asm.add_r(true, SGP1, SGP1, SGP3);
            self.asm.ldr_uimm(true, SGP2, SGP1, 0);
            self.asm.add_imm(true, SGP2, SGP2, 1);
            self.asm.str_uimm(true, SGP2, SGP1, 0);
        }
        Ok(())
    }

    fn edge_target_label(&mut self, target_bb: u32, args: ValRange) -> Label {
        self.edge_target_label_with_pgo(target_bb, args, None)
    }

    fn edge_target_label_with_pgo(
        &mut self,
        target_bb: u32,
        args: ValRange,
        pgo_edge: Option<u32>,
    ) -> Label {
        if pgo_edge.is_none() && !self.edge_has_moves(target_bb, args) {
            self.bb_labels[target_bb as usize]
        } else {
            let key = (target_bb, args.start, args.len, pgo_edge);
            if let Some(&lbl) = self.edge_tramp_cache.get(&key) {
                return lbl;
            }
            let lbl = self.asm.label_in(Fragment::Cold);
            self.edge_tramps.push((lbl, target_bb, args, pgo_edge));
            self.edge_tramp_cache.insert(key, lbl);
            lbl
        }
    }

    /// Resolves and dispatches `call_indirect` (static `.rodata`, dynamic `Ctx` table, 32-bit or
    /// `table64`) or typed `call_ref` for `ci_id`.
    /// On `is_tail_jump`, leaves resolved target PC in `SGP1` (`X16`); otherwise emits `blr SGP1`.
    /// Returns `false` if a statically empty table branched unconditionally to `TRAP_INDIRECT_CALL`.
    fn emit_ci_dispatch(&mut self, ci_id: u32, is_tail_jump: bool) -> bool {
        let ci = self.layout.ci_tables[ci_id as usize];
        let toob = self.trap_label(TRAP_TABLE_OOB);
        let bad = self.trap_label(TRAP_INDIRECT_CALL);
        if self.layout.is_store {
            if ci.is_call_ref {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP2),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                self.asm.cbz(true, SGP2, bad);
                self.emit_speculation_barrier();
                self.emit_store_funcref_call(is_tail_jump);
                return true;
            }
            // `call_indirect` through `OFF_STORE_TABLE_DESCS[table_idx]` using ONLY SGP1/SGP2/SGP3!
            let tbl = ci.dyn_table_desc_off;
            emit_load_off(
                &mut self.asm,
                if ci.table_is64 { Ty::I64 } else { Ty::I32 },
                Some(SGP2),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                OFF_STORE_TABLE_DESCS,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                SGP1,
                tbl * 8,
                SGP3,
            );
            self.asm.ldr_uimm(false, SGP3, SGP1, 8); // cur_len zero-extended to u64
            self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
            self.asm.b_cond(Cond::Hs, toob);
            self.emit_speculation_barrier();
            self.asm.ldr_uimm(true, SGP1, SGP1, 0); // table elements ptr
            self.asm.ldr_reg_scaled(true, SGP2, SGP1, SGP2, true); // *const StoreFuncRef
            self.asm.cbz(true, SGP2, bad);
            self.emit_speculation_barrier();
            // Verify `StoreFuncRef.canon_type_id <: exp_gt` keeping `SGP2` intact!
            let exp_ty = self.module.ci_sigs[ci_id as usize].type_idx;
            let exp_gt = self.module.gc_type(exp_ty);
            self.asm.ldr_uimm(false, SGP3, SGP2, 16); // actual_cid
            if exp_gt.is_final {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_CANON_MAP,
                    SGP1,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(SGP1),
                    None,
                    SGP1,
                    (exp_gt.canon_id as i32) * 4,
                    SGP1,
                );
                self.asm.cmp_r(false, SGP3, SGP1);
                self.asm.b_cond(Cond::Ne, bad);
            } else {
                self.asm.lsl_imm(true, SGP3, SGP3, 6); // actual_cid * 64
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_PTR,
                    SGP1,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    SGP1,
                    STORE_OFF_TYPE_DESCS_PTR,
                    SGP1,
                );
                self.asm.add_r(true, SGP3, SGP1, SGP3); // &StoreTypeDesc[actual_cid]
                if (exp_gt.depth as usize) < GC_DISPLAY_LEN {
                    self.asm.ldr_uimm(false, SGP3, SGP3, 16 + exp_gt.depth * 4);
                } else {
                    self.asm.ldr_uimm(false, SGP1, SGP3, 8); // actual_depth
                    if exp_gt.depth < 4096 {
                        self.asm.cmp_imm(false, SGP1, exp_gt.depth as u16);
                    } else {
                        // Save SGP2 temporarily? Use OFF_SCRATCH_TMP (already consumed!).
                        emit_store_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            CTX_REG,
                            OFF_SCRATCH_TMP,
                            SGP2,
                        );
                        self.asm.mov_imm32(SGP2, exp_gt.depth);
                        self.asm.cmp_r(false, SGP1, SGP2);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            CTX_REG,
                            OFF_SCRATCH_TMP,
                            SGP1,
                        );
                    }
                    self.asm.b_cond(Cond::Lo, bad);
                    self.asm.ldr_uimm(true, SGP3, SGP3, 56); // supertypes_all_ptr
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP3),
                        None,
                        SGP3,
                        (exp_gt.depth as i32) * 4,
                        SGP1,
                    );
                }
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_CANON_MAP,
                    SGP1,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(SGP1),
                    None,
                    SGP1,
                    (exp_gt.canon_id as i32) * 4,
                    SGP1,
                );
                self.asm.cmp_r(false, SGP3, SGP1);
                self.asm.b_cond(Cond::Ne, bad);
            }
            self.emit_speculation_barrier();
            self.emit_store_funcref_call(is_tail_jump);
            return true;
        }
        if ci.is_call_ref {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
            self.asm.cbz(true, SGP2, bad);
            self.emit_speculation_barrier();
            self.asm.sub_imm(true, SGP2, SGP2, 1);
            self.asm
                .adr_reloc(SGP1, A64RelocTarget::Rodata(self.layout.func_addr_ro_off));
            self.asm.ldrsw_reg_scaled(SGP3, SGP1, SGP2, true);
            self.asm.add_r(true, SGP1, SGP1, SGP3);
            if !is_tail_jump {
                self.asm.blr(SGP1);
            }
            return true;
        }
        emit_load_off(
            &mut self.asm,
            if ci.table_is64 { Ty::I64 } else { Ty::I32 },
            Some(SGP2),
            None,
            CTX_REG,
            OFF_SCRATCH_TMP,
            SGP3,
        );
        if ci.dyn_table_desc_off >= 0 {
            emit_load_off(
                &mut self.asm,
                Ty::I32,
                Some(SGP3),
                None,
                CTX_REG,
                ci.dyn_table_desc_off + 8,
                SGP1,
            );
            self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
            self.asm.b_cond(Cond::Hs, toob);
            self.emit_speculation_barrier();
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP1),
                None,
                CTX_REG,
                ci.dyn_table_desc_off,
                SGP3,
            );
            self.asm.ldr_reg_scaled(true, SGP2, SGP1, SGP2, true);
            self.asm.cbz(true, SGP2, bad);
            self.emit_speculation_barrier();
            self.asm.sub_imm(true, SGP2, SGP2, 1);
            self.asm
                .adr_reloc(SGP1, A64RelocTarget::Rodata(self.layout.func_sig_ro_off));
            self.asm.ldr_reg_scaled(false, SGP3, SGP1, SGP2, true);
            self.asm.mov_imm32(SGP1, ci.canon_sig);
            self.asm.cmp_r(false, SGP3, SGP1);
            self.asm.b_cond(Cond::Ne, bad);
            self.emit_speculation_barrier();
            self.asm
                .adr_reloc(SGP1, A64RelocTarget::Rodata(self.layout.func_addr_ro_off));
            self.asm.ldrsw_reg_scaled(SGP3, SGP1, SGP2, true);
            self.asm.add_r(true, SGP1, SGP1, SGP3);
            if !is_tail_jump {
                self.asm.blr(SGP1);
            }
            return true;
        }
        self.asm.mov_imm32(SGP3, ci.table_len);
        self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
        self.asm.b_cond(Cond::Hs, toob);
        self.emit_speculation_barrier();
        if ci.span == 0 {
            self.asm.b(bad);
            return false;
        }
        if ci.min_slot > 0 {
            self.asm.mov_imm32(SGP3, ci.min_slot);
            self.asm.sub_r(false, SGP2, SGP2, SGP3);
        }
        self.asm.mov_imm32(SGP3, ci.span);
        self.asm.cmp_r(false, SGP2, SGP3);
        self.asm.b_cond(Cond::Hs, bad);
        self.emit_speculation_barrier();
        self.asm
            .adr_reloc(SGP1, A64RelocTarget::Rodata(ci.rodata_off));
        self.asm.ldrsw_reg_scaled(SGP3, SGP1, SGP2, true);
        self.asm.cbz(true, SGP3, bad);
        self.emit_speculation_barrier();
        self.asm.add_r(true, SGP1, SGP1, SGP3);
        if !is_tail_jump {
            self.asm.blr(SGP1);
        }
        true
    }

    fn emit_call_abi(
        &mut self,
        args: ValRange,
        rets: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
    ) -> Result<(), String> {
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let ity = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            let ir = self.gp_read(idx_val, SGP2);
            emit_store_off(
                &mut self.asm,
                ity,
                Some(ir),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
        }
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                    A64AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
            self.emit_store_overflow_args(arg_layout.stack_bytes, false);
        }

        let ret_vals = self.ir.pool_slice(rets);
        let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
        let ret_layout = layout_rets(&ret_tys)?;
        if ret_layout.stack_bytes > 0 {
            self.asm
                .add_i32_checked(true, SGP1, Reg::SP, self.alloc.ret_buf_off, SGP3);
            self.emit_publish_ret_spill(SGP1);
        }

        let mut need_store_restore = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                need_store_restore = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    need_store_restore = true;
                }
                self.asm.bl_reloc(A64RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            need_store_restore = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if need_store_restore {
            self.emit_store_restore_ctx();
        }

        // Check trap in W16.
        let prop = self.trap_prop_lbl();
        self.asm.cbnz(false, SGP1, prop);

        if !ret_vals.is_empty() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                    A64AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
                };
                moves.push((MoveLoc::from(self.loc(rv)), src, ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_call_catch_abi(
        &mut self,
        args: ValRange,
        ok_bb: crate::x64::ir::BlockId,
        catch_bb: crate::x64::ir::BlockId,
        catch_args: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
        next_bb: Option<u32>,
    ) -> Result<(), String> {
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let ity = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            let ir = self.gp_read(idx_val, SGP2);
            emit_store_off(
                &mut self.asm,
                ity,
                Some(ir),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
        }
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                    A64AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
            self.emit_store_overflow_args(arg_layout.stack_bytes, false);
        }

        let ret_vals = self.ir.blocks[ok_bb.0 as usize].params.clone();
        let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
        let ret_layout = layout_rets(&ret_tys)?;
        if ret_layout.stack_bytes > 0 {
            self.asm
                .add_i32_checked(true, SGP1, Reg::SP, self.alloc.ret_buf_off, SGP3);
            self.emit_publish_ret_spill(SGP1);
        }

        let mut need_store_restore = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                need_store_restore = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    need_store_restore = true;
                }
                self.asm.bl_reloc(A64RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            need_store_restore = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if need_store_restore {
            self.emit_store_restore_ctx();
        }

        let lbl_ok = self.asm.new_label();
        let prop = self.trap_prop_lbl();
        let catch_lbl = self.edge_target_label(catch_bb.0, catch_args);
        self.asm.cbz(false, SGP1, lbl_ok);
        self.asm
            .cmp_imm(false, SGP1, u16::from(crate::x64::INTERNAL_EXN_SIGNAL));
        self.asm.b_cond(Cond::Eq, catch_lbl);
        self.asm.b(prop);
        self.asm.bind(lbl_ok);

        if !ret_vals.is_empty() && self.trap_block_codes[ok_bb.0 as usize].is_none() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                    A64AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
                };
                moves.push((MoveLoc::from(self.loc(rv)), src, ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if next_bb != Some(ok_bb.0) {
            self.asm.b(self.bb_labels[ok_bb.0 as usize]);
        }
        Ok(())
    }

    fn emit_tail_call(
        &mut self,
        args: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
    ) -> Result<(), String> {
        let param_tys: Vec<Ty> = self.ir.params.iter().map(|&pv| self.ty(pv)).collect();
        let self_param_stack = layout_args(&param_tys)?.stack_bytes;
        let arg_vals = self.ir.pool_slice(args);
        let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
        let arg_layout = layout_args(&arg_tys)?;
        let can_tail_jump = self.layout.is_store || arg_layout.stack_bytes <= self_param_stack;

        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let ity = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            let ir = self.gp_read(idx_val, SGP2);
            emit_store_off(
                &mut self.asm,
                ity,
                Some(ir),
                None,
                CTX_REG,
                OFF_SCRATCH_TMP,
                SGP3,
            );
        }

        if can_tail_jump {
            // True O(1)-stack tail call: overwrite incoming stack-arg slots at `[sp + frame_size + off]`,
            // resolve indirect target into SGP1 (X16, preserved across epilogue teardown), tear down
            // our frame (restoring LR if saved), and branch directly with `b` / `br X16`!
            if !arg_vals.is_empty() {
                let mut moves = Vec::with_capacity(arg_vals.len());
                for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                    let dst = match slot {
                        A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                        A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                        A64AbiSlot::Stack(off) if self.layout.is_store => MoveLoc::Stack(off),
                        A64AbiSlot::Stack(off) => MoveLoc::Stack(self.frame_size + off),
                    };
                    moves.push((dst, MoveLoc::from(self.loc(av)), ty));
                }
                emit_parallel_moves(&mut self.asm, &moves);
                self.emit_store_overflow_args(arg_layout.stack_bytes, true);
            }
            let direct_local = direct_func
                .filter(|&f| !self.layout.is_store || f as usize >= self.module.imports.len());
            if let Some(f) = direct_func.filter(|_| direct_local.is_none()) {
                self.emit_store_call_import(f, true);
            }
            if let Some((ci_id, _)) = ci_idx
                && !self.emit_ci_dispatch(ci_id, true)
            {
                return Ok(());
            }
            if let Some(saved_off) = self.alloc.saved_ret_ptr_off {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP2),
                    None,
                    Reg::SP,
                    saved_off,
                    SGP3,
                );
                self.emit_publish_ret_spill(SGP2);
            }
            self.emit_epilogue_teardown();
            if let Some(f) = direct_local {
                self.asm.b_reloc(A64RelocTarget::Func(f));
            } else {
                self.asm.br(SGP1);
            }
            return Ok(());
        }

        // Growing-arity or cross-module StoreCdylib fallback: emit normal `bl`/`blr`
        // forwarding caller's overflow return buffer pointer, then jump to epilogue.
        if !arg_vals.is_empty() {
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    A64AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    A64AbiSlot::Fp(v) => MoveLoc::Fp(v),
                    A64AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if let Some(saved_off) = self.alloc.saved_ret_ptr_off {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                Reg::SP,
                saved_off,
                SGP3,
            );
            self.emit_publish_ret_spill(SGP2);
        }
        let mut need_store_restore = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                need_store_restore = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    need_store_restore = true;
                }
                self.asm.bl_reloc(A64RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            need_store_restore = self.layout.is_store;
        }
        self.record_gc_safepoint(u32::MAX)?;
        if need_store_restore {
            self.emit_store_restore_ctx();
        }
        // Return values & W16 trap status are already in exact ABI registers.
        let ep = self.epilogue_ok_lbl();
        self.asm.b(ep);
        Ok(())
    }

    pub(super) fn emit_call_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::Call { func, args, rets } => {
                self.clear_known_young();
                self.emit_call_abi(args, rets, None, Some(func))?;
            }
            Op::CallIndirect {
                ci_id,
                idx,
                args,
                rets,
            } => {
                self.clear_known_young();
                self.emit_call_abi(args, rets, Some((ci_id, idx)), None)?;
            }
            Op::ExnAlloc { tag, args } => {
                let r = res.unwrap();
                let (ref fields, rec_size) = self.layout.tag_layouts[tag as usize];
                let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
                let field_specs: Vec<(Ty, i32)> = fields.clone();
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_TAG_IDS,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP1),
                        None,
                        SGP1,
                        (tag as i32) * 4,
                        SGP3,
                    );
                    self.asm.mov_imm32(SGP2, rec_size);
                    self.asm
                        .bl_reloc(A64RelocTarget::Helper(HELPER_STORE_EXN_ALLOC));
                    let prop = self.trap_prop_lbl();
                    self.asm.cbnz(false, SGP1, prop);
                    // `SGP2 (X17)` holds `exn_ptr` (with `global_tag_id` already written at `+0`).
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP3,
                    );
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        if ty.is_fp() {
                            let vr = self.fp_read(av, SFP1);
                            emit_store_off(&mut self.asm, ty, None, Some(vr), SGP2, foff, SGP3);
                        } else {
                            let gr = self.gp_read(av, SGP1);
                            emit_store_off(&mut self.asm, ty, Some(gr), None, SGP2, foff, SGP3);
                        }
                    }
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
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    let lbl_oom = self.asm.new_label();
                    let lbl_ok = self.asm.new_label();
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        exn_off + 16,
                        SGP3,
                    );
                    self.asm.mov_imm32(SGP3, rec_size);
                    self.asm.add_r(true, SGP3, SGP1, SGP3);
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        exn_off + 24,
                        SGP2,
                    );
                    self.asm.cmp_r(true, SGP3, SGP2);
                    self.asm.b_cond(Cond::Hi, lbl_oom);
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        exn_off + 16,
                        SGP2,
                    );
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP2,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        exn_off + 8,
                        SGP3,
                    );
                    self.asm.add_r(true, SGP2, SGP2, SGP1); // SGP2 = record_ptr
                    self.asm.mov_imm32(SGP1, tag);
                    self.asm.str_uimm(false, SGP1, SGP2, 0);
                    self.asm.str_uimm(false, Reg::XZR, SGP2, 4);
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        if ty.is_fp() {
                            let vr = self.fp_read(av, SFP1);
                            emit_store_off(&mut self.asm, ty, None, Some(vr), SGP2, foff, SGP3);
                        } else {
                            let gr = self.gp_read(av, SGP1);
                            emit_store_off(&mut self.asm, ty, Some(gr), None, SGP2, foff, SGP3);
                        }
                    }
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
                    self.asm.b(lbl_ok);
                    self.asm.bind(lbl_oom);
                    self.asm.mov_imm32(SGP1, u32::from(TRAP_ALLOC_FAILED));
                    let ep = self.epilogue_trap_lbl();
                    self.asm.b(ep);
                    self.asm.bind(lbl_ok);
                }
            }
            Op::ExnSetActive(h) => {
                let hr = self.gp_read(h, SGP1);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        OFF_STORE_PTR,
                        SGP3,
                    );
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(hr),
                        None,
                        SGP2,
                        STORE_OFF_EXN_ACTIVE,
                        SGP3,
                    );
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(hr),
                        None,
                        CTX_REG,
                        exn_off,
                        SGP3,
                    );
                }
            }
            Op::ExnGetActive => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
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
                        Some(d),
                        None,
                        SGP1,
                        STORE_OFF_EXN_ACTIVE,
                        SGP3,
                    );
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(d),
                        None,
                        CTX_REG,
                        exn_off,
                        SGP3,
                    );
                }
                self.gp_commit(r, d);
            }
            Op::ExnClearActive => {
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        OFF_STORE_PTR,
                        SGP3,
                    );
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(Reg::XZR),
                        None,
                        SGP2,
                        STORE_OFF_EXN_ACTIVE,
                        SGP3,
                    );
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(Reg::XZR),
                        None,
                        CTX_REG,
                        exn_off,
                        SGP3,
                    );
                }
            }
            Op::ExnGetTag(h) => {
                let r = res.unwrap();
                let hr = self.gp_read(h, SGP1);
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.ldr_uimm(false, d, hr, 0);
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        exn_off + 8,
                        SGP3,
                    );
                    self.asm.add_r(true, SGP2, SGP2, hr);
                    self.asm.ldr_uimm(false, d, SGP2, 0);
                }
                self.gp_commit(r, d);
            }
            Op::ExnGetPayload {
                handle,
                tag,
                field,
                ty,
            } => {
                let r = res.unwrap();
                let foff = self.layout.tag_layouts[tag as usize].0[field as usize].1;
                let hr = self.gp_read(handle, SGP1);
                let base = if self.layout.is_store {
                    hr
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        CTX_REG,
                        exn_off + 8,
                        SGP3,
                    );
                    self.asm.add_r(true, SGP2, SGP2, hr);
                    SGP2
                };
                if ty.is_fp() {
                    let d = self.fp_write_reg(r);
                    emit_load_off(&mut self.asm, ty, None, Some(d), base, foff, SGP3);
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    emit_load_off(&mut self.asm, ty, Some(d), None, base, foff, SGP3);
                    self.gp_commit(r, d);
                }
            }
            Op::PgoFuncEnter(def_idx) => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let off = (crate::pgo::WTPGO2_HEADER_BYTES as i32)
                        .checked_add((def_idx as i32) * 8)
                        .ok_or("aarch64: PgoFuncEnter offset overflow")?;
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        pgo.ctx_ptr_off,
                        SGP3,
                    );
                    emit_load_off(&mut self.asm, Ty::I64, Some(SGP2), None, SGP1, off, SGP3);
                    self.asm.add_imm(true, SGP2, SGP2, 1);
                    emit_store_off(&mut self.asm, Ty::I64, Some(SGP2), None, SGP1, off, SGP3);
                }
            }
            Op::PgoRecordCi { site, ci_id, idx } => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let ci = self.layout.ci_tables[ci_id as usize];
                    let is64 = ci.is_call_ref || ci.table_is64;
                    let ir = self.gp_read(idx, SGP2);
                    if ir != SGP2 {
                        self.asm.mov_r(is64, SGP2, ir);
                    }
                    let lbl_done = self.asm.new_label();
                    if ci.is_call_ref {
                        self.asm.mov_r(true, Reg::X0, SGP2);
                        self.asm.cbz(true, Reg::X0, lbl_done);
                    } else if ci.dyn_table_desc_off >= 0 {
                        emit_load_off(
                            &mut self.asm,
                            Ty::I32,
                            Some(SGP3),
                            None,
                            CTX_REG,
                            ci.dyn_table_desc_off + 8,
                            SGP1,
                        );
                        self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
                        self.asm.b_cond(Cond::Hs, lbl_done);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            ci.dyn_table_desc_off,
                            SGP3,
                        );
                        self.asm.ldr_reg_scaled(true, Reg::X0, SGP1, SGP2, true);
                        self.asm.cbz(true, Reg::X0, lbl_done);
                    } else if ci.span == 0 || ci.pgo_func_id_ro_off == 0 {
                        self.asm.b(lbl_done);
                    } else {
                        self.asm.mov_imm32(SGP3, ci.table_len);
                        self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
                        self.asm.b_cond(Cond::Hs, lbl_done);
                        if ci.min_slot > 0 {
                            self.asm.mov_imm32(SGP3, ci.min_slot);
                            self.asm.sub_r(false, SGP2, SGP2, SGP3);
                        }
                        self.asm.mov_imm32(SGP3, ci.span);
                        self.asm.cmp_r(false, SGP2, SGP3);
                        self.asm.b_cond(Cond::Hs, lbl_done);
                        self.asm
                            .adr_reloc(SGP1, A64RelocTarget::Rodata(ci.pgo_func_id_ro_off));
                        self.asm.ldr_reg_scaled(false, Reg::X0, SGP1, SGP2, true);
                        self.asm.cbz(false, Reg::X0, lbl_done);
                    }
                    // W0 = func_idx (0-based). Update 64-byte WTPGO2 3-slot inline polymorphic counter table.
                    self.asm.sub_imm(false, Reg::X0, Reg::X0, 1);
                    let slot_off = (crate::pgo::WTPGO2_HEADER_BYTES as u64)
                        .checked_add(u64::from(pgo.n_defs) * 8)
                        .and_then(|v| {
                            v.checked_add(
                                u64::from(site) * (crate::pgo::WTPGO2_CI_SITE_BYTES as u64),
                            )
                        })
                        .ok_or("aarch64: PgoRecordCi slot offset overflow")?;
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        pgo.ctx_ptr_off,
                        SGP3,
                    );
                    self.asm.mov_imm64(SGP3, slot_off);
                    self.asm.add_r(true, SGP1, SGP1, SGP3);
                    // total_hits += 1
                    self.asm.ldr_uimm(true, SGP2, SGP1, 0);
                    self.asm.add_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 0);
                    // n_targets -> W(SGP2)
                    self.asm.ldr_uimm(false, SGP2, SGP1, 20);
                    let lbl_chk_1 = self.asm.new_label();
                    let lbl_chk_2 = self.asm.new_label();
                    let lbl_ins_0 = self.asm.new_label();
                    let lbl_ins_1 = self.asm.new_label();
                    let lbl_ins_2 = self.asm.new_label();
                    let lbl_evict = self.asm.new_label();
                    let lbl_update_top = self.asm.new_label();
                    // Slot 0
                    self.asm.cbz(false, SGP2, lbl_ins_0);
                    self.asm.ldr_uimm(false, SGP3, SGP1, 24);
                    self.asm.cmp_r(false, Reg::X0, SGP3);
                    self.asm.b_cond(Cond::Ne, lbl_chk_1);
                    self.asm.ldr_uimm(true, SGP2, SGP1, 40);
                    self.asm.add_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 40);
                    self.asm.b(lbl_update_top);
                    // Slot 1
                    self.asm.bind(lbl_chk_1);
                    self.asm.cmp_imm(false, SGP2, 1);
                    self.asm.b_cond(Cond::Ls, lbl_ins_1);
                    self.asm.ldr_uimm(false, SGP3, SGP1, 28);
                    self.asm.cmp_r(false, Reg::X0, SGP3);
                    self.asm.b_cond(Cond::Ne, lbl_chk_2);
                    self.asm.ldr_uimm(true, SGP2, SGP1, 48);
                    self.asm.add_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 48);
                    self.asm.b(lbl_update_top);
                    // Slot 2
                    self.asm.bind(lbl_chk_2);
                    self.asm.cmp_imm(false, SGP2, 2);
                    self.asm.b_cond(Cond::Ls, lbl_ins_2);
                    self.asm.ldr_uimm(false, SGP3, SGP1, 32);
                    self.asm.cmp_r(false, Reg::X0, SGP3);
                    self.asm.b_cond(Cond::Ne, lbl_evict);
                    self.asm.ldr_uimm(true, SGP2, SGP1, 56);
                    self.asm.add_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 56);
                    self.asm.b(lbl_update_top);
                    // Insert empty slots 0..=2
                    self.asm.bind(lbl_ins_0);
                    self.asm.mov_imm32(SGP3, 1);
                    self.asm.str_uimm(false, SGP3, SGP1, 20);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 24);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 40);
                    self.asm.b(lbl_update_top);
                    self.asm.bind(lbl_ins_1);
                    self.asm.mov_imm32(SGP3, 2);
                    self.asm.str_uimm(false, SGP3, SGP1, 20);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 28);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 48);
                    self.asm.b(lbl_update_top);
                    self.asm.bind(lbl_ins_2);
                    self.asm.mov_imm32(SGP3, 3);
                    self.asm.str_uimm(false, SGP3, SGP1, 20);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 32);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 56);
                    self.asm.b(lbl_update_top);
                    // 4th+ distinct target: decrement min-hit slot or replace if 0
                    self.asm.bind(lbl_evict);
                    let lbl_try_1 = self.asm.new_label();
                    let lbl_min_2 = self.asm.new_label();
                    let lbl_rep_0 = self.asm.new_label();
                    let lbl_rep_1 = self.asm.new_label();
                    let lbl_rep_2 = self.asm.new_label();
                    self.asm.ldr_uimm(true, SGP2, SGP1, 40);
                    self.asm.ldr_uimm(true, SGP3, SGP1, 48);
                    self.asm.cmp_r(true, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hi, lbl_try_1);
                    self.asm.ldr_uimm(true, SGP3, SGP1, 56);
                    self.asm.cmp_r(true, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hi, lbl_min_2);
                    self.asm.cbz(true, SGP2, lbl_rep_0);
                    self.asm.sub_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 40);
                    self.asm.b(lbl_done);
                    self.asm.bind(lbl_rep_0);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 24);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 40);
                    self.asm.b(lbl_update_top);
                    self.asm.bind(lbl_try_1);
                    self.asm.ldr_uimm(true, SGP2, SGP1, 48);
                    self.asm.ldr_uimm(true, SGP3, SGP1, 56);
                    self.asm.cmp_r(true, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hi, lbl_min_2);
                    self.asm.cbz(true, SGP2, lbl_rep_1);
                    self.asm.sub_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 48);
                    self.asm.b(lbl_done);
                    self.asm.bind(lbl_rep_1);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 28);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 48);
                    self.asm.b(lbl_update_top);
                    self.asm.bind(lbl_min_2);
                    self.asm.ldr_uimm(true, SGP2, SGP1, 56);
                    self.asm.cbz(true, SGP2, lbl_rep_2);
                    self.asm.sub_imm(true, SGP2, SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 56);
                    self.asm.b(lbl_done);
                    self.asm.bind(lbl_rep_2);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 32);
                    self.asm.mov_imm64(SGP2, 1);
                    self.asm.str_uimm(true, SGP2, SGP1, 56);
                    // Update top_hits (+8) and top_target (+16)
                    self.asm.bind(lbl_update_top);
                    self.asm.ldr_uimm(true, SGP3, SGP1, 8);
                    self.asm.cmp_r(true, SGP2, SGP3);
                    self.asm.b_cond(Cond::Ls, lbl_done);
                    self.asm.str_uimm(true, SGP2, SGP1, 8);
                    self.asm.str_uimm(false, Reg::X0, SGP1, 16);
                    self.asm.bind(lbl_done);
                }
            }
            Op::CiCheckTarget {
                ci_id,
                idx,
                expected_func,
            } => {
                let r = res.unwrap();
                let ci = self.layout.ci_tables[ci_id as usize];
                let is64 = ci.is_call_ref || ci.table_is64;
                let ir = self.gp_read(idx, SGP2);
                if ir != SGP2 {
                    self.asm.mov_r(is64, SGP2, ir);
                }
                let d = self.gp_write_reg(r);
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                if self.layout.is_store {
                    if ci.is_call_ref {
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_FUNC_REFS,
                            SGP3,
                        );
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            SGP1,
                            (expected_func as i32) * 8,
                            SGP3,
                        );
                        self.asm.cmp_r(true, SGP2, SGP1);
                        self.asm.cset(false, d, Cond::Eq);
                        self.asm.b(lbl_done);
                    } else {
                        let tbl = ci.dyn_table_desc_off;
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_TABLE_DESCS,
                            SGP3,
                        );
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            SGP1,
                            tbl * 8,
                            SGP3,
                        );
                        self.asm.ldr_uimm(false, SGP3, SGP1, 8);
                        self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
                        self.asm.b_cond(Cond::Hs, lbl_false);
                        self.emit_speculation_barrier();
                        self.asm.ldr_uimm(true, SGP1, SGP1, 0);
                        self.asm.ldr_reg_scaled(true, SGP2, SGP1, SGP2, true);
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_FUNC_REFS,
                            SGP3,
                        );
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            SGP1,
                            (expected_func as i32) * 8,
                            SGP3,
                        );
                        self.asm.cmp_r(true, SGP2, SGP1);
                        self.asm.cset(false, d, Cond::Eq);
                        self.asm.b(lbl_done);
                    }
                } else if ci.is_call_ref {
                    self.asm.mov_imm64(SGP1, u64::from(expected_func) + 1);
                    self.asm.cmp_r(true, SGP2, SGP1);
                    self.asm.cset(false, d, Cond::Eq);
                    self.asm.b(lbl_done);
                } else if ci.dyn_table_desc_off >= 0 {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I32,
                        Some(SGP3),
                        None,
                        CTX_REG,
                        ci.dyn_table_desc_off + 8,
                        SGP1,
                    );
                    self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hs, lbl_false);
                    self.emit_speculation_barrier();
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        ci.dyn_table_desc_off,
                        SGP3,
                    );
                    self.asm.ldr_reg_scaled(true, SGP2, SGP1, SGP2, true);
                    self.asm.mov_imm64(SGP1, u64::from(expected_func) + 1);
                    self.asm.cmp_r(true, SGP2, SGP1);
                    self.asm.cset(false, d, Cond::Eq);
                    self.asm.b(lbl_done);
                } else if ci.span > 0 {
                    self.asm.mov_imm32(SGP3, ci.table_len);
                    self.asm.cmp_r(ci.table_is64, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hs, lbl_false);
                    self.emit_speculation_barrier();
                    if ci.min_slot > 0 {
                        self.asm.mov_imm32(SGP3, ci.min_slot);
                        self.asm.sub_r(false, SGP2, SGP2, SGP3);
                    }
                    self.asm.mov_imm32(SGP3, ci.span);
                    self.asm.cmp_r(false, SGP2, SGP3);
                    self.asm.b_cond(Cond::Hs, lbl_false);
                    self.emit_speculation_barrier();
                    self.asm
                        .adr_reloc(SGP1, A64RelocTarget::Rodata(ci.rodata_off));
                    self.asm.ldrsw_reg_scaled(SGP3, SGP1, SGP2, true);
                    self.asm.add_r(true, SGP2, SGP1, SGP3);
                    self.asm
                        .adr_reloc(SGP1, A64RelocTarget::Func(expected_func));
                    self.asm.cmp_r(true, SGP2, SGP1);
                    self.asm.cset(false, d, Cond::Eq);
                    self.asm.b(lbl_done);
                }
                self.asm.bind(lbl_false);
                self.asm.movz(false, d, 0, 0);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            Op::TagId(tag) => {
                let r = res.unwrap();
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_TAG_IDS,
                    SGP3,
                );
                let d = self.gp_write_reg(r);
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(d),
                    None,
                    SGP1,
                    (tag as i32) * 4,
                    SGP3,
                );
                self.gp_commit(r, d);
            }
            Op::FuncRef(func) => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_FUNC_REFS,
                        SGP3,
                    );
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(d),
                        None,
                        SGP1,
                        (func as i32) * 8,
                        SGP3,
                    );
                } else {
                    self.asm.mov_imm64(d, u64::from(func) + 1);
                }
                self.gp_commit(r, d);
            }
            _ => unreachable!("expected call IR op"),
        }
        Ok(())
    }

    pub(super) fn emit_term(&mut self, term: Term, next_bb: Option<u32>) -> Result<(), String> {
        let prev_flags = self.live_flags.take();
        let (pgo_then_edge, pgo_else_edge) = self.pgo_cond_edges_for_cur_bb();
        match term {
            Term::Jump { target, args } => {
                self.emit_edge_moves(target.0, args);
                if next_bb != Some(target.0) {
                    self.asm.b(self.bb_labels[target.0 as usize]);
                }
            }
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let cr = self.gp_read(cond, SGP1);
                if next_bb == Some(then_bb.0) && then_bb != else_bb {
                    let else_lbl =
                        self.edge_target_label_with_pgo(else_bb.0, else_args, pgo_else_edge);
                    self.asm.cbz(false, cr, else_lbl);
                    if let Some(edge_id) = pgo_then_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(then_bb.0, then_args);
                } else {
                    let then_lbl =
                        self.edge_target_label_with_pgo(then_bb.0, then_args, pgo_then_edge);
                    self.asm.cbnz(false, cr, then_lbl);
                    if let Some(edge_id) = pgo_else_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.b(self.bb_labels[else_bb.0 as usize]);
                    }
                }
            }
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let cond = match kind {
                    CmpBranchKind::I32(_)
                    | CmpBranchKind::I64(_)
                    | CmpBranchKind::I32Imm(..)
                    | CmpBranchKind::I64Imm(..) => {
                        self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b).0
                    }
                    CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                        let is64 = matches!(kind, CmpBranchKind::F64(_));
                        let ar = self.fp_read(a, SFP1);
                        let br = self.fp_read(b, SFP2);
                        self.asm.fcmp(is64, ar, br);
                        Self::fp_cmp_branch_cond(cop)
                    }
                };
                if next_bb == Some(then_bb.0) && then_bb != else_bb {
                    let else_lbl =
                        self.edge_target_label_with_pgo(else_bb.0, else_args, pgo_else_edge);
                    self.asm.b_cond(cond.invert(), else_lbl);
                    if let Some(edge_id) = pgo_then_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(then_bb.0, then_args);
                } else {
                    let then_lbl =
                        self.edge_target_label_with_pgo(then_bb.0, then_args, pgo_then_edge);
                    self.asm.b_cond(cond, then_lbl);
                    if let Some(edge_id) = pgo_else_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.b(self.bb_labels[else_bb.0 as usize]);
                    }
                }
            }
            Term::BrTable { idx, table_idx } => {
                let td = &self.ir.br_tables[table_idx as usize];
                let ir = self.gp_read(idx, SGP1);
                let def_lbl = self.edge_target_label(td.default.0.0, td.default.1);
                if td.targets.is_empty() {
                    self.asm.b(def_lbl);
                    return Ok(());
                }
                let targets: Vec<Label> = td
                    .targets
                    .iter()
                    .map(|&(t, a)| self.edge_target_label(t.0, a))
                    .collect();
                let n = targets.len() as u32;
                self.asm.mov_imm32(SGP2, n);
                self.asm.cmp_r(false, ir, SGP2);
                self.asm.b_cond(Cond::Hs, def_lbl);
                self.emit_speculation_barrier();
                let jt_off = self.asm.add_jump_table(targets);
                self.asm
                    .adr_reloc(SGP2, A64RelocTarget::LocalRodata(jt_off));
                self.asm.ldrsw_reg_scaled(SGP3, SGP2, ir, true);
                self.asm.add_r(true, SGP2, SGP2, SGP3);
                self.asm.br(SGP2);
            }
            Term::Return { vals } => {
                let ret_vals = self.ir.pool_slice(vals);
                let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
                let ret_layout = layout_rets(&ret_tys)?;
                if ret_layout.stack_bytes > 0 {
                    let saved_off = self.alloc.saved_ret_ptr_off.unwrap();
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP2),
                        None,
                        Reg::SP,
                        saved_off,
                        SGP3,
                    );
                    for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(&ret_layout.slots) {
                        if let A64AbiSlot::Stack(off) = *slot {
                            if ty.is_fp() {
                                let vr = self.fp_read(rv, SFP1);
                                emit_store_off(&mut self.asm, ty, None, Some(vr), SGP2, off, SGP3);
                            } else {
                                let gr = self.gp_read(rv, SGP1);
                                emit_store_off(&mut self.asm, ty, Some(gr), None, SGP2, off, SGP3);
                            }
                        }
                    }
                }
                let mut reg_moves = Vec::new();
                for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(&ret_layout.slots) {
                    match *slot {
                        A64AbiSlot::Gp(r) => {
                            reg_moves.push((MoveLoc::Gp(r), MoveLoc::from(self.loc(rv)), ty));
                        }
                        A64AbiSlot::Fp(v) => {
                            reg_moves.push((MoveLoc::Fp(v), MoveLoc::from(self.loc(rv)), ty));
                        }
                        A64AbiSlot::Stack(_) => {}
                    }
                }
                emit_parallel_moves(&mut self.asm, &reg_moves);
                self.asm.movz(false, SGP1, 0, 0); // trap = 0
                let ep = self.epilogue_ok_lbl();
                self.asm.b(ep);
            }
            Term::ReturnCall { func, args } => {
                self.emit_tail_call(args, None, Some(func))?;
            }
            Term::ReturnCallIndirect { ci_id, idx, args } => {
                self.emit_tail_call(args, Some((ci_id, idx)), None)?;
            }
            Term::CallCatch {
                func,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                self.emit_call_catch_abi(
                    args,
                    ok_bb,
                    catch_bb,
                    catch_args,
                    None,
                    Some(func),
                    next_bb,
                )?;
            }
            Term::CallIndirectCatch {
                ci_id,
                idx,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                self.emit_call_catch_abi(
                    args,
                    ok_bb,
                    catch_bb,
                    catch_args,
                    Some((ci_id, idx)),
                    None,
                    next_bb,
                )?;
            }
            Term::ThrowActive => {
                self.asm
                    .mov_imm32(SGP1, u32::from(crate::x64::INTERNAL_EXN_SIGNAL));
                let ep = self.epilogue_trap_lbl();
                self.asm.b(ep);
            }
            Term::Unreachable => {
                let lbl = self.trap_label(TRAP_UNREACHABLE);
                self.asm.b(lbl);
            }
        }
        Ok(())
    }

    fn emit_store_cont_val(&mut self, v: Val, word_off: i32) -> i32 {
        let off = self.alloc.cont_buf_off + word_off * 8;
        let ty = self.ty(v);
        match ty {
            Ty::I32 => {
                let r = self.gp_read(v, SGP1);
                self.asm.mov_r(false, SGP2, r);
                emit_store_off(&mut self.asm, Ty::I64, Some(SGP2), None, Reg::SP, off, SGP3);
                word_off + 1
            }
            Ty::I64 => {
                let r = self.gp_read(v, SGP1);
                emit_store_off(&mut self.asm, Ty::I64, Some(r), None, Reg::SP, off, SGP3);
                word_off + 1
            }
            Ty::F32 => {
                let vr = self.fp_read(v, SFP1);
                self.asm.movz(true, SGP2, 0, 0);
                emit_store_off(&mut self.asm, Ty::I64, Some(SGP2), None, Reg::SP, off, SGP3);
                emit_store_off(&mut self.asm, Ty::F32, None, Some(vr), Reg::SP, off, SGP3);
                word_off + 1
            }
            Ty::F64 => {
                let vr = self.fp_read(v, SFP1);
                emit_store_off(&mut self.asm, Ty::F64, None, Some(vr), Reg::SP, off, SGP3);
                word_off + 1
            }
            Ty::V128 => {
                let vr = self.fp_read(v, SFP1);
                emit_store_off(&mut self.asm, Ty::V128, None, Some(vr), Reg::SP, off, SGP3);
                word_off + 2
            }
        }
    }

    fn emit_cont_call_and_reload(
        &mut self,
        op_kind: u32,
        payload_len_words: usize,
    ) -> Result<(), String> {
        self.clear_known_young();
        self.asm.mov_imm32(Reg::X0, op_kind);
        self.asm
            .add_i32_checked(true, Reg::X2, Reg::SP, self.alloc.cont_buf_off, SGP3);
        self.asm.mov_imm64(Reg::X3, payload_len_words as u64);
        self.asm
            .bl_reloc(A64RelocTarget::Helper(HELPER_STORE_CONT_OP));
        self.record_gc_safepoint(self.cur_inst)?;
        if self.module.memory.is_some() {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(MEM_BASE_REG),
                None,
                CTX_REG,
                OFF_MEM_BASE,
                SGP3,
            );
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP2),
                None,
                CTX_REG,
                OFF_MEM_RESERVE_BYTES,
                SGP3,
            );
            self.asm.ldr_uimm(true, MEM_LEN_REG, SGP2, 8);
        }
        Ok(())
    }

    pub(super) fn emit_cont_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        if let Op::ContReadResult { word_off, ty, .. } = op {
            let r = res.unwrap();
            let off = self.alloc.cont_buf_off + (word_off as i32) * 8;
            if ty.is_fp() {
                let d = self.fp_write_reg(r);
                emit_load_off(&mut self.asm, ty, None, Some(d), Reg::SP, off, SGP3);
                self.fp_commit(r, d);
            } else {
                let d = self.gp_write_reg(r);
                emit_load_off(&mut self.asm, ty, Some(d), None, Reg::SP, off, SGP3);
                self.gp_commit(r, d);
            }
            return Ok(());
        }

        let buf_words = cont_op_buf_words(self.ir, &op);
        match op {
            Op::ContNew { cont_ty, func_ref } => {
                self.emit_store_cont_val(func_ref, 1);
                self.asm.mov_imm64(Reg::X1, u64::from(cont_ty));
                self.emit_cont_call_and_reload(STORE_CONT_OP_NEW, buf_words)?;
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(d),
                    None,
                    Reg::SP,
                    self.alloc.cont_buf_off + 8,
                    SGP3,
                );
                self.gp_commit(r, d);
            }
            Op::ContBind {
                src_ty,
                dst_ty,
                cont,
                args,
            } => {
                let mut w = self.emit_store_cont_val(cont, 1);
                let arg_vals = self.ir.pool_slice(args).to_vec();
                for v in arg_vals {
                    w = self.emit_store_cont_val(v, w);
                }
                let type_word = u64::from(src_ty) | (u64::from(dst_ty) << 32);
                self.asm.mov_imm64(Reg::X1, type_word);
                self.emit_cont_call_and_reload(STORE_CONT_OP_BIND, buf_words)?;
                let prop = self.trap_prop_lbl();
                self.asm.cbnz(false, SGP1, prop);
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(d),
                    None,
                    Reg::SP,
                    self.alloc.cont_buf_off + 8,
                    SGP3,
                );
                self.gp_commit(r, d);
            }
            Op::ContSuspend {
                tag,
                args,
                has_catch,
                ..
            } => {
                let mut w = 1i32;
                let arg_vals = self.ir.pool_slice(args).to_vec();
                for v in arg_vals {
                    w = self.emit_store_cont_val(v, w);
                }
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_TAG_IDS,
                    SGP3,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(Reg::X1),
                    None,
                    SGP1,
                    (tag as i32) * 4,
                    SGP3,
                );
                self.emit_cont_call_and_reload(STORE_CONT_OP_SUSPEND, buf_words)?;
                if has_catch {
                    let lbl_ok = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.cbz(false, SGP1, lbl_ok);
                    self.asm
                        .cmp_imm(false, SGP1, u16::from(INTERNAL_EXN_SIGNAL));
                    self.asm.b_cond(Cond::Ne, prop);
                    self.asm.mov_imm32(Reg::X0, 1);
                    self.asm.b(lbl_done);
                    self.asm.bind(lbl_ok);
                    self.asm.movz(false, Reg::X0, 0, 0);
                    self.asm.bind(lbl_done);
                    let r = res.unwrap();
                    let d = self.gp_write_reg(r);
                    if d != Reg::X0 {
                        self.asm.mov_r(false, d, Reg::X0);
                    }
                    self.gp_commit(r, d);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.cbnz(false, SGP1, prop);
                }
            }
            Op::ContSwitch {
                cont_ty,
                tag,
                cont,
                args,
                has_catch,
                ..
            } => {
                let mut w = self.emit_store_cont_val(cont, 1);
                let arg_vals = self.ir.pool_slice(args).to_vec();
                for v in arg_vals {
                    w = self.emit_store_cont_val(v, w);
                }
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_STORE_TAG_IDS,
                    SGP3,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I32,
                    Some(Reg::X1),
                    None,
                    SGP1,
                    (tag as i32) * 4,
                    SGP3,
                );
                self.asm.lsl_imm(true, Reg::X1, Reg::X1, 32);
                self.asm.mov_imm32(SGP2, cont_ty);
                self.asm.orr_r(true, Reg::X1, Reg::X1, SGP2);
                self.emit_cont_call_and_reload(STORE_CONT_OP_SWITCH, buf_words)?;
                if has_catch {
                    let lbl_ok = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.cbz(false, SGP1, lbl_ok);
                    self.asm
                        .cmp_imm(false, SGP1, u16::from(INTERNAL_EXN_SIGNAL));
                    self.asm.b_cond(Cond::Ne, prop);
                    self.asm.mov_imm32(Reg::X0, 1);
                    self.asm.b(lbl_done);
                    self.asm.bind(lbl_ok);
                    self.asm.movz(false, Reg::X0, 0, 0);
                    self.asm.bind(lbl_done);
                    let r = res.unwrap();
                    let d = self.gp_write_reg(r);
                    if d != Reg::X0 {
                        self.asm.mov_r(false, d, Reg::X0);
                    }
                    self.gp_commit(r, d);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.cbnz(false, SGP1, prop);
                }
            }
            Op::ContResume {
                kind,
                cont_ty,
                cont,
                args,
                handlers_start,
                handlers_len,
                has_catch,
                ..
            } => {
                // Layout: [1]=cont, [2]=n_handlers, [3..3+2*h]=(global_tag_id, is_switch), [3+2*h..]=args
                self.emit_store_cont_val(cont, 1);
                let base = self.alloc.cont_buf_off;
                self.asm.mov_imm64(SGP1, u64::from(handlers_len));
                emit_store_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    Reg::SP,
                    base + 16,
                    SGP3,
                );
                let hs = handlers_start as usize;
                let he = hs + handlers_len as usize;
                let handlers = self.ir.cont_handlers[hs..he].to_vec();
                if !handlers.is_empty() {
                    emit_load_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_STORE_TAG_IDS,
                        SGP3,
                    );
                    for (hi, &(htag, is_switch)) in handlers.iter().enumerate() {
                        let slot = base + (3 + 2 * (hi as i32)) * 8;
                        emit_load_off(
                            &mut self.asm,
                            Ty::I32,
                            Some(SGP2),
                            None,
                            SGP1,
                            (htag as i32) * 4,
                            SGP3,
                        );
                        emit_store_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            Reg::SP,
                            slot,
                            SGP3,
                        );
                        self.asm.mov_imm64(SGP2, u64::from(is_switch));
                        emit_store_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP2),
                            None,
                            Reg::SP,
                            slot + 8,
                            SGP3,
                        );
                    }
                }
                let mut w = 3 + 2 * (handlers_len as i32);
                let arg_vals = self.ir.pool_slice(args).to_vec();
                for v in arg_vals {
                    w = self.emit_store_cont_val(v, w);
                }
                let op_kind = match kind {
                    ContResumeKind::Resume => {
                        self.asm.mov_imm64(Reg::X1, u64::from(cont_ty));
                        STORE_CONT_OP_RESUME
                    }
                    ContResumeKind::ResumeThrow { exn_tag } => {
                        emit_load_off(
                            &mut self.asm,
                            Ty::I64,
                            Some(SGP1),
                            None,
                            CTX_REG,
                            OFF_STORE_TAG_IDS,
                            SGP3,
                        );
                        emit_load_off(
                            &mut self.asm,
                            Ty::I32,
                            Some(Reg::X1),
                            None,
                            SGP1,
                            (exn_tag as i32) * 4,
                            SGP3,
                        );
                        self.asm.lsl_imm(true, Reg::X1, Reg::X1, 32);
                        self.asm.mov_imm32(SGP2, cont_ty);
                        self.asm.orr_r(true, Reg::X1, Reg::X1, SGP2);
                        STORE_CONT_OP_RESUME_THROW
                    }
                    ContResumeKind::ResumeThrowRef => {
                        self.asm.mov_imm64(Reg::X1, u64::from(cont_ty));
                        STORE_CONT_OP_RESUME_THROW_REF
                    }
                };
                self.emit_cont_call_and_reload(op_kind, buf_words)?;
                if has_catch {
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.cbz(false, SGP1, lbl_done);
                    self.asm
                        .cmp_imm(false, SGP1, u16::from(INTERNAL_EXN_SIGNAL));
                    self.asm.b_cond(Cond::Ne, prop);
                    self.asm.mov_imm32(Reg::X0, u32::from(handlers_len) + 1);
                    self.asm.bind(lbl_done);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.cbnz(false, SGP1, prop);
                }
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if d != Reg::X0 {
                    self.asm.mov_r(false, d, Reg::X0);
                }
                self.gp_commit(r, d);
            }
            _ => unreachable!("non-cont op passed to emit_cont_inst"),
        }
        Ok(())
    }
}
