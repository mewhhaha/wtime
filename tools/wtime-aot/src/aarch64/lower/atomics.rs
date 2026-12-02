//! Atomic memory operations and effective-address checks.

use super::moves::{MoveLoc, emit_parallel_moves};
use super::{
    CTX_REG, LowerA64, MEM_BASE_REG, MEM_LEN_REG, SGP1, SGP2, SGP3, emit_load_off, emit_store_off,
};
use crate::aarch64::asm::{A64RelocTarget, Cond, Reg};
use crate::x64::ir::{AtomicRmwOp, AtomicWidth, Op, Ty, Val};
use crate::x64::{
    HELPER_ATOMIC_NOTIFY, HELPER_ATOMIC_WAIT, OFF_MEM_LEN, OFF_MEM_RESERVE_BYTES, OFF_SCRATCH_TMP,
    OFF_STORE_MEM_DESCS, TRAP_OOB, TRAP_UNALIGNED_ATOMIC, TRAP_UNREACHABLE,
};

impl<'a> LowerA64<'a> {
    /// Computes and validates the effective host pointer for an atomic access of `width` bytes
    /// on memory `mem`, checking natural alignment (`TRAP_UNALIGNED_ATOMIC`) and live bounds
    /// (`TRAP_OOB`). Leaves the host pointer in `SGP1 (X16)`.
    fn emit_atomic_ea(&mut self, mem: u32, addr: Val, offset: u64, width: u32) {
        let is64 = self.module.mem_is_64(mem);
        let trap_oob = self.trap_label(TRAP_OOB);
        let ar = self.gp_read(addr, SGP1);
        if is64 {
            if ar != SGP1 {
                self.asm.mov_r(true, SGP1, ar);
            }
        } else {
            self.asm.uxtw(SGP1, ar);
        }
        if offset != 0 {
            if is64 || offset > u32::MAX as u64 {
                self.asm.mov_imm64(SGP2, offset);
                self.asm.adds_r(true, SGP1, SGP1, SGP2);
                self.asm.b_cond(Cond::Hs, trap_oob);
            } else if offset < 4096 {
                self.asm.add_imm(true, SGP1, SGP1, offset as u16);
            } else {
                self.asm.mov_imm64(SGP2, offset);
                self.asm.add_r(true, SGP1, SGP1, SGP2);
            }
        }
        if width > 1 {
            let trap_unaligned = self.trap_label(TRAP_UNALIGNED_ATOMIC);
            let k = width.trailing_zeros() as u8;
            self.asm.tst_imm_low_bits(false, SGP1, k);
            self.asm.b_cond(Cond::Ne, trap_unaligned);
        }
        self.asm.mov_imm32(SGP2, width);
        self.asm.adds_r(true, SGP2, SGP1, SGP2);
        if is64 {
            self.asm.b_cond(Cond::Hs, trap_oob);
        }
        if self.layout.is_store {
            if mem == 0 {
                self.asm
                    .ldr_uimm(true, SGP3, CTX_REG, OFF_MEM_RESERVE_BYTES as u32);
                self.asm.ldr_uimm(true, SGP3, SGP3, 8);
                if self.module.memory_shared {
                    self.asm.mov_r(true, MEM_LEN_REG, SGP3);
                }
                self.asm.cmp_r(true, SGP2, SGP3);
                self.asm.b_cond(Cond::Hi, trap_oob);
                self.emit_speculation_barrier();
                self.asm.add_r(true, SGP1, MEM_BASE_REG, SGP1);
            } else {
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP3),
                    None,
                    CTX_REG,
                    OFF_STORE_MEM_DESCS,
                    SGP3,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP3),
                    None,
                    SGP3,
                    (mem as i32) * 8,
                    SGP3,
                );
                self.asm.ldr_uimm(true, SGP3, SGP3, 8);
                self.asm.cmp_r(true, SGP2, SGP3);
                self.asm.b_cond(Cond::Hi, trap_oob);
                self.emit_speculation_barrier();
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP3),
                    None,
                    CTX_REG,
                    OFF_STORE_MEM_DESCS,
                    SGP3,
                );
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP3),
                    None,
                    SGP3,
                    (mem as i32) * 8,
                    SGP3,
                );
                self.asm.ldr_uimm(true, SGP2, SGP3, 0);
                self.asm.add_r(true, SGP1, SGP2, SGP1);
            }
            return;
        }
        if mem == 0 {
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                OFF_MEM_LEN,
                SGP3,
            );
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, trap_oob);
            self.emit_speculation_barrier();
            self.asm.add_r(true, SGP1, MEM_BASE_REG, SGP1);
        } else {
            let desc_off = self.layout.mem_desc_off(mem);
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                desc_off + 8,
                SGP3,
            );
            self.asm.cmp_r(true, SGP2, SGP3);
            self.asm.b_cond(Cond::Hi, trap_oob);
            self.emit_speculation_barrier();
            emit_load_off(
                &mut self.asm,
                Ty::I64,
                Some(SGP3),
                None,
                CTX_REG,
                desc_off,
                SGP3,
            );
            self.asm.add_r(true, SGP1, SGP3, SGP1);
        }
    }

    pub(super) fn emit_atomic_inst(&mut self, res: Option<Val>, op: Op) -> Result<(), String> {
        match op {
            // ---- Wasm Threads / Atomics (`0xfe00..=0xfe4e`) ----
            Op::AtomicFence => {
                self.asm.dmb_ish();
            }
            Op::AtomicLoad {
                mem,
                width,
                addr,
                offset,
                ..
            } => {
                let r = res.unwrap();
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let d = self.gp_write_reg(r);
                match width {
                    AtomicWidth::B1 => self.asm.ldarb(d, SGP1),
                    AtomicWidth::B2 => self.asm.ldarh(d, SGP1),
                    AtomicWidth::B4 => self.asm.ldar_w(d, SGP1),
                    AtomicWidth::B8 => self.asm.ldar(d, SGP1),
                }
                self.gp_commit(r, d);
            }
            Op::AtomicStore {
                mem,
                width,
                addr,
                val,
                offset,
            } => {
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let vr = self.gp_read(val, SGP2);
                match width {
                    AtomicWidth::B1 => self.asm.stlrb(vr, SGP1),
                    AtomicWidth::B2 => self.asm.stlrh(vr, SGP1),
                    AtomicWidth::B4 => self.asm.stlr_w(vr, SGP1),
                    AtomicWidth::B8 => self.asm.stlr(vr, SGP1),
                }
            }
            Op::AtomicRmw {
                mem,
                op,
                width,
                res_ty,
                addr,
                val,
                offset,
            } => {
                let r = res.unwrap();
                let is64 = width == AtomicWidth::B8;
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                let vr = self.gp_read(val, SGP2);
                if vr != SGP2 {
                    self.asm.mov_r(is64, SGP2, vr);
                }
                let lp = self.asm.new_label();
                self.asm.bind(lp);
                match width {
                    AtomicWidth::B1 => self.asm.ldaxrb(Reg::X0, SGP1),
                    AtomicWidth::B2 => self.asm.ldaxrh(Reg::X0, SGP1),
                    AtomicWidth::B4 => self.asm.ldaxr_w(Reg::X0, SGP1),
                    AtomicWidth::B8 => self.asm.ldaxr(Reg::X0, SGP1),
                }
                match op {
                    AtomicRmwOp::Add => self.asm.add_r(is64, Reg::X1, Reg::X0, SGP2),
                    AtomicRmwOp::Sub => self.asm.sub_r(is64, Reg::X1, Reg::X0, SGP2),
                    AtomicRmwOp::And => self.asm.and_r(is64, Reg::X1, Reg::X0, SGP2),
                    AtomicRmwOp::Or => self.asm.orr_r(is64, Reg::X1, Reg::X0, SGP2),
                    AtomicRmwOp::Xor => self.asm.eor_r(is64, Reg::X1, Reg::X0, SGP2),
                    AtomicRmwOp::Xchg => self.asm.mov_r(is64, Reg::X1, SGP2),
                }
                match width {
                    AtomicWidth::B1 => self.asm.stlxrb(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B2 => self.asm.stlxrh(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B4 => self.asm.stlxr_w(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B8 => self.asm.stlxr(SGP3, Reg::X1, SGP1),
                }
                self.asm.cbnz(false, SGP3, lp);
                let d = self.gp_write_reg(r);
                if d != Reg::X0 {
                    self.asm.mov_r(res_ty == Ty::I64, d, Reg::X0);
                }
                self.gp_commit(r, d);
            }
            Op::AtomicCmpxchg {
                mem,
                width,
                res_ty,
                addr,
                expected,
                replacement,
                offset,
            } => {
                let r = res.unwrap();
                let is64 = width == AtomicWidth::B8;
                self.emit_atomic_ea(mem, addr, offset, width.bytes());
                emit_store_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                let moves = [
                    (
                        MoveLoc::Gp(Reg::X0),
                        MoveLoc::from(self.loc(expected)),
                        res_ty,
                    ),
                    (
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(replacement)),
                        res_ty,
                    ),
                ];
                emit_parallel_moves(&mut self.asm, &moves);
                self.asm.mov_r(is64, SGP2, Reg::X0);
                match width {
                    AtomicWidth::B1 => self.asm.and_imm_low_bits(false, SGP2, SGP2, 8),
                    AtomicWidth::B2 => self.asm.and_imm_low_bits(false, SGP2, SGP2, 16),
                    AtomicWidth::B4 => self.asm.uxtw(SGP2, SGP2),
                    AtomicWidth::B8 => {}
                }
                emit_load_off(
                    &mut self.asm,
                    Ty::I64,
                    Some(SGP1),
                    None,
                    CTX_REG,
                    OFF_SCRATCH_TMP,
                    SGP3,
                );
                let lp = self.asm.new_label();
                let lbl_fail = self.asm.new_label();
                let lbl_done = self.asm.new_label();
                self.asm.bind(lp);
                match width {
                    AtomicWidth::B1 => self.asm.ldaxrb(Reg::X0, SGP1),
                    AtomicWidth::B2 => self.asm.ldaxrh(Reg::X0, SGP1),
                    AtomicWidth::B4 => self.asm.ldaxr_w(Reg::X0, SGP1),
                    AtomicWidth::B8 => self.asm.ldaxr(Reg::X0, SGP1),
                }
                self.asm.cmp_r(is64, Reg::X0, SGP2);
                self.asm.b_cond(Cond::Ne, lbl_fail);
                match width {
                    AtomicWidth::B1 => self.asm.stlxrb(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B2 => self.asm.stlxrh(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B4 => self.asm.stlxr_w(SGP3, Reg::X1, SGP1),
                    AtomicWidth::B8 => self.asm.stlxr(SGP3, Reg::X1, SGP1),
                }
                self.asm.cbnz(false, SGP3, lp);
                self.asm.b(lbl_done);
                self.asm.bind(lbl_fail);
                self.asm.clrex();
                self.asm.bind(lbl_done);
                let d = self.gp_write_reg(r);
                if d != Reg::X0 {
                    self.asm.mov_r(res_ty == Ty::I64, d, Reg::X0);
                }
                self.gp_commit(r, d);
            }
            Op::AtomicWait {
                mem,
                is_64,
                addr,
                expected,
                timeout,
                offset,
            } => {
                let r = res.unwrap();
                if !self.module.mem_is_shared(mem) {
                    let lbl = self.trap_label(TRAP_UNREACHABLE);
                    self.asm.b(lbl);
                } else {
                    self.emit_atomic_ea(mem, addr, offset, if is_64 { 8 } else { 4 });
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP3,
                    );
                    let ety = if is_64 { Ty::I64 } else { Ty::I32 };
                    let moves = [
                        (MoveLoc::Gp(Reg::X1), MoveLoc::from(self.loc(expected)), ety),
                        (
                            MoveLoc::Gp(Reg::X2),
                            MoveLoc::from(self.loc(timeout)),
                            Ty::I64,
                        ),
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
                    self.asm.mov_imm32(Reg::X3, u32::from(is_64));
                    self.asm
                        .bl_reloc(A64RelocTarget::Helper(HELPER_ATOMIC_WAIT));
                    let d = self.gp_write_reg(r);
                    if d != Reg::X0 {
                        self.asm.mov_r(false, d, Reg::X0);
                    }
                    self.gp_commit(r, d);
                }
            }
            Op::AtomicNotify {
                mem,
                addr,
                count,
                offset,
            } => {
                let r = res.unwrap();
                self.emit_atomic_ea(mem, addr, offset, 4);
                if !self.module.mem_is_shared(mem) {
                    let d = self.gp_write_reg(r);
                    self.asm.movz(false, d, 0, 0);
                    self.gp_commit(r, d);
                } else {
                    emit_store_off(
                        &mut self.asm,
                        Ty::I64,
                        Some(SGP1),
                        None,
                        CTX_REG,
                        OFF_SCRATCH_TMP,
                        SGP3,
                    );
                    let moves = [(
                        MoveLoc::Gp(Reg::X1),
                        MoveLoc::from(self.loc(count)),
                        Ty::I32,
                    )];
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
                    self.asm
                        .bl_reloc(A64RelocTarget::Helper(HELPER_ATOMIC_NOTIFY));
                    let d = self.gp_write_reg(r);
                    if d != Reg::X0 {
                        self.asm.mov_r(false, d, Reg::X0);
                    }
                    self.gp_commit(r, d);
                }
            }
            _ => unreachable!("expected atomic IR op"),
        }
        Ok(())
    }
}
