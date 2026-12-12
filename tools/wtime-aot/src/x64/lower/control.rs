//! Calls, exceptions, terminators, and shared trap and epilogue helpers.

use super::moves::{MoveLoc, emit_fp_store, emit_parallel_moves};
use super::{LiveFlags, Lower, SCRATCH_FP1, SCRATCH_FP2, SCRATCH_GP1, SCRATCH_GP2};
use crate::x64::asm::{Cond, Gp, Label, Mem, RelocTarget, Xmm};
use crate::x64::ir::{CmpBranchKind, CmpOp, ContResumeKind, Op, Term, Ty, Val, ValRange};
use crate::x64::module::{CompileBudget, GC_DISPLAY_LEN, MAX_FN_LOCAL_RODATA_BYTES};
use crate::x64::regalloc::{
    AbiSlot, CALL_GP_ARGS, Loc, RematConst, cont_op_buf_words, layout_args, layout_rets,
};
use crate::x64::{
    HELPER_STORE_CONT_OP, HELPER_STORE_EXN_ALLOC, INTERNAL_EXN_SIGNAL, OFF_MEM_BASE,
    OFF_MEM_RESERVE_BYTES, OFF_RET_SPILL_PTR, OFF_SCRATCH_TMP, OFF_STORE_CANON_MAP,
    OFF_STORE_FUNC_REFS, OFF_STORE_PTR, OFF_STORE_TABLE_DESCS, OFF_STORE_TAG_IDS,
    STORE_CONT_OP_BIND, STORE_CONT_OP_NEW, STORE_CONT_OP_RESUME, STORE_CONT_OP_RESUME_THROW,
    STORE_CONT_OP_RESUME_THROW_REF, STORE_CONT_OP_SUSPEND, STORE_CONT_OP_SWITCH,
    STORE_OFF_EXN_ACTIVE, STORE_OFF_RET_SPILL_PTR, STORE_OFF_TYPE_DESCS_PTR, TRAP_ALLOC_FAILED,
    TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INT_OVERFLOW, TRAP_OOB, TRAP_TABLE_OOB,
    TRAP_UNALIGNED_ATOMIC, TRAP_UNREACHABLE,
};

impl<'a> Lower<'a> {
    pub(super) fn trap_oob_lbl(&mut self) -> Label {
        *self.trap_oob.get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_table_oob_lbl(&mut self) -> Label {
        *self
            .trap_table_oob
            .get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_ci_lbl(&mut self) -> Label {
        *self.trap_ci.get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_div0_lbl(&mut self) -> Label {
        *self.trap_div0.get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_int_ovf_lbl(&mut self) -> Label {
        *self
            .trap_int_ovf
            .get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_unreach_lbl(&mut self) -> Label {
        *self
            .trap_unreach
            .get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn trap_label(&mut self, code: u8) -> Label {
        match code {
            TRAP_OOB => self.trap_oob_lbl(),
            TRAP_TABLE_OOB => self.trap_table_oob_lbl(),
            TRAP_INDIRECT_CALL => self.trap_ci_lbl(),
            TRAP_DIV_ZERO => self.trap_div0_lbl(),
            TRAP_INT_OVERFLOW => self.trap_int_ovf_lbl(),
            TRAP_UNREACHABLE => self.trap_unreach_lbl(),
            TRAP_ALLOC_FAILED => self.trap_alloc_lbl(),
            TRAP_UNALIGNED_ATOMIC => self.trap_unaligned_lbl(),
            _ => {
                if let Some(&(label, _)) = self.extra_traps.iter().find(|&&(_, c)| c == code) {
                    return label;
                }
                let label = self.asm.new_label();
                self.extra_traps.push((label, code));
                label
            }
        }
    }

    pub(super) fn trap_prop_lbl(&mut self) -> Label {
        *self.trap_prop.get_or_insert_with(|| self.asm.new_label())
    }
    pub(super) fn epilogue_trap_lbl(&mut self) -> Label {
        *self
            .epilogue_trap
            .get_or_insert_with(|| self.asm.new_label())
    }

    fn emit_epilogue_teardown(&mut self) {
        for (i, &x) in self.alloc.used_callee_xmm.iter().enumerate() {
            self.asm.movdqu_xm(
                x,
                Mem::base_disp(Gp::Rsp, self.alloc.saved_xmm_base + (i as i32) * 16),
            );
        }
        if self.frame_size > 0 {
            self.asm.add_ri(true, Gp::Rsp, self.frame_size);
        }
        for &g in self.used_callee_gp.iter().rev() {
            self.asm.pop(g);
        }
    }

    pub(super) fn emit_epilogue_body(&mut self) {
        self.emit_epilogue_teardown();
        self.asm.ret();
    }

    pub(super) fn emit_edge_moves(&mut self, target_bb: u32, args: ValRange) {
        self.spill_cache.clear();
        if self.aliased_trap[target_bb as usize] {
            return;
        }
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        debug_assert_eq!(params.len(), arg_vals.len());
        if params.is_empty() {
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

    pub(super) fn edge_has_moves(&self, target_bb: u32, args: ValRange) -> bool {
        if args.len == 0 || self.aliased_trap[target_bb as usize] {
            return false;
        }
        let params = &self.ir.blocks[target_bb as usize].params;
        let arg_vals = self.ir.pool_slice(args);
        params
            .iter()
            .zip(arg_vals)
            .any(|(&p, &a)| self.loc(p) != self.loc(a))
    }

    /// Returns `true` if the parallel moves on edge `then_bb(then_args)` can safely execute
    /// BETWEEN `cmp`/`test` and `jcc then_bb` without clobbering `RFLAGS` or any register
    /// read along the fallthrough `else_bb(else_args)` path.
    ///
    /// Eliminates the unconditional backedge `jmp` in rotated loops whose induction variable
    /// overlaps its incremented value (`cmp; mov; jb hdr` instead of `cmp; jae exit; mov; jmp hdr`).
    pub(super) fn can_hoist_flag_preserving_moves(
        &self,
        then_bb: u32,
        then_args: ValRange,
        else_bb: u32,
        else_args: ValRange,
    ) -> bool {
        if then_bb == else_bb || then_args.len == 0 {
            return false;
        }
        let params = &self.ir.blocks[then_bb as usize].params;
        let arg_vals = self.ir.pool_slice(then_args);
        let mut dst_gp = 0u16;
        let mut dst_xmm = 0u32;
        let mut any_move = false;
        for (&p, &a) in params.iter().zip(arg_vals) {
            let dl = self.loc(p);
            let sl = self.loc(a);
            if dl == sl {
                continue;
            }
            any_move = true;
            // Disallow Remat sources (`mov_ri32(_, 0)` emits flag-clobbering `xor`) and Stack dests
            // (we track register-only live-in masks on `else_bb`). Pure GP/XMM moves & loads
            // (`mov`, `movaps`, `movss`, `movsd`, `movdqu`) never touch `RFLAGS`.
            if matches!(sl, Loc::Remat(_) | Loc::RematAddr { .. }) {
                return false;
            }
            match dl {
                Loc::Gp(g) => dst_gp |= 1u16 << g.id(),
                Loc::Xmm(x) => dst_xmm |= 1u32 << x.id(),
                Loc::Spill(_) | Loc::Remat(_) | Loc::RematAddr { .. } => return false,
            }
        }
        if !any_move {
            return false;
        }
        let mut else_live_gp = self.alloc.block_live_in_gp[else_bb as usize];
        let mut else_live_xmm = self.alloc.block_live_in_xmm[else_bb as usize];
        for &ea in self.ir.pool_slice(else_args) {
            match self.loc(ea) {
                Loc::Gp(g) => else_live_gp |= 1u16 << g.id(),
                Loc::Xmm(x) => else_live_xmm |= 1u32 << x.id(),
                Loc::RematAddr { base_reg, .. } => else_live_gp |= 1u16 << base_reg.id(),
                Loc::Spill(_) | Loc::Remat(_) => {}
            }
        }
        (dst_gp & else_live_gp) == 0 && (dst_xmm & else_live_xmm) == 0
    }

    /// Returns `true` when `then_args` moves (already verified safe by `can_hoist_flag_preserving_moves`)
    /// do not overwrite any GP register read by `cmp_vals`, so we can emit the edge moves *before*
    /// `cmp`/`test` and keep `cmp/test + jcc` immediately adjacent for x86 macro-fusion.
    fn can_hoist_moves_before_cmp(
        &self,
        then_bb: u32,
        then_args: ValRange,
        cmp_vals: &[Val],
    ) -> bool {
        let params = &self.ir.blocks[then_bb as usize].params;
        let arg_vals = self.ir.pool_slice(then_args);
        let mut dst_gp = 0u16;
        for (&p, &a) in params.iter().zip(arg_vals) {
            let dl = self.loc(p);
            if dl == self.loc(a) {
                continue;
            }
            if let Loc::Gp(g) = dl {
                dst_gp |= 1u16 << g.id();
            }
        }
        if dst_gp == 0 {
            return true;
        }
        for &v in cmp_vals {
            match self.loc(v) {
                Loc::Gp(g) if (dst_gp & (1u16 << g.id())) != 0 => return false,
                Loc::RematAddr { base_reg, .. } if (dst_gp & (1u16 << base_reg.id())) != 0 => {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    pub(super) fn pgo_cond_edges_for_cur_bb(&self) -> (Option<u32>, Option<u32>) {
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

    /// Increments the 64-bit counter of `WTPGO2` edge `edge_id` (`+12` inside its 20-byte entry).
    /// Clobbers `SCRATCH_GP1`, `SCRATCH_GP2`, and `RFLAGS`; preserves all allocated GP/XMM registers.
    pub(super) fn emit_pgo_edge_inc(&mut self, edge_id: u32) -> Result<(), String> {
        if let Some(ref pgo) = self.layout.pgo_gen {
            let off = (crate::pgo::WTPGO2_HEADER_BYTES as i64)
                + i64::from(pgo.n_defs) * 8
                + i64::from(pgo.n_ci_sites) * (crate::pgo::WTPGO2_CI_SITE_BYTES as i64)
                + i64::from(edge_id) * (crate::pgo::WTPGO2_EDGE_ENTRY_BYTES as i64)
                + 12;
            let off_i32 = i32::try_from(off).map_err(|_| "x64: PGO edge offset overflow")?;
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, pgo.ctx_ptr_off));
            self.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, off_i32));
            self.asm.add_ri(true, SCRATCH_GP2, 1);
            self.asm
                .mov_mr(true, Mem::base_disp(SCRATCH_GP1, off_i32), SCRATCH_GP2);
        }
        Ok(())
    }

    pub(super) fn edge_target_label(&mut self, target_bb: u32, args: ValRange) -> Label {
        self.edge_target_label_with_pgo(target_bb, args, None)
    }

    pub(super) fn edge_target_label_with_pgo(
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
            let lbl = self.asm.new_label();
            self.edge_tramps.push((lbl, target_bb, args, pgo_edge));
            self.edge_tramp_cache.insert(key, lbl);
            lbl
        }
    }

    pub(super) fn trap_alloc_lbl(&mut self) -> Label {
        *self.trap_alloc.get_or_insert_with(|| self.asm.new_label())
    }

    pub(super) fn trap_unaligned_lbl(&mut self) -> Label {
        *self
            .trap_unaligned
            .get_or_insert_with(|| self.asm.new_label())
    }

    pub(super) fn trap_interrupt_lbl(&mut self) -> Label {
        *self
            .trap_interrupt
            .get_or_insert_with(|| self.asm.new_label())
    }

    /// Decrements shared Store-wide `[[R15 + OFF_STORE_PTR] + STORE_OFF_FUEL]` (`i64`) by `cost`
    /// (`1..=i32::MAX`), branching to a cold `HELPER_STORE_FUEL_YIELD` stub when remaining fuel
    /// is `< cost` while leaving the stored fuel counter intact on trap (or retrying transparently
    /// if `fuel_yield_fn` refills fuel and returns `0`). Clobbers `SCRATCH_GP1`, `SCRATCH_GP2`,
    /// and `RFLAGS` only.
    pub(super) fn emit_fuel_check(&mut self, bb: u32, cost: u32) {
        let cost_u32 = cost.clamp(1, i32::MAX as u32);
        let cost_i32 = cost_u32 as i32;
        let retry_lbl = self.asm.new_label();
        let slow_lbl = self.asm.new_label();
        self.asm.bind(retry_lbl);
        self.asm
            .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
        self.asm.mov_rm(
            true,
            SCRATCH_GP1,
            Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_FUEL),
        );
        self.asm.cmp_ri(true, SCRATCH_GP1, cost_i32);
        self.asm.jcc(Cond::L, slow_lbl);
        self.asm.sub_ri(true, SCRATCH_GP1, cost_i32);
        self.asm.mov_mr(
            true,
            Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_FUEL),
            SCRATCH_GP1,
        );
        self.fuel_yield_stubs.push(super::ColdFuelStub {
            slow_lbl,
            retry_lbl,
            bb,
            cost: cost_u32,
        });
    }

    /// Publishes caller's overflow return buffer pointer (`reg`, must be `SCRATCH_GP1`).
    /// Clobbers `SCRATCH_GP2` when `self.layout.is_store`.
    fn emit_publish_ret_spill(&mut self, reg: Gp) {
        if self.layout.is_store {
            self.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, STORE_OFF_RET_SPILL_PTR),
                reg,
            );
        } else {
            self.asm
                .mov_mr(true, Mem::base_disp(Gp::R15, OFF_RET_SPILL_PTR), reg);
        }
    }

    /// Normal callees read overflow arguments from their caller's native frame.
    /// Tail callees consume a Store-owned buffer before the next safepoint or call.
    fn emit_store_overflow_args(&mut self, bytes: i32, tail: bool) {
        if !self.layout.is_store || bytes == 0 {
            return;
        }
        self.asm
            .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
        if tail {
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_TAIL_ARG_BUF),
            );
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
                SCRATCH_GP1,
            );
            for off in (0..bytes).step_by(8) {
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::Rsp, off));
                self.asm
                    .mov_mr(true, Mem::base_disp(SCRATCH_GP1, off), SCRATCH_GP2);
            }
        } else {
            self.asm.mov_mr(
                true,
                Mem::base_disp(SCRATCH_GP2, crate::x64::STORE_OFF_ARG_SPILL_PTR),
                Gp::Rsp,
            );
        }
    }

    fn emit_store_call_import(&mut self, f: u32, tail: bool) {
        if !tail {
            self.emit_store_save_ctx();
            self.asm.call_reloc(RelocTarget::Func(f));
            return;
        }
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
        );
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(SCRATCH_GP2, (f as i32) * 8),
        );
        self.emit_store_funcref_call(tail);
    }

    /// Dispatch the resolved StoreFuncRef in R10, preserving Wasm argument registers.
    /// Fast path skips reloading `R15`/`R14`/`R13` when targeting the current instance.
    fn emit_store_funcref_call(&mut self, tail: bool) {
        if !tail {
            self.emit_store_save_ctx();
        }
        self.asm.mov_rm(true, Gp::Rax, Mem::base(SCRATCH_GP2));
        let lbl_same = self.asm.new_label();
        self.asm
            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP2, 8));
        self.asm.cmp_rr(true, SCRATCH_GP1, Gp::R15);
        self.asm.jcc(Cond::E, lbl_same);
        self.asm.mov_rr(true, Gp::R15, SCRATCH_GP1);
        self.asm
            .mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
        self.asm.mov_rm(
            true,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
        );
        self.asm
            .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP2, 8));
        self.asm.bind(lbl_same);
        if !tail {
            self.asm.call_reg(Gp::Rax);
        }
    }

    fn emit_store_save_ctx(&mut self) {
        if self.layout.store_context_restore == crate::x64::StoreContextRestore::Shared {
            return; // Saved in the function prologue.
        }
        let slot = self
            .alloc
            .store_saved_r15_off
            .expect("Store call context slot");
        self.asm
            .mov_mr(true, Mem::base_disp(Gp::Rsp, slot), Gp::R15);
    }

    /// Restores caller's `R15`, `R14`, and `R13` immediately after a cross-module or indirect call.
    /// Uses ONLY `R15, R14, R13, R10` — preserves `R11d` (trap code) and all return registers!
    fn emit_store_restore_ctx(&mut self) {
        let slot = self
            .alloc
            .store_saved_r15_off
            .expect("store_saved_r15_off missing");
        if self.layout.store_context_restore == crate::x64::StoreContextRestore::Shared {
            let label = *self.restore_ctx.get_or_insert_with(|| self.asm.new_label());
            self.asm.call_label(label);
        } else {
            self.emit_store_restore_ctx_from_slot(slot);
        }
    }

    fn emit_store_restore_ctx_from_slot(&mut self, slot: i32) {
        self.asm
            .mov_rm(true, Gp::R15, Mem::base_disp(Gp::Rsp, slot));
        if self.module.memory.is_some() {
            self.asm
                .mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
            );
            self.asm
                .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP2, 8));
        }
    }

    pub(super) fn emit_store_restore_ctx_stub(&mut self) {
        if let Some(label) = self.restore_ctx {
            // The helper reuses the return-address word vacated by the guest call.
            let slot = self
                .alloc
                .store_saved_r15_off
                .expect("Store restore context slot");
            self.asm.bind(label);
            self.emit_store_restore_ctx_from_slot(slot + 8);
            self.asm.ret();
        }
    }

    /// Resolves and dispatches `call_indirect` (static `.rodata`, dynamic `Ctx` table, 32-bit or
    /// `table64`) or typed `call_ref` for `ci_id`.
    /// Returns `false` if a statically empty table jumped unconditionally to `TRAP_INDIRECT_CALL`.
    fn emit_ci_dispatch(&mut self, ci_id: u32, is_tail_jump: bool) -> bool {
        let ci = self.layout.ci_tables[ci_id as usize];
        let toob = self.trap_table_oob_lbl();
        let bad = self.trap_ci_lbl();
        if self.layout.is_store {
            if ci.is_call_ref {
                self.asm
                    .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                self.asm.jcc(Cond::E, bad);
                self.emit_speculation_barrier();
                self.emit_store_funcref_call(is_tail_jump);
                return true;
            }
            // `call_indirect` through `OFF_STORE_TABLE_DESCS[table_idx]`.
            let tbl = ci.dyn_table_desc_off;
            self.asm.mov_rm(
                ci.table_is64,
                SCRATCH_GP2,
                Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
            );
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
            );
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, tbl * 8));
            if ci.table_is64 {
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 8));
                self.asm.cmp_rr(true, SCRATCH_GP2, Gp::Rax);
            } else {
                self.asm
                    .cmp_rm(false, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
            }
            self.asm.jcc(Cond::Ae, toob);
            self.emit_speculation_barrier();
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
            );
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            // `SCRATCH_GP2` = `*const StoreFuncRef`; verify `canon_type_id <: exp_gt` using `Rax` & `R11`.
            let exp_ty = self.module.ci_sigs[ci_id as usize].type_idx;
            let exp_gt = self.module.gc_type(exp_ty);
            self.asm
                .mov_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP2, 16));
            if exp_gt.is_final {
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                );
                self.asm.cmp_rm(
                    false,
                    Gp::Rax,
                    Mem::base_disp(SCRATCH_GP1, (exp_gt.canon_id as i32) * 4),
                );
                self.asm.jcc(Cond::Ne, bad);
            } else {
                self.asm.shl_imm(true, Gp::Rax, 6);
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(SCRATCH_GP1, STORE_OFF_TYPE_DESCS_PTR),
                );
                if (exp_gt.depth as usize) < GC_DISPLAY_LEN {
                    let disp_off = 16 + (exp_gt.depth as i32) * 4;
                    self.asm.mov_rm(
                        false,
                        Gp::Rax,
                        Mem::indexed(SCRATCH_GP1, Gp::Rax, 1, disp_off),
                    );
                } else {
                    self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                    self.asm
                        .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::Rax, 8));
                    self.asm.cmp_ri(false, SCRATCH_GP1, exp_gt.depth as i32);
                    self.asm.jcc(Cond::B, bad);
                    self.asm.mov_rm(true, Gp::Rax, Mem::base_disp(Gp::Rax, 56));
                    self.asm.mov_rm(
                        false,
                        Gp::Rax,
                        Mem::base_disp(Gp::Rax, (exp_gt.depth as i32) * 4),
                    );
                }
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_CANON_MAP),
                );
                self.asm.cmp_rm(
                    false,
                    Gp::Rax,
                    Mem::base_disp(SCRATCH_GP1, (exp_gt.canon_id as i32) * 4),
                );
                self.asm.jcc(Cond::Ne, bad);
            }
            self.emit_speculation_barrier();
            self.emit_store_funcref_call(is_tail_jump);
            return true;
        }
        if ci.is_call_ref {
            self.asm
                .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            self.asm.sub_ri(true, SCRATCH_GP2, 1);
            self.asm.lea_rip(
                SCRATCH_GP1,
                RelocTarget::Rodata(self.layout.func_addr_ro_off),
            );
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            if is_tail_jump {
                self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
            } else {
                self.asm.call_reg(SCRATCH_GP1);
            }
            return true;
        }
        self.asm.mov_rm(
            ci.table_is64,
            SCRATCH_GP2,
            Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP),
        );
        if ci.dyn_table_desc_off >= 0 {
            if ci.table_is64 {
                self.asm.mov_rm(
                    false,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                );
                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
            } else {
                self.asm.cmp_rm(
                    false,
                    SCRATCH_GP2,
                    Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                );
            }
            self.asm.jcc(Cond::Ae, toob);
            self.emit_speculation_barrier();
            self.asm.mov_rm(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
            );
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
            );
            self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
            self.asm.jcc(Cond::E, bad);
            self.emit_speculation_barrier();
            self.asm.sub_ri(true, SCRATCH_GP2, 1);
            if let Some(ref gc) = self.layout.gc {
                // Wasm GC dynamic `call_indirect`: accept any function whose canonical type is a
                // subtype of the declared `call_indirect` type (`actual <: expected`).
                let exp_ty = self.module.ci_sigs[ci_id as usize].type_idx;
                let exp_gt = self.module.gc_type(exp_ty);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.func_canon_ro_off));
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                if exp_gt.is_final {
                    self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                    self.asm.jcc(Cond::Ne, bad);
                } else {
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.type_desc_ro_off));
                    self.asm.shl_imm(true, Gp::Rax, 6);
                    if (exp_gt.depth as usize) < GC_DISPLAY_LEN {
                        let disp_off = 24 + (exp_gt.depth as i32) * 4;
                        self.asm.mov_rm(
                            false,
                            Gp::Rax,
                            Mem::indexed(SCRATCH_GP1, Gp::Rax, 1, disp_off),
                        );
                        self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                        self.asm.jcc(Cond::Ne, bad);
                    } else {
                        self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                        self.asm
                            .mov_rm(false, SCRATCH_GP1, Mem::base_disp(Gp::Rax, 20));
                        self.asm.cmp_ri(false, SCRATCH_GP1, exp_gt.depth as i32);
                        self.asm.jcc(Cond::B, bad);
                        self.asm.movsxd_rm(Gp::Rax, Mem::base_disp(Gp::Rax, 16));
                        self.asm
                            .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(gc.type_desc_ro_off));
                        self.asm.add_rr(true, Gp::Rax, SCRATCH_GP1);
                        self.asm.mov_rm(
                            false,
                            Gp::Rax,
                            Mem::base_disp(Gp::Rax, (exp_gt.depth as i32) * 4),
                        );
                        self.asm.cmp_ri(false, Gp::Rax, exp_gt.canon_id as i32);
                        self.asm.jcc(Cond::Ne, bad);
                    }
                }
            } else {
                self.asm.lea_rip(
                    SCRATCH_GP1,
                    RelocTarget::Rodata(self.layout.func_sig_ro_off),
                );
                self.asm
                    .mov_rm(false, Gp::Rax, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                self.asm.cmp_ri(false, Gp::Rax, ci.canon_sig as i32);
                self.asm.jcc(Cond::Ne, bad);
            }
            self.emit_speculation_barrier();
            self.asm.lea_rip(
                SCRATCH_GP1,
                RelocTarget::Rodata(self.layout.func_addr_ro_off),
            );
            self.asm
                .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
            self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
            if is_tail_jump {
                self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
            } else {
                self.asm.call_reg(SCRATCH_GP1);
            }
            return true;
        }
        emit_static_dispatch(
            &mut self.asm,
            ci,
            toob,
            bad,
            self.layout.spectre_mitigations,
            is_tail_jump,
        )
    }

    fn emit_call_abi(
        &mut self,
        args: ValRange,
        rets: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
    ) -> Result<(), String> {
        self.clear_known_young();
        // For indirect call / call_ref, stash `idx` in `[r15 + OFF_SCRATCH_TMP]` so `emit_parallel_moves` can freely use R10 & R11.
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }
        // Marshal arguments using the unified typed ABI layout shared with `regalloc`.
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let entry_args = self.entry_call_args.as_ref().filter(|(end, _)| {
                direct_func.is_some() && self.cur_bb == 0 && *end == self.asm.code.len()
            });
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                let forwarded = matches!(dst, MoveLoc::Gp(reg) if entry_args.is_some_and(|(_, params)| {
                    CALL_GP_ARGS.iter().zip(params).any(|(&incoming, &param)| {
                        incoming == reg && param == Some(av)
                    })
                }));
                if !forwarded {
                    moves.push((dst, MoveLoc::from(self.loc(av)), ty));
                }
            }
            emit_parallel_moves(&mut self.asm, &moves);
            self.emit_store_overflow_args(arg_layout.stack_bytes, false);
        }

        // If the callee has overflow return values, publish our caller-owned stack return buffer pointer.
        let ret_vals = self.ir.pool_slice(rets);
        let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
        let ret_layout = layout_rets(&ret_tys)?;
        if ret_layout.stack_bytes > 0 {
            self.asm.lea(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::Rsp, self.alloc.ret_buf_off),
            );
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }

        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }

        // Check trap in `R11d` unless Step 8b proved a direct callee cannot trap (including no stack check!).
        let need_trap_check = match direct_func {
            Some(f) => self
                .fn_can_trap
                .is_none_or(|t| t.get(f as usize).copied().unwrap_or(true)),
            None => true,
        };
        if need_trap_check {
            let prop = self.trap_prop_lbl();
            self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
            self.asm.jcc(Cond::Ne, prop);
        }

        // Unpack return values from registers and caller-owned stack return buffer.
        if !ret_vals.is_empty() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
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
        self.clear_known_young();
        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }
        let arg_vals = self.ir.pool_slice(args);
        if !arg_vals.is_empty() {
            let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
            let arg_layout = layout_args(&arg_tys)?;
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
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
            self.asm.lea(
                true,
                SCRATCH_GP1,
                Mem::base_disp(Gp::Rsp, self.alloc.ret_buf_off),
            );
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }

        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }

        let lbl_ok = self.asm.new_label();
        let prop = self.trap_prop_lbl();
        let catch_lbl = self.edge_target_label(catch_bb.0, catch_args);
        self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
        self.asm.jcc(Cond::E, lbl_ok);
        self.asm.cmp_ri(
            false,
            SCRATCH_GP1,
            i32::from(crate::x64::INTERNAL_EXN_SIGNAL),
        );
        self.asm.jcc(Cond::E, catch_lbl);
        self.asm.jmp(prop);
        self.asm.bind(lbl_ok);

        if !ret_vals.is_empty() {
            let mut moves = Vec::with_capacity(ret_vals.len());
            for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                let src = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(self.alloc.ret_buf_off + off),
                };
                moves.push((MoveLoc::from(self.loc(rv)), src, ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if next_bb != Some(ok_bb.0) {
            self.asm.jmp(self.bb_labels[ok_bb.0 as usize]);
        }
        Ok(())
    }

    fn emit_tail_call(
        &mut self,
        args: ValRange,
        ci_idx: Option<(u32, Val)>,
        direct_func: Option<u32>,
        epilogue_follows: bool,
    ) -> Result<(), String> {
        let param_tys: Vec<Ty> = self.ir.params.iter().map(|&pv| self.ty(pv)).collect();
        let self_param_stack = layout_args(&param_tys)?.stack_bytes;
        let arg_vals = self.ir.pool_slice(args);
        let arg_tys: Vec<Ty> = arg_vals.iter().map(|&v| self.ty(v)).collect();
        let arg_layout = layout_args(&arg_tys)?;
        let can_tail_jump = self.layout.is_store || arg_layout.stack_bytes <= self_param_stack;

        if let Some((ci_id, idx_val)) = ci_idx {
            let ci = self.layout.ci_tables[ci_id as usize];
            let is64 = ci.is_call_ref || ci.table_is64;
            let ir = self.gp_read(idx_val, SCRATCH_GP2);
            self.asm
                .mov_mr(is64, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), ir);
        }

        if can_tail_jump {
            // True O(1)-stack tail call: overwrite caller's incoming stack-arg slots (above our
            // frame + saved callee-saved GP regs + return address), tear down our frame, and jump!
            if !arg_vals.is_empty() {
                let incoming_stack_base = self
                    .frame_size
                    .checked_add((self.used_callee_gp.len() as i32 + 1) * 8)
                    .ok_or("x64: tail call incoming stack base overflow")?;
                let mut moves = Vec::with_capacity(arg_vals.len());
                for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                    let dst = match slot {
                        AbiSlot::Gp(r) => MoveLoc::Gp(r),
                        AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                        AbiSlot::Stack(off) if self.layout.is_store => MoveLoc::Stack(off),
                        AbiSlot::Stack(off) => {
                            let s = incoming_stack_base
                                .checked_add(off)
                                .ok_or("x64: tail call stack arg overflow")?;
                            MoveLoc::Stack(s)
                        }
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
            // Restore original caller's overflow return buffer pointer before frame teardown.
            if let Some(ptr_slot) = self.alloc.saved_ret_ptr_off {
                self.asm
                    .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
                self.emit_publish_ret_spill(SCRATCH_GP1);
            }
            self.emit_epilogue_teardown();
            if let Some(f) = direct_local {
                self.asm.jmp_reloc(RelocTarget::Func(f));
            } else {
                if self.asm.guard_legacy_sse_vzeroupper {
                    self.asm.vzeroupper();
                }
                self.asm.jmp_reg(Gp::Rax);
            }
            return Ok(());
        }

        // Growing-arity / cross-module fallback: emit normal `call` forwarding caller's overflow
        // return buffer pointer, then restore ctx (if StoreCdylib) and return callee's regs + trap directly.
        if !arg_vals.is_empty() {
            let mut moves = Vec::with_capacity(arg_vals.len());
            for ((&av, &ty), slot) in arg_vals.iter().zip(&arg_tys).zip(arg_layout.slots) {
                let dst = match slot {
                    AbiSlot::Gp(r) => MoveLoc::Gp(r),
                    AbiSlot::Xmm(x) => MoveLoc::Xmm(x),
                    AbiSlot::Stack(off) => MoveLoc::Stack(off),
                };
                moves.push((dst, MoveLoc::from(self.loc(av)), ty));
            }
            emit_parallel_moves(&mut self.asm, &moves);
        }
        if let Some(ptr_slot) = self.alloc.saved_ret_ptr_off {
            self.asm
                .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
            self.emit_publish_ret_spill(SCRATCH_GP1);
        }
        let mut did_store_swap = false;
        if let Some(f) = direct_func {
            if self.layout.is_store && (f as usize) < self.module.imports.len() {
                self.emit_store_call_import(f, false);
                did_store_swap = true;
            } else {
                if self.layout.is_store && self.ir.callee_may_switch_context(f) {
                    self.emit_store_save_ctx();
                    did_store_swap = true;
                }
                self.asm.call_reloc(RelocTarget::Func(f));
            }
        } else if let Some((ci_id, _)) = ci_idx {
            if !self.emit_ci_dispatch(ci_id, false) {
                return Ok(());
            }
            did_store_swap = self.layout.is_store;
        }
        self.record_gc_safepoint(self.cur_inst)?;
        if did_store_swap {
            self.emit_store_restore_ctx();
        }
        // Return values & R11d trap status are already in exact ABI registers; tear down and return.
        let ep = *self.epilogue_ok.get_or_insert_with(|| self.asm.new_label());
        if !epilogue_follows {
            self.asm.jmp(ep);
        }
        Ok(())
    }

    pub(super) fn emit_call_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            Op::Call { func, args, rets } => self.emit_call_abi(args, rets, None, Some(func))?,
            Op::CallIndirect {
                ci_id,
                idx,
                args,
                rets,
            } => self.emit_call_abi(args, rets, Some((ci_id, idx)), None)?,
            Op::ExnAlloc { tag, args } => {
                let r = res.unwrap();
                let (ref fields, rec_size) = self.layout.tag_layouts[tag as usize];
                let arg_vals: Vec<Val> = self.ir.pool_slice(args).to_vec();
                let field_specs: Vec<(Ty, i32)> = fields.clone();
                if self.layout.is_store {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS),
                    );
                    self.asm.mov_rm(
                        false,
                        SCRATCH_GP1,
                        Mem::base_disp(SCRATCH_GP1, (tag as i32) * 4),
                    );
                    self.asm.mov_ri32(SCRATCH_GP2, rec_size);
                    self.asm
                        .call_reloc(RelocTarget::Helper(HELPER_STORE_EXN_ALLOC));
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
                    // `SCRATCH_GP2 (R10)` holds `exn_ptr` (with `global_tag_id` already written at `+0`).
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP2);
                    self.asm.mov_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        let mem = Mem::base_disp(SCRATCH_GP1, foff);
                        if ty.is_fp() {
                            let xr = self.fp_read(av, SCRATCH_FP1);
                            emit_fp_store(&mut self.asm, mem, xr, ty);
                        } else {
                            let gr = self.gp_read(av, SCRATCH_GP2);
                            self.asm.mov_mr(ty == Ty::I64, mem, gr);
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.gp_commit(r, d);
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    let lbl_oom = self.asm.new_label();
                    let lbl_ok = self.asm.new_label();
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 16));
                    self.asm.mov_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.add_ri(true, SCRATCH_GP2, rec_size as i32);
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, exn_off + 24));
                    self.asm.jcc(Cond::A, lbl_oom);
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, exn_off + 16), SCRATCH_GP2);
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP), SCRATCH_GP1);
                    self.asm
                        .add_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm
                        .mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 0), tag as i32);
                    self.asm.mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 4), 0);
                    for (av, (ty, foff)) in arg_vals.into_iter().zip(field_specs) {
                        let mem = Mem::base_disp(SCRATCH_GP1, foff);
                        if ty.is_fp() {
                            let xr = self.fp_read(av, SCRATCH_FP1);
                            emit_fp_store(&mut self.asm, mem, xr, ty);
                        } else {
                            let gr = self.gp_read(av, SCRATCH_GP2);
                            self.asm.mov_mr(ty == Ty::I64, mem, gr);
                        }
                    }
                    let d = self.gp_write_reg(r);
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(Gp::R15, OFF_SCRATCH_TMP));
                    self.gp_commit(r, d);
                    self.asm.jmp(lbl_ok);
                    self.asm.bind(lbl_oom);
                    self.asm
                        .mov_ri32(SCRATCH_GP1, u32::from(crate::x64::TRAP_ALLOC_FAILED));
                    let ep = self.epilogue_trap_lbl();
                    self.asm.jmp(ep);
                    self.asm.bind(lbl_ok);
                }
            }
            Op::ExnSetActive(h) => {
                let hr = self.gp_read(h, SCRATCH_GP1);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP2, STORE_OFF_EXN_ACTIVE), hr);
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm.mov_mr(true, Mem::base_disp(Gp::R15, exn_off), hr);
                }
            }
            Op::ExnGetActive => {
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm
                        .mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, STORE_OFF_EXN_ACTIVE));
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm.mov_rm(true, d, Mem::base_disp(Gp::R15, exn_off));
                }
                self.gp_commit(r, d);
            }
            Op::ExnClearActive => {
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                if self.layout.is_store {
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(Gp::R15, OFF_STORE_PTR));
                    self.asm.mov_mr(
                        true,
                        Mem::base_disp(SCRATCH_GP2, STORE_OFF_EXN_ACTIVE),
                        SCRATCH_GP1,
                    );
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_mr(true, Mem::base_disp(Gp::R15, exn_off), SCRATCH_GP1);
                }
            }
            Op::ExnGetTag(h) => {
                let r = res.unwrap();
                let hr = self.gp_read(h, SCRATCH_GP2);
                let d = self.gp_write_reg(r);
                if self.layout.is_store {
                    self.asm.mov_rm(false, d, Mem::base_disp(hr, 0));
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm.add_rr(true, SCRATCH_GP1, hr);
                    self.asm.mov_rm(false, d, Mem::base_disp(SCRATCH_GP1, 0));
                }
                self.gp_commit(r, d);
            }
            Op::TagId(tag) => {
                let r = res.unwrap();
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS),
                );
                let d = self.gp_write_reg(r);
                self.asm
                    .mov_rm(false, d, Mem::base_disp(SCRATCH_GP1, (tag as i32) * 4));
                self.gp_commit(r, d);
            }
            Op::FuncRef(func) => {
                let r = res.unwrap();
                self.asm.mov_rm(
                    true,
                    SCRATCH_GP1,
                    Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
                );
                let d = self.gp_write_reg(r);
                self.asm
                    .mov_rm(true, d, Mem::base_disp(SCRATCH_GP1, (func as i32) * 8));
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
                let hr = self.gp_read(handle, SCRATCH_GP2);
                let mem = if self.layout.is_store {
                    Mem::base_disp(hr, foff)
                } else {
                    let exn_off = self.layout.exn_state_off.expect("exn_state_off missing");
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, exn_off + 8));
                    self.asm.add_rr(true, SCRATCH_GP1, hr);
                    Mem::base_disp(SCRATCH_GP1, foff)
                };
                if ty.is_fp() {
                    let d = self.fp_write_reg(r);
                    match ty {
                        Ty::F32 => self.asm.movss_xm(d, mem),
                        Ty::F64 => self.asm.movsd_xm(d, mem),
                        Ty::V128 => self.asm.movdqu_xm(d, mem),
                        _ => unreachable!(),
                    }
                    self.fp_commit(r, d);
                } else {
                    let d = self.gp_write_reg(r);
                    self.asm.mov_rm(ty == Ty::I64, d, mem);
                    self.gp_commit(r, d);
                }
            }
            Op::PgoFuncEnter(def_idx) => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let off = (crate::pgo::WTPGO2_HEADER_BYTES as i32)
                        .checked_add((def_idx as i32) * 8)
                        .ok_or("x64: PgoFuncEnter offset overflow")?;
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, pgo.ctx_ptr_off));
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, off));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, off), SCRATCH_GP2);
                }
            }
            Op::PgoRecordCi { site, ci_id, idx } => {
                if let Some(ref pgo) = self.layout.pgo_gen {
                    let ci = self.layout.ci_tables[ci_id as usize];
                    let is64 = ci.is_call_ref || ci.table_is64;
                    let ir = self.gp_read(idx, SCRATCH_GP2);
                    if ir != SCRATCH_GP2 {
                        self.asm.mov_rr(is64, SCRATCH_GP2, ir);
                    }
                    let lbl_done = self.asm.new_label();
                    // Resolve `(ci_id, SCRATCH_GP2) -> Rax = 1-based tag (func_idx + 1)`, or jump `lbl_done` if invalid/null.
                    if ci.is_call_ref {
                        self.asm.mov_rr(true, Gp::Rax, SCRATCH_GP2);
                        self.asm.test_rr(true, Gp::Rax, Gp::Rax);
                        self.asm.jcc(Cond::E, lbl_done);
                    } else if ci.dyn_table_desc_off >= 0 {
                        if ci.table_is64 {
                            self.asm.mov_rm(
                                false,
                                SCRATCH_GP1,
                                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                            );
                            self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                        } else {
                            self.asm.cmp_rm(
                                false,
                                SCRATCH_GP2,
                                Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                            );
                        }
                        self.asm.jcc(Cond::Ae, lbl_done);
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
                        );
                        self.asm.mov_rm(
                            true,
                            Gp::Rax,
                            Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
                        );
                        self.asm.test_rr(true, Gp::Rax, Gp::Rax);
                        self.asm.jcc(Cond::E, lbl_done);
                    } else {
                        if ci.span == 0 || ci.pgo_func_id_ro_off == 0 {
                            self.asm.jmp(lbl_done);
                        } else {
                            if ci.table_is64 {
                                self.asm.mov_ri32(SCRATCH_GP1, ci.table_len);
                                self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                            } else {
                                self.asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
                            }
                            self.asm.jcc(Cond::Ae, lbl_done);
                            if ci.min_slot > 0 {
                                self.asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
                            }
                            self.asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
                            self.asm.jcc(Cond::Ae, lbl_done);
                            self.asm
                                .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.pgo_func_id_ro_off));
                            self.asm.mov_rm(
                                false,
                                Gp::Rax,
                                Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0),
                            );
                            self.asm.test_rr(false, Gp::Rax, Gp::Rax);
                            self.asm.jcc(Cond::E, lbl_done);
                        }
                    }
                    // `Eax = func_idx` (0-based). Update 64-byte `WTPGO2` 3-slot inline polymorphic counter table:
                    //   +0: total_hits (u64), +8: top_hits (u64), +16: top_target (u32), +20: n_targets (u32),
                    //   +24..36: target_funcs[0..3] (u32), +36: pad (0), +40..64: target_hits[0..3] (u64).
                    self.asm.sub_ri(false, Gp::Rax, 1);
                    let slot_off = (crate::pgo::WTPGO2_HEADER_BYTES as i32)
                        .checked_add((pgo.n_defs as i32) * 8)
                        .and_then(|v| {
                            v.checked_add((site as i32) * (crate::pgo::WTPGO2_CI_SITE_BYTES as i32))
                        })
                        .ok_or("x64: PgoRecordCi slot offset overflow")?;
                    self.asm
                        .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::R15, pgo.ctx_ptr_off));
                    self.asm.add_ri(true, SCRATCH_GP1, slot_off);
                    // total_hits += 1
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 0));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 0), SCRATCH_GP2);
                    // Load n_targets (0..=3) -> SCRATCH_GP2 (32-bit)
                    self.asm
                        .mov_rm(false, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 20));
                    let lbl_chk_1 = self.asm.new_label();
                    let lbl_chk_2 = self.asm.new_label();
                    let lbl_ins_0 = self.asm.new_label();
                    let lbl_ins_1 = self.asm.new_label();
                    let lbl_ins_2 = self.asm.new_label();
                    let lbl_evict = self.asm.new_label();
                    let lbl_update_top = self.asm.new_label();
                    // Slot 0 check
                    self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, lbl_ins_0);
                    self.asm
                        .cmp_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 24));
                    self.asm.jcc(Cond::Ne, lbl_chk_1);
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 40));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 40), SCRATCH_GP2);
                    self.asm.jmp(lbl_update_top);
                    // Slot 1 check
                    self.asm.bind(lbl_chk_1);
                    self.asm.cmp_ri(false, SCRATCH_GP2, 1);
                    self.asm.jcc(Cond::Be, lbl_ins_1);
                    self.asm
                        .cmp_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 28));
                    self.asm.jcc(Cond::Ne, lbl_chk_2);
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 48));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 48), SCRATCH_GP2);
                    self.asm.jmp(lbl_update_top);
                    // Slot 2 check
                    self.asm.bind(lbl_chk_2);
                    self.asm.cmp_ri(false, SCRATCH_GP2, 2);
                    self.asm.jcc(Cond::Be, lbl_ins_2);
                    self.asm
                        .cmp_rm(false, Gp::Rax, Mem::base_disp(SCRATCH_GP1, 32));
                    self.asm.jcc(Cond::Ne, lbl_evict);
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 56));
                    self.asm.add_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 56), SCRATCH_GP2);
                    self.asm.jmp(lbl_update_top);
                    // Insert into empty slot 0 / 1 / 2
                    self.asm.bind(lbl_ins_0);
                    self.asm.mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 20), 1);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 24), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 40), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    self.asm.jmp(lbl_update_top);
                    self.asm.bind(lbl_ins_1);
                    self.asm.mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 20), 2);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 28), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 48), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    self.asm.jmp(lbl_update_top);
                    self.asm.bind(lbl_ins_2);
                    self.asm.mov_mi32(false, Mem::base_disp(SCRATCH_GP1, 20), 3);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 32), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 56), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    self.asm.jmp(lbl_update_top);
                    // 4th+ distinct target: decrement min-hit slot (or replace if 0) to keep top-3 accurate
                    // and guarantee `target_hits[k] <= total_hits` with zero allocation.
                    self.asm.bind(lbl_evict);
                    let lbl_try_1 = self.asm.new_label();
                    let lbl_min_2 = self.asm.new_label();
                    let lbl_rep_0 = self.asm.new_label();
                    let lbl_rep_1 = self.asm.new_label();
                    let lbl_rep_2 = self.asm.new_label();
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 40));
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 48));
                    self.asm.jcc(Cond::A, lbl_try_1);
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 56));
                    self.asm.jcc(Cond::A, lbl_min_2);
                    // Slot 0 is minimum
                    self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, lbl_rep_0);
                    self.asm.sub_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 40), SCRATCH_GP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_rep_0);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 24), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 40), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    self.asm.jmp(lbl_update_top);
                    // h1 < h0: compare h1 vs h2
                    self.asm.bind(lbl_try_1);
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 48));
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 56));
                    self.asm.jcc(Cond::A, lbl_min_2);
                    // Slot 1 is minimum
                    self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, lbl_rep_1);
                    self.asm.sub_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 48), SCRATCH_GP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_rep_1);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 28), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 48), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    self.asm.jmp(lbl_update_top);
                    // Slot 2 is minimum
                    self.asm.bind(lbl_min_2);
                    self.asm
                        .mov_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 56));
                    self.asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
                    self.asm.jcc(Cond::E, lbl_rep_2);
                    self.asm.sub_ri(true, SCRATCH_GP2, 1);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 56), SCRATCH_GP2);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_rep_2);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 32), Gp::Rax);
                    self.asm.mov_mi32(true, Mem::base_disp(SCRATCH_GP1, 56), 1);
                    self.asm.mov_ri32(SCRATCH_GP2, 1);
                    // Update `top_hits` / `top_target` if `SCRATCH_GP2 > top_hits`
                    self.asm.bind(lbl_update_top);
                    self.asm
                        .cmp_rm(true, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
                    self.asm.jcc(Cond::Be, lbl_done);
                    self.asm
                        .mov_mr(true, Mem::base_disp(SCRATCH_GP1, 8), SCRATCH_GP2);
                    self.asm
                        .mov_mr(false, Mem::base_disp(SCRATCH_GP1, 16), Gp::Rax);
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
                let ir = self.gp_read(idx, SCRATCH_GP2);
                if ir != SCRATCH_GP2 {
                    self.asm.mov_rr(is64, SCRATCH_GP2, ir);
                }
                let d = self.gp_write_reg(r);
                let lbl_false = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                if self.layout.is_store {
                    if ci.is_call_ref {
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
                        );
                        self.asm.cmp_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(SCRATCH_GP1, (expected_func as i32) * 8),
                        );
                        self.asm.setcc(Cond::E, d);
                        self.asm.movzx_rr8(d, d);
                        self.asm.jmp(lbl_done);
                    } else {
                        let tbl = ci.dyn_table_desc_off;
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, OFF_STORE_TABLE_DESCS),
                        );
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, tbl * 8));
                        if ci.table_is64 {
                            // Keep `SCRATCH_GP1` (`StoreTableDesc*`) intact even when `r`
                            // is spilled (`d == SCRATCH_GP1`): test upper 32 bits in-place
                            // via `ror`/`shr`, then compare low 32 bits against `cur_len`.
                            self.asm.ror_imm(true, SCRATCH_GP2, 32);
                            self.asm.test_rr(false, SCRATCH_GP2, SCRATCH_GP2);
                            self.asm.jcc(Cond::Ne, lbl_false);
                            self.asm.shr_imm(true, SCRATCH_GP2, 32);
                        }
                        self.asm
                            .cmp_rm(false, SCRATCH_GP2, Mem::base_disp(SCRATCH_GP1, 8));
                        self.asm.jcc(Cond::Ae, lbl_false);
                        self.emit_speculation_barrier();
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(SCRATCH_GP1, 0));
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
                        );
                        self.asm.mov_rm(
                            true,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, OFF_STORE_FUNC_REFS),
                        );
                        self.asm.cmp_rm(
                            true,
                            SCRATCH_GP2,
                            Mem::base_disp(SCRATCH_GP1, (expected_func as i32) * 8),
                        );
                        self.asm.setcc(Cond::E, d);
                        self.asm.movzx_rr8(d, d);
                        self.asm.jmp(lbl_done);
                    }
                } else if ci.is_call_ref {
                    self.asm.mov_ri64(SCRATCH_GP1, u64::from(expected_func) + 1);
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                } else if ci.dyn_table_desc_off >= 0 {
                    if ci.table_is64 {
                        self.asm.mov_rm(
                            false,
                            SCRATCH_GP1,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                        );
                        self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_rm(
                            false,
                            SCRATCH_GP2,
                            Mem::base_disp(Gp::R15, ci.dyn_table_desc_off + 8),
                        );
                    }
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, ci.dyn_table_desc_off),
                    );
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP2,
                        Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 8, 0),
                    );
                    self.asm.mov_ri64(SCRATCH_GP1, u64::from(expected_func) + 1);
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                } else if ci.span > 0 {
                    if ci.table_is64 {
                        self.asm.mov_ri32(SCRATCH_GP1, ci.table_len);
                        self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    } else {
                        self.asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
                    }
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    if ci.min_slot > 0 {
                        self.asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
                    }
                    self.asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
                    self.asm.jcc(Cond::Ae, lbl_false);
                    self.emit_speculation_barrier();
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.rodata_off));
                    self.asm
                        .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                    self.asm.add_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm
                        .lea_rip(SCRATCH_GP1, RelocTarget::Func(expected_func));
                    self.asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
                    self.asm.setcc(Cond::E, d);
                    self.asm.movzx_rr8(d, d);
                    self.asm.jmp(lbl_done);
                }
                self.asm.bind(lbl_false);
                self.asm.xor_rr(false, d, d);
                self.asm.bind(lbl_done);
                self.gp_commit(r, d);
            }
            _ => unreachable!("expected a call opcode"),
        }
        Ok(())
    }

    pub(super) fn emit_term(
        &mut self,
        term: Term,
        next_bb: Option<u32>,
        epilogue_follows: bool,
        budget: Option<&CompileBudget>,
        charged_rodata: &mut usize,
    ) -> Result<(), String> {
        let mut wide_regs = self.seed_wide_regs;
        while wide_regs != 0 {
            let index = wide_regs.trailing_zeros() as u8;
            wide_regs &= wide_regs - 1;
            let reg = Xmm::from_id(index);
            self.asm.vinserti128_yyx(reg, reg, reg, 1);
        }
        let prev_flags = self.live_flags.take();
        let (pgo_then_edge, pgo_else_edge) = self.pgo_cond_edges_for_cur_bb();
        // ref.as_non_null is represented as a comparison and a trap edge.
        let mut folded_pgo_edge: Option<u32> = None;
        let term = match term {
            Term::CmpBranch {
                kind: CmpBranchKind::I64Imm(op @ (CmpOp::Eq | CmpOp::Ne), 0),
                a,
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } if self.is_known_nonnull(a) => {
                let (target, args) = if op == CmpOp::Ne {
                    folded_pgo_edge = pgo_then_edge;
                    (then_bb, then_args)
                } else {
                    folded_pgo_edge = pgo_else_edge;
                    (else_bb, else_args)
                };
                Term::Jump { target, args }
            }
            other => other,
        };
        match term {
            Term::Jump { target, args } => {
                if let Some(edge_id) = folded_pgo_edge {
                    self.emit_pgo_edge_inc(edge_id)?;
                }
                self.emit_edge_moves(target.0, args);
                if next_bb != Some(target.0) {
                    self.asm.jmp(self.bb_labels[target.0 as usize]);
                }
            }
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let reuse_zero = prev_flags
                    == Some(LiveFlags::IntZero {
                        is64: false,
                        val: cond,
                    });
                let loop_backedge_inline = next_bb != Some(then_bb.0)
                    && self.ir.blocks[then_bb.0 as usize].is_loop_header
                    && self.edge_has_moves(then_bb.0, then_args);
                if pgo_then_edge.is_none()
                    && pgo_else_edge.is_none()
                    && loop_backedge_inline
                    && self
                        .can_hoist_flag_preserving_moves(then_bb.0, then_args, else_bb.0, else_args)
                {
                    if !reuse_zero && self.can_hoist_moves_before_cmp(then_bb.0, then_args, &[cond])
                    {
                        self.emit_edge_moves(then_bb.0, then_args);
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    } else {
                        if !reuse_zero {
                            let cr = self.gp_read(cond, SCRATCH_GP1);
                            self.asm.test_rr(false, cr, cr);
                        }
                        self.emit_edge_moves(then_bb.0, then_args);
                    }
                    self.asm.jcc(Cond::Ne, self.bb_labels[then_bb.0 as usize]);
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                    }
                } else if next_bb == Some(then_bb.0) || loop_backedge_inline {
                    let else_lbl =
                        self.edge_target_label_with_pgo(else_bb.0, else_args, pgo_else_edge);
                    if !reuse_zero {
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::E, else_lbl);
                    if let Some(edge_id) = pgo_then_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(then_bb.0, then_args);
                    if next_bb != Some(then_bb.0) {
                        self.asm.jmp(self.bb_labels[then_bb.0 as usize]);
                    }
                } else {
                    let then_lbl =
                        self.edge_target_label_with_pgo(then_bb.0, then_args, pgo_then_edge);
                    if !reuse_zero {
                        let cr = self.gp_read(cond, SCRATCH_GP1);
                        self.asm.test_rr(false, cr, cr);
                    }
                    self.asm.jcc(Cond::Ne, then_lbl);
                    if let Some(edge_id) = pgo_else_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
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
                // Fast fallthrough when `then_bb` is next, OR inline hot backedge moves when
                // targeting a rotated loop header whose backedge requires register moves (avoids
                // emitting a 2-jump cold trampoline per iteration).
                let fp_self_cond = match kind {
                    CmpBranchKind::F32(CmpOp::Eq) | CmpBranchKind::F64(CmpOp::Eq) if a == b => {
                        Some(Cond::Np)
                    }
                    CmpBranchKind::F32(CmpOp::Ne) | CmpBranchKind::F64(CmpOp::Ne) if a == b => {
                        Some(Cond::P)
                    }
                    _ => None,
                };
                let is_int_cmp = matches!(
                    kind,
                    CmpBranchKind::I32(_)
                        | CmpBranchKind::I32Imm(_, _)
                        | CmpBranchKind::I64(_)
                        | CmpBranchKind::I64Imm(_, _)
                );
                let can_invert = fp_self_cond.is_some() || is_int_cmp;
                let loop_backedge_inline = next_bb != Some(then_bb.0)
                    && can_invert
                    && self.ir.blocks[then_bb.0 as usize].is_loop_header
                    && self.edge_has_moves(then_bb.0, then_args);
                if pgo_then_edge.is_none()
                    && pgo_else_edge.is_none()
                    && loop_backedge_inline
                    && is_int_cmp
                    && self
                        .can_hoist_flag_preserving_moves(then_bb.0, then_args, else_bb.0, else_args)
                {
                    let cmp_vals: &[Val] = match kind {
                        CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..) => &[a],
                        _ => &[a, b],
                    };
                    let cond = if !self.will_reuse_int_flags(prev_flags, kind, a, b)
                        && self.can_hoist_moves_before_cmp(then_bb.0, then_args, cmp_vals)
                    {
                        self.emit_edge_moves(then_bb.0, then_args);
                        self.emit_int_cmp_flags_reusing(None, kind, a, b)
                    } else {
                        let c = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                        self.emit_edge_moves(then_bb.0, then_args);
                        c
                    };
                    self.asm.jcc(cond, self.bb_labels[then_bb.0 as usize]);
                    self.emit_edge_moves(else_bb.0, else_args);
                    if next_bb != Some(else_bb.0) {
                        self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                    }
                    return Ok(());
                }
                let invert_to_else =
                    (next_bb == Some(then_bb.0) && can_invert) || loop_backedge_inline;
                if invert_to_else {
                    let else_lbl =
                        self.edge_target_label_with_pgo(else_bb.0, else_args, pgo_else_edge);
                    match kind {
                        CmpBranchKind::I32(_)
                        | CmpBranchKind::I32Imm(..)
                        | CmpBranchKind::I64(_)
                        | CmpBranchKind::I64Imm(..) => {
                            let cond = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                            self.asm.jcc(cond.invert(), else_lbl);
                        }
                        CmpBranchKind::F32(_) | CmpBranchKind::F64(_) => {
                            let is64 = matches!(kind, CmpBranchKind::F64(_));
                            let ar = self.fp_read(a, SCRATCH_FP1);
                            if is64 {
                                self.asm.ucomisd(ar, ar);
                            } else {
                                self.asm.ucomiss(ar, ar);
                            }
                            self.asm.jcc(fp_self_cond.unwrap().invert(), else_lbl);
                        }
                    }
                    if let Some(edge_id) = pgo_then_edge {
                        self.emit_pgo_edge_inc(edge_id)?;
                    }
                    self.emit_edge_moves(then_bb.0, then_args);
                    if next_bb != Some(then_bb.0) {
                        self.asm.jmp(self.bb_labels[then_bb.0 as usize]);
                    }
                    return Ok(());
                }
                let then_lbl = self.edge_target_label_with_pgo(then_bb.0, then_args, pgo_then_edge);
                match kind {
                    CmpBranchKind::I32(_)
                    | CmpBranchKind::I32Imm(..)
                    | CmpBranchKind::I64(_)
                    | CmpBranchKind::I64Imm(..) => {
                        let cond = self.emit_int_cmp_flags_reusing(prev_flags, kind, a, b);
                        self.asm.jcc(cond, then_lbl);
                    }
                    CmpBranchKind::F32(cop) | CmpBranchKind::F64(cop) => {
                        let is64 = matches!(kind, CmpBranchKind::F64(_));
                        match cop {
                            CmpOp::Eq if a == b => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                if is64 {
                                    self.asm.ucomisd(ar, ar);
                                } else {
                                    self.asm.ucomiss(ar, ar);
                                }
                                self.asm.jcc(Cond::Np, then_lbl);
                            }
                            CmpOp::Ne if a == b => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                if is64 {
                                    self.asm.ucomisd(ar, ar);
                                } else {
                                    self.asm.ucomiss(ar, ar);
                                }
                                self.asm.jcc(Cond::P, then_lbl);
                            }
                            CmpOp::Eq => {
                                let fall = self.asm.new_label();
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::P, fall);
                                self.asm.jcc(Cond::E, then_lbl);
                                self.asm.bind(fall);
                            }
                            CmpOp::Ne => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::P, then_lbl);
                                self.asm.jcc(Cond::Ne, then_lbl);
                            }
                            CmpOp::GtS => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::A, then_lbl);
                            }
                            CmpOp::GeS => {
                                let ar = self.fp_read(a, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, ar, b);
                                self.asm.jcc(Cond::Ae, then_lbl);
                            }
                            CmpOp::LtS => {
                                let br = self.fp_read(b, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, br, a);
                                self.asm.jcc(Cond::A, then_lbl);
                            }
                            CmpOp::LeS => {
                                let br = self.fp_read(b, SCRATCH_FP1);
                                self.emit_ucomi_rhs(is64, br, a);
                                self.asm.jcc(Cond::Ae, then_lbl);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                if let Some(edge_id) = pgo_else_edge {
                    self.emit_pgo_edge_inc(edge_id)?;
                }
                self.emit_edge_moves(else_bb.0, else_args);
                if next_bb != Some(else_bb.0) {
                    self.asm.jmp(self.bb_labels[else_bb.0 as usize]);
                }
            }
            Term::BrTable { idx, table_idx } => {
                let bt = &self.ir.br_tables[table_idx as usize];
                let n_targets = bt.targets.len();
                let default = bt.default;
                // Tiny switches can dispatch with direct branches, saving
                // the range check and dependent load from the jump table.
                if n_targets <= 4 {
                    if n_targets != 0 {
                        let index = self.gp_read(idx, SCRATCH_GP2);
                        for case in 0..n_targets {
                            let (bb, args) = bt.targets[case];
                            if (bb, args) == default {
                                continue;
                            }
                            let label = self.edge_target_label(bb.0, args);
                            if case == 0 {
                                self.asm.test_rr(false, index, index);
                            } else {
                                self.asm.cmp_ri(false, index, case as i32);
                            }
                            self.asm.jcc(Cond::E, label);
                        }
                    }
                    self.emit_edge_moves(default.0.0, default.1);
                    if next_bb != Some(default.0.0) {
                        self.asm.jmp(self.bb_labels[default.0.0 as usize]);
                    }
                    return Ok(());
                }
                // Pre-reserve jump-table rodata against BOTH per-function and cross-worker caps
                // BEFORE cloning targets or allocating jump-table labels/bytes.
                let est_rodata = n_targets.saturating_mul(4).saturating_add(4);
                let projected_rodata = self.asm.local_rodata.len().saturating_add(est_rodata);
                if projected_rodata > MAX_FN_LOCAL_RODATA_BYTES {
                    return Err(format!(
                        "x64: function {} local_rodata ({projected_rodata} B) exceeds cap {MAX_FN_LOCAL_RODATA_BYTES} B",
                        self.ir.func_index
                    ));
                }
                if let Some(b) = budget {
                    let dr = projected_rodata.saturating_sub(*charged_rodata);
                    if dr > 0 {
                        b.charge_rodata(dr)?;
                        *charged_rodata = projected_rodata;
                    }
                }
                let targets = bt.targets.clone();
                let ir = self.gp_read(idx, SCRATCH_GP2);
                if ir != SCRATCH_GP2 {
                    self.asm.mov_rr(false, SCRATCH_GP2, ir);
                }
                let def_lbl = self.edge_target_label(default.0.0, default.1);
                let mut tbl_lbls = Vec::with_capacity(targets.len());
                for (bb, args) in targets {
                    tbl_lbls.push(self.edge_target_label(bb.0, args));
                }
                self.asm.cmp_ri(false, SCRATCH_GP2, tbl_lbls.len() as i32);
                self.asm.jcc(Cond::Ae, def_lbl);
                self.emit_speculation_barrier();
                let jt_off = self.asm.add_jump_table(&tbl_lbls);
                self.asm
                    .lea_rip(SCRATCH_GP1, RelocTarget::LocalRodata(jt_off));
                self.asm
                    .movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
                self.asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
                self.asm.jmp_reg(SCRATCH_GP1);
            }
            Term::Return { vals } => {
                let ret_vals = self.ir.pool_slice(vals);
                if !ret_vals.is_empty() {
                    let ret_tys: Vec<Ty> = ret_vals.iter().map(|&v| self.ty(v)).collect();
                    let ret_layout = layout_rets(&ret_tys)?;
                    // First store any overflow return values into the caller-owned return buffer
                    // BEFORE `emit_parallel_moves` modifies return registers!
                    if ret_layout.stack_bytes > 0 {
                        let ptr_slot = self
                            .alloc
                            .saved_ret_ptr_off
                            .expect("saved_ret_ptr_off missing");
                        self.asm
                            .mov_rm(true, SCRATCH_GP1, Mem::base_disp(Gp::Rsp, ptr_slot));
                        for ((&rv, &ty), &slot) in
                            ret_vals.iter().zip(&ret_tys).zip(&ret_layout.slots)
                        {
                            if let AbiSlot::Stack(buf_off) = slot {
                                let mem = Mem::base_disp(SCRATCH_GP1, buf_off);
                                match self.loc(rv) {
                                    Loc::Remat(RematConst::I32(c)) => {
                                        self.asm.mov_mi32(false, mem, c)
                                    }
                                    Loc::Remat(RematConst::I64(c)) if i32::try_from(c).is_ok() => {
                                        self.asm.mov_mi32(true, mem, c as i32);
                                    }
                                    Loc::Remat(RematConst::F32(bits)) => {
                                        self.asm.mov_mi32(false, mem, bits as i32);
                                    }
                                    Loc::Remat(RematConst::F64(bits))
                                        if i32::try_from(bits as i64).is_ok() =>
                                    {
                                        self.asm.mov_mi32(true, mem, bits as i64 as i32);
                                    }
                                    _ if ty.is_fp() => {
                                        let xr = self.fp_read(rv, SCRATCH_FP2);
                                        emit_fp_store(&mut self.asm, mem, xr, ty);
                                    }
                                    _ => {
                                        let gr = self.gp_read(rv, SCRATCH_GP2);
                                        self.asm.mov_mr(ty == Ty::I64, mem, gr);
                                    }
                                }
                            }
                        }
                    }
                    let mut moves = Vec::with_capacity(ret_vals.len());
                    for ((&rv, &ty), slot) in ret_vals.iter().zip(&ret_tys).zip(ret_layout.slots) {
                        match slot {
                            AbiSlot::Gp(r) => {
                                moves.push((MoveLoc::Gp(r), MoveLoc::from(self.loc(rv)), ty))
                            }
                            AbiSlot::Xmm(x) => {
                                moves.push((MoveLoc::Xmm(x), MoveLoc::from(self.loc(rv)), ty))
                            }
                            AbiSlot::Stack(_) => {}
                        }
                    }
                    emit_parallel_moves(&mut self.asm, &moves);
                }
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                if self.frame_size == 0
                    && self.used_callee_gp.is_empty()
                    && self.alloc.used_callee_xmm.is_empty()
                {
                    self.asm.ret();
                } else {
                    let ep = *self.epilogue_ok.get_or_insert_with(|| self.asm.new_label());
                    // The last emitted block can fall straight into `epilogue_ok`.
                    if !epilogue_follows {
                        self.asm.jmp(ep);
                    }
                }
            }
            Term::ReturnCall { func, args } => {
                self.emit_tail_call(args, None, Some(func), epilogue_follows)?;
            }
            Term::ReturnCallIndirect { ci_id, idx, args } => {
                self.emit_tail_call(args, Some((ci_id, idx)), None, epilogue_follows)?;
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
                    .mov_ri32(SCRATCH_GP1, u32::from(crate::x64::INTERNAL_EXN_SIGNAL));
                let ep = self.epilogue_trap_lbl();
                self.asm.jmp(ep);
            }
            Term::Unreachable => {
                let lbl = self.trap_unreach_lbl();
                self.asm.jmp(lbl);
            }
        }
        Ok(())
    }

    fn emit_store_cont_val(&mut self, v: Val, word_off: i32) -> i32 {
        let off = self.alloc.cont_buf_off + word_off * 8;
        let mem = Mem::base_disp(Gp::Rsp, off);
        let ty = self.ty(v);
        match ty {
            Ty::I32 => {
                let r = self.gp_read(v, SCRATCH_GP1);
                self.asm.mov_rr(false, SCRATCH_GP2, r);
                self.asm.mov_mr(true, mem, SCRATCH_GP2);
                word_off + 1
            }
            Ty::I64 => {
                let r = self.gp_read(v, SCRATCH_GP1);
                self.asm.mov_mr(true, mem, r);
                word_off + 1
            }
            Ty::F32 => {
                let x = self.fp_read(v, SCRATCH_FP1);
                self.asm.xor_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.mov_mr(true, mem, SCRATCH_GP1);
                self.asm.movss_mx(mem, x);
                word_off + 1
            }
            Ty::F64 => {
                let x = self.fp_read(v, SCRATCH_FP1);
                self.asm.movsd_mx(mem, x);
                word_off + 1
            }
            Ty::V128 => {
                let x = self.fp_read(v, SCRATCH_FP1);
                self.asm.movdqu_mx(mem, x);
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
        self.asm.mov_ri32(Gp::Rdi, op_kind);
        self.asm.lea(
            true,
            Gp::Rdx,
            Mem::base_disp(Gp::Rsp, self.alloc.cont_buf_off),
        );
        self.asm.mov_ri64(Gp::Rcx, payload_len_words as u64);
        self.asm
            .call_reloc(RelocTarget::Helper(HELPER_STORE_CONT_OP));
        self.record_gc_safepoint(self.cur_inst)?;
        self.spill_cache.clear();
        if self.module.memory.is_some() {
            self.asm
                .mov_rm(true, Gp::R14, Mem::base_disp(Gp::R15, OFF_MEM_BASE));
            self.asm.mov_rm(
                true,
                SCRATCH_GP2,
                Mem::base_disp(Gp::R15, OFF_MEM_RESERVE_BYTES),
            );
            self.asm
                .mov_rm(true, Gp::R13, Mem::base_disp(SCRATCH_GP2, 8));
        }
        Ok(())
    }

    pub(super) fn emit_cont_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        if let Op::ContReadResult { word_off, ty, .. } = op {
            let r = res.unwrap();
            let off = self.alloc.cont_buf_off + (word_off as i32) * 8;
            let mem = Mem::base_disp(Gp::Rsp, off);
            if ty.is_fp() {
                let d = self.fp_write_reg(r);
                match ty {
                    Ty::F32 => self.asm.movss_xm(d, mem),
                    Ty::F64 => self.asm.movsd_xm(d, mem),
                    Ty::V128 => self.asm.movdqu_xm(d, mem),
                    _ => unreachable!(),
                }
                self.fp_commit(r, d);
            } else {
                let d = self.gp_write_reg(r);
                self.asm.mov_rm(ty == Ty::I64, d, mem);
                self.gp_commit(r, d);
            }
            return Ok(());
        }

        let buf_words = cont_op_buf_words(self.ir, &op);
        match op {
            Op::ContNew { cont_ty, func_ref } => {
                self.emit_store_cont_val(func_ref, 1);
                self.asm.mov_ri64(Gp::Rsi, u64::from(cont_ty));
                self.emit_cont_call_and_reload(STORE_CONT_OP_NEW, buf_words)?;
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                self.asm.mov_rm(
                    true,
                    d,
                    Mem::base_disp(Gp::Rsp, self.alloc.cont_buf_off + 8),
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
                self.asm.mov_ri64(Gp::Rsi, type_word);
                self.emit_cont_call_and_reload(STORE_CONT_OP_BIND, buf_words)?;
                let prop = self.trap_prop_lbl();
                self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                self.asm.jcc(Cond::Ne, prop);
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                self.asm.mov_rm(
                    true,
                    d,
                    Mem::base_disp(Gp::Rsp, self.alloc.cont_buf_off + 8),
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
                self.asm
                    .mov_rm(true, Gp::Rsi, Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS));
                self.asm
                    .mov_rm(false, Gp::Rsi, Mem::base_disp(Gp::Rsi, (tag as i32) * 4));
                self.emit_cont_call_and_reload(STORE_CONT_OP_SUSPEND, buf_words)?;
                if has_catch {
                    let lbl_ok = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::E, lbl_ok);
                    self.asm
                        .cmp_ri(false, SCRATCH_GP1, i32::from(INTERNAL_EXN_SIGNAL));
                    self.asm.jcc(Cond::Ne, prop);
                    self.asm.mov_ri32(Gp::Rax, 1);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_ok);
                    self.asm.xor_rr(false, Gp::Rax, Gp::Rax);
                    self.asm.bind(lbl_done);
                    let r = res.unwrap();
                    let d = self.gp_write_reg(r);
                    if d != Gp::Rax {
                        self.asm.mov_rr(false, d, Gp::Rax);
                    }
                    self.gp_commit(r, d);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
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
                self.asm
                    .mov_rm(true, Gp::Rsi, Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS));
                self.asm
                    .mov_rm(false, Gp::Rsi, Mem::base_disp(Gp::Rsi, (tag as i32) * 4));
                self.asm.shl_imm(true, Gp::Rsi, 32);
                self.asm.mov_ri32(SCRATCH_GP2, cont_ty);
                self.asm.or_rr(true, Gp::Rsi, SCRATCH_GP2);
                self.emit_cont_call_and_reload(STORE_CONT_OP_SWITCH, buf_words)?;
                if has_catch {
                    let lbl_ok = self.asm.new_label();
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::E, lbl_ok);
                    self.asm
                        .cmp_ri(false, SCRATCH_GP1, i32::from(INTERNAL_EXN_SIGNAL));
                    self.asm.jcc(Cond::Ne, prop);
                    self.asm.mov_ri32(Gp::Rax, 1);
                    self.asm.jmp(lbl_done);
                    self.asm.bind(lbl_ok);
                    self.asm.xor_rr(false, Gp::Rax, Gp::Rax);
                    self.asm.bind(lbl_done);
                    let r = res.unwrap();
                    let d = self.gp_write_reg(r);
                    if d != Gp::Rax {
                        self.asm.mov_rr(false, d, Gp::Rax);
                    }
                    self.gp_commit(r, d);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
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
                self.asm.mov_ri64(SCRATCH_GP1, u64::from(handlers_len));
                self.asm
                    .mov_mr(true, Mem::base_disp(Gp::Rsp, base + 16), SCRATCH_GP1);
                let hs = handlers_start as usize;
                let he = hs + handlers_len as usize;
                let handlers = self.ir.cont_handlers[hs..he].to_vec();
                if !handlers.is_empty() {
                    self.asm.mov_rm(
                        true,
                        SCRATCH_GP1,
                        Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS),
                    );
                    for (hi, &(htag, is_switch)) in handlers.iter().enumerate() {
                        let slot = base + (3 + 2 * (hi as i32)) * 8;
                        self.asm.mov_rm(
                            false,
                            SCRATCH_GP2,
                            Mem::base_disp(SCRATCH_GP1, (htag as i32) * 4),
                        );
                        self.asm
                            .mov_mr(true, Mem::base_disp(Gp::Rsp, slot), SCRATCH_GP2);
                        self.asm.mov_ri64(SCRATCH_GP2, u64::from(is_switch));
                        self.asm
                            .mov_mr(true, Mem::base_disp(Gp::Rsp, slot + 8), SCRATCH_GP2);
                    }
                }
                let mut w = 3 + 2 * (handlers_len as i32);
                let arg_vals = self.ir.pool_slice(args).to_vec();
                for v in arg_vals {
                    w = self.emit_store_cont_val(v, w);
                }
                let op_kind = match kind {
                    ContResumeKind::Resume => {
                        self.asm.mov_ri64(Gp::Rsi, u64::from(cont_ty));
                        STORE_CONT_OP_RESUME
                    }
                    ContResumeKind::ResumeThrow { exn_tag } => {
                        self.asm
                            .mov_rm(true, Gp::Rsi, Mem::base_disp(Gp::R15, OFF_STORE_TAG_IDS));
                        self.asm.mov_rm(
                            false,
                            Gp::Rsi,
                            Mem::base_disp(Gp::Rsi, (exn_tag as i32) * 4),
                        );
                        self.asm.shl_imm(true, Gp::Rsi, 32);
                        self.asm.mov_ri32(SCRATCH_GP2, cont_ty);
                        self.asm.or_rr(true, Gp::Rsi, SCRATCH_GP2);
                        STORE_CONT_OP_RESUME_THROW
                    }
                    ContResumeKind::ResumeThrowRef => {
                        self.asm.mov_ri64(Gp::Rsi, u64::from(cont_ty));
                        STORE_CONT_OP_RESUME_THROW_REF
                    }
                };
                self.emit_cont_call_and_reload(op_kind, buf_words)?;
                if has_catch {
                    let lbl_done = self.asm.new_label();
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::E, lbl_done);
                    self.asm
                        .cmp_ri(false, SCRATCH_GP1, i32::from(INTERNAL_EXN_SIGNAL));
                    self.asm.jcc(Cond::Ne, prop);
                    self.asm.mov_ri32(Gp::Rax, u32::from(handlers_len) + 1);
                    self.asm.bind(lbl_done);
                } else {
                    let prop = self.trap_prop_lbl();
                    self.asm.test_rr(false, SCRATCH_GP1, SCRATCH_GP1);
                    self.asm.jcc(Cond::Ne, prop);
                }
                let r = res.unwrap();
                let d = self.gp_write_reg(r);
                if d != Gp::Rax {
                    self.asm.mov_rr(false, d, Gp::Rax);
                }
                self.gp_commit(r, d);
            }
            _ => unreachable!("non-cont op passed to emit_cont_inst"),
        }
        Ok(())
    }
}

/// Static tables store signature-checked relative targets. R10 holds the
/// zero-extended table index and R11 is scratch. No argument register is used.
pub(in crate::x64) fn emit_static_dispatch(
    asm: &mut crate::x64::asm::Asm,
    ci: crate::x64::CiTableLayout,
    toob: Label,
    bad: Label,
    spectre: bool,
    is_tail_jump: bool,
) -> bool {
    debug_assert!(!ci.is_call_ref && ci.dyn_table_desc_off < 0);
    if ci.table_is64 {
        asm.mov_ri32(SCRATCH_GP1, ci.table_len);
        asm.cmp_rr(true, SCRATCH_GP2, SCRATCH_GP1);
    } else {
        // Unsigned 32-bit comparisons avoid sign-extending lengths >= 2^31 in 64-bit `cmp_ri`.
        asm.cmp_ri(false, SCRATCH_GP2, ci.table_len as i32);
    }
    asm.jcc(Cond::Ae, toob);
    if spectre {
        asm.lfence();
    }
    if ci.span == 0 {
        asm.jmp(bad);
        return false;
    }
    if ci.min_slot > 0 {
        asm.sub_ri(false, SCRATCH_GP2, ci.min_slot as i32);
    }
    asm.cmp_ri(false, SCRATCH_GP2, ci.span as i32);
    asm.jcc(Cond::Ae, bad);
    if spectre {
        asm.lfence();
    }
    asm.lea_rip(SCRATCH_GP1, RelocTarget::Rodata(ci.rodata_off));
    asm.movsxd_rm(SCRATCH_GP2, Mem::indexed(SCRATCH_GP1, SCRATCH_GP2, 4, 0));
    asm.test_rr(true, SCRATCH_GP2, SCRATCH_GP2);
    asm.jcc(Cond::E, bad);
    if spectre {
        asm.lfence();
    }
    asm.add_rr(true, SCRATCH_GP1, SCRATCH_GP2);
    if is_tail_jump {
        asm.mov_rr(true, Gp::Rax, SCRATCH_GP1);
    } else {
        asm.call_reg(SCRATCH_GP1);
    }
    true
}
